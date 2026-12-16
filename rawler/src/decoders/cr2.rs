// SPDX-License-Identifier: LGPL-2.1-only
// Copyright 2021 Daniel Vogelbacher <daniel@chaospixel.com>

use image::DynamicImage;
use image::ImageBuffer;
use image::Rgb;
use log::debug;
use log::info;
use rayon::iter::ParallelIterator;
use rayon::slice::ParallelSliceMut;
use serde::Deserialize;
use serde::Serialize;
use std::convert::TryFrom;

use crate::RawImage;
use crate::RawLoader;
use crate::RawlerError;
use crate::alloc_image_plain;
use crate::analyze::FormatDump;
use crate::bits::LookupTable;
use crate::decompressors::ljpeg::*;
use crate::exif::Exif;
use crate::formats::tiff::Entry;
use crate::formats::tiff::GenericTiffReader;
use crate::formats::tiff::IFD;
use crate::formats::tiff::Rational;
use crate::formats::tiff::SRational;
use crate::formats::tiff::Value;
use crate::formats::tiff::reader::TiffReader;
use crate::imgop::Dim2;
use crate::imgop::Point;
use crate::imgop::Rect;
use crate::lens::LensDescription;
use crate::lens::LensResolver;
use crate::pixarray::PixU16;
use crate::rawimage::CFAConfig;
use crate::rawimage::RawPhotometricInterpretation;
use crate::rawsource::RawSource;
use crate::tags::ExifTag;
use crate::tags::TiffCommonTag;

use super::BlackLevel;
use super::Camera;
use super::CameraLookup;
use super::Decoder;
use super::FormatHint;
use super::Orientation;
use super::RawDecodeParams;
use super::RawMetadata;
use super::Result;
use super::WellKnownIFD;
use super::WhiteLevel;
use super::dcr::kodak_blacklevel;
use super::dcr::kodak_wb;
use super::dynamic_image_from_jpeg_interchange_format;
use super::makernotes;
use super::tiff_ifd;
use std::sync::Arc;

mod colordata;

pub(crate) use colordata::parse_colordata;

const CANON_EF_MOUNT: &str = "ef-mount";
const CANON_CN_MOUNT: &str = "cn-mount";

/// CR2 Decoder
pub struct Cr2Decoder<'a> {
  #[allow(dead_code)]
  rawloader: &'a RawLoader,
  tiff: GenericTiffReader,
  exif: IFD,
  makernote: Option<Arc<IFD>>,
  #[allow(dead_code)]
  mode: Cr2Mode,
  xpacket: Option<Vec<u8>>,
  camera: CameraLookup,
  model_id: Option<u32>,
}

/// CR2 format encapsulation for analyzer
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Cr2Format {
  tiff: GenericTiffReader,
}

impl<'a> Decoder for Cr2Decoder<'a> {
  fn format_dump(&self) -> FormatDump {
    FormatDump::Cr2(Cr2Format { tiff: self.tiff.clone() })
  }

  fn raw_image(&self, file: &RawSource, _params: &RawDecodeParams, dummy: bool) -> Result<RawImage> {
    /*
    for (i, ifd) in self.tiff.chains().iter().enumerate() {
      eprintln!("IFD {}", i);
      for line in ifd_dump::<crate::tags::LegacyTiffRootTag>(ifd, 10) {
        eprintln!("{}", line);
      }
    }
     */

    let camera = self.camera.supported()?;
    let (raw, offset) = self.get_raw_ifd_with_offset()?;

    // We don't have an exact length, so read until end.
    let src = file.subview_until_eof(offset as u64)?;

    let (cpp, image, precision) = {
      let decompressor = LjpegDecompressor::new(src).map_err(RawlerError::decoder_failed)?;
      let precision = decompressor.precision();
      let ljpegwidth = decompressor.width();
      let mut width = ljpegwidth;
      let mut height = decompressor.height();
      let cpp = if decompressor.super_h() == 2 { 3 } else { 1 };
      debug!("CR2 ljpeg components: {}", decompressor.components());
      debug!("CR2 final cpp: {}", cpp);
      debug!("CR2 dimension: {},{}", width / cpp, height);
      let mut ljpegout = alloc_image_plain!(width, height, dummy);
      if !dummy {
        decompressor
          .decode(ljpegout.pixels_mut(), 0, width, width, height, dummy)
          .map_err(RawlerError::decoder_failed)?;
      }

      //crate::devtools::dump_image_u16(&ljpegout, width, height, "/tmp/cr2_before_striped.pnm");

      // Linearize the output (applies only to D2000 as far as I can tell)
      if !dummy && camera.find_hint("linearization") {
        let table = {
          let linearization = fetch_tiff_tag!(raw, TiffCommonTag::GrayResponse);
          let mut t = [0_u16; 4096];
          for i in 0..t.len() {
            t[i] = linearization.force_u16(i);
          }
          LookupTable::new(&t)
        };

        let mut random = ljpegout.pixels().first().map_or(0, |pixel| *pixel as u32);
        for p in ljpegout.pixels_mut().iter_mut() {
          *p = table.dither(*p, &mut random);
        }
      }

      if cpp == 3 {
        if raw.has_entry(TiffCommonTag::ImageWidth) {
          width = fetch_tiff_tag!(raw, TiffCommonTag::ImageWidth).force_usize(0) * cpp;
          height = fetch_tiff_tag!(raw, TiffCommonTag::ImageLength).force_usize(0);
        } else if width / cpp < height {
          let temp = width / cpp;
          width = height * cpp;
          height = temp;
        }
      } else if camera.find_hint("double_line") {
        width /= 2;
        height *= 2;
      }

      debug!("CR2 dimension2: {},{}", width / cpp, height);

      // Take each of the vertical fields and put them into the right location
      // FIXME: Doing this at the decode would reduce about 5% in runtime but I haven't
      //        been able to do it without hairy code
      if let Some(canoncol) = raw.get_entry(TiffCommonTag::Cr2StripeWidths) {
        debug!("Found Cr2StripeWidths tag: {:?}", canoncol.value);
        if canoncol.value.force_usize(0) == 0 {
          set_dimension(&mut ljpegout, width, height)?;
          if cpp == 3 && !dummy {
            self.convert_to_rgb(file, camera, &decompressor, width, height, ljpegout.pixels_mut())?;
            //width /= 3;
          }
          (cpp, ljpegout, precision)
          /*
          if camera.find_hint("double_line") {
            (width, height, cpp, PixU16::new_with(ljpegout.into_inner(), width, height))
          } else {
            (width, height, cpp, ljpegout)
          }
           */
        } else {
          let mut out = alloc_image_plain!(width, height, dummy);
          if !dummy {
            // The stripe count comes from the file, there are fewer stripes than samples in a row
            let stripes = canoncol.value.force_usize(0);
            if stripes > width {
              return Err(decoder_error!("CR2: {} stripes for an image width of {}", stripes, width));
            }
            let mut fieldwidths = vec![canoncol.value.force_usize(1); stripes];
            fieldwidths.push(canoncol.value.force_usize(2));

            if decompressor.super_v() == 2 {
              debug!("CR2 v=2 decoder used, h={}", decompressor.super_h());
              // We've decoded 2 lines at a time so we also need to copy two strips at a time
              unstripe_two_rows(
                ljpegout.pixels(),
                ljpegwidth,
                out.pixels_mut(),
                width,
                height,
                fieldwidths[0],
                fieldwidths.len(),
              )?;
            } else {
              let sh = decompressor.super_h();
              debug!("CR2 v=1 decoder used, super_h: {}", sh);
              // fix the inconsistent slice width in sRaw mode, ask Canon.
              unstripe(
                ljpegout.pixels(),
                out.pixels_mut(),
                width,
                height,
                fieldwidths.iter().map(|fieldwidth| fieldwidth / sh * cpp),
              )?;
            }
          }
          if cpp == 3 && !dummy {
            self.convert_to_rgb(file, camera, &decompressor, width, height, out.pixels_mut())?;
            //width /= 3;
          }
          (cpp, out, precision)
          //(width, height, cpp, out)
        }
      } else {
        set_dimension(&mut ljpegout, width, height)?;
        (cpp, ljpegout, precision)
        // (width, height, cpp, PixU16::new_with(ljpegout.into_inner(), width, height))
      }
    };

    let wb = self.get_wb(file, camera)?;
    debug!("CR2 WB: {:?}", wb);
    //assert_eq!(image.width, width * cpp);

    let blacklevel = self.get_blacklevel(camera, cpp, precision)?;
    let whitelevel = self.get_whitelevel(file, camera, cpp, precision)?;

    let photometric = match cpp {
      1 => RawPhotometricInterpretation::Cfa(CFAConfig::new_from_camera(camera)),
      3 => RawPhotometricInterpretation::LinearRaw,
      cpp => return Err(decoder_error!("CR2: {} components per pixel are not supported", cpp)),
    };

    let mut camera = camera.clone();
    if cpp == 3 {
      // sRAW/mRAW data is smaller than the sensor and its black level is already
      // subtracted, the masked areas of the camera don't apply to it.
      camera.blackareah = None;
      camera.blackareav = None;
    }
    let mut img = RawImage::new(camera.clone(), image, cpp, wb, photometric, blacklevel, whitelevel, dummy);
    img.orientation = Orientation::from_tiff(self.tiff.root_ifd());
    img.baseline_exposure = self.highlight_tone_priority_exposure();

    if camera.find_hint("linearization") {
      if let Some(kodak_ifd) = self.tiff.root_ifd().get_entry(TiffCommonTag::KodakIFD) {
        let kodak_ifd = IFD::new(&mut file.reader(), kodak_ifd.force_u32(0), 0, 0, self.tiff.get_endian(), &[])?;
        let rows = img.active_area.map_or(img.height, |area| area.d.h);
        let curve = fetch_tiff_tag!(raw, TiffCommonTag::GrayResponse);
        if let Some(blacklevel) = kodak_blacklevel(&kodak_ifd, curve, rows, cpp) {
          img.blacklevel = blacklevel;
        }
        if let Some(wb) = kodak_wb(&kodak_ifd) {
          img.wb_coeffs = wb;
        }
      }
    }

    if let Some(file_crop) = self.get_sensor_area()? {
      if img.crop_area.is_some() {
        log::warn!(
          "Camera {} {} has embedded crop params, the crop from the config file is ignored",
          camera.clean_make,
          camera.clean_model
        );
      }
      img.crop_area = Some(file_crop);
    } else {
      //panic!("Camera {} has no embedded crops, but all CR2 should contain them?!", self.camera.clean_make);
      // 1D and D2000C has no crops!
    }

    if cpp == 3 {
      // We have a sRAW or mRAW: the active_area from camera config is invalid now!
      // We just apply the crop_area that comes from metadata, which is correct.
      img.active_area = img.crop_area;
    }

    debug!("Blacklevel: {:?}", img.blacklevel);
    debug!("Whitelevel: {:?}", img.whitelevel);
    debug!("Black areas: {:?}", img.blackareas);
    debug!("Active area: {:?}", img.active_area);
    debug!("Crop area: {:?}", img.crop_area);
    Ok(img)
  }

  fn check_supported(&self) -> Result<()> {
    self.camera.supported().map(|_| ())
  }

  fn raw_metadata(&self, _file: &RawSource, _params: &RawDecodeParams) -> Result<RawMetadata> {
    let exif = Exif::new(self.tiff.root_ifd())?;
    let mdata = RawMetadata::new_with_lens(self.camera.metadata(), exif, self.get_lens_description()?.cloned());
    Ok(mdata)
  }

  fn xpacket(&self, _file: &RawSource, _params: &RawDecodeParams) -> Result<Option<Vec<u8>>> {
    Ok(self.xpacket.clone())
  }

  /// The small thumbnail JPEG (160x120) of IFD1
  fn thumbnail_image(&self, file: &RawSource, params: &RawDecodeParams) -> Result<Option<DynamicImage>> {
    if params.image_index != 0 {
      return Ok(None);
    }
    match self.tiff.chains().get(1) {
      Some(ifd) if ifd.has_entry(ExifTag::JPEGInterchangeFormat) && ifd.has_entry(ExifTag::JPEGInterchangeFormatLength) => {
        Ok(Some(dynamic_image_from_jpeg_interchange_format(ifd, file)?))
      }
      _ => Ok(None),
    }
  }

  /// The full resolution image of IFD0
  fn full_image(&self, file: &RawSource, params: &RawDecodeParams) -> Result<Option<DynamicImage>> {
    if params.image_index != 0 {
      return Ok(None);
    }
    // For CR2, there is a full resolution image in IFD0.
    // This is compressed with old-JPEG compression (Compression = 6)
    let root_ifd = &self.tiff.root_ifd();
    let buf = root_ifd
      .singlestrip_data_rawsource(file)
      .map_err(|e| decoder_error!("Failed to get strip data: {}", e))?;
    let compression = root_ifd
      .get_entry(TiffCommonTag::Compression)
      .ok_or_else(|| RawlerError::decoder_failed("Missing tag"))?
      .force_usize(0);
    let width = fetch_tiff_tag!(root_ifd, TiffCommonTag::ImageWidth).force_usize(0);
    let height = fetch_tiff_tag!(root_ifd, TiffCommonTag::ImageLength).force_usize(0);
    if compression == 1 {
      Ok(Some(DynamicImage::ImageRgb8(
        ImageBuffer::<Rgb<u8>, Vec<u8>>::from_raw(width as u32, height as u32, buf.to_vec())
          .ok_or_else(|| decoder_error!("Failed to read uncompressed image"))?,
      )))
    } else {
      let img = image::load_from_memory_with_format(buf, image::ImageFormat::Jpeg).map_err(|err| decoder_error!("Failed to read JPEG image: {:?}", err))?;
      Ok(Some(img))
    }
  }

  /// The full resolution image of IFD0. The small RGB image of IFD2 in
  /// newer files is smaller than the DNG preview, so it is not used.
  fn preview_image(&self, file: &RawSource, params: &RawDecodeParams) -> Result<Option<DynamicImage>> {
    self.full_image(file, params)
  }

  fn ifd(&self, _file: &RawSource, _params: &RawDecodeParams, wk_ifd: WellKnownIFD) -> Result<Option<Arc<IFD>>> {
    Ok(match wk_ifd {
      WellKnownIFD::Root | WellKnownIFD::Exif | WellKnownIFD::ExifGps => tiff_ifd(self.tiff.root_ifd(), wk_ifd),
      WellKnownIFD::Raw => Some(Arc::new(self.get_raw_ifd()?.clone())),
      // The full resolution preview image is in IFD0
      WellKnownIFD::Preview => Some(Arc::new(self.tiff.root_ifd().clone())),
      WellKnownIFD::Makernote => self.makernote.clone(),
      WellKnownIFD::VirtualMakernotes => makernotes::from_exif(self.format_hint(), Some(&self.exif), self.makernote.as_deref()).map(Arc::new),
      _ => None,
    })
  }

  fn format_hint(&self) -> FormatHint {
    FormatHint::CR2
  }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
enum Cr2Mode {
  Raw,
  Sraw1,
  Sraw2,
}

impl<'a> Cr2Decoder<'a> {
  /// The IFD with the raw image data and the offset of the data
  fn get_raw_ifd_with_offset(&self) -> Result<(&IFD, usize)> {
    if let Some(raw) = self.tiff.find_first_ifd(TiffCommonTag::Cr2Id) {
      Ok((raw, fetch_tiff_tag!(raw, TiffCommonTag::StripOffsets).force_usize(0)))
    } else if let Some(raw) = self.tiff.find_first_ifd(TiffCommonTag::CFAPattern) {
      Ok((raw, fetch_tiff_tag!(raw, TiffCommonTag::StripOffsets).force_usize(0)))
    } else if let Some(off) = self.makernote.as_ref().and_then(|md| md.get_entry(TiffCommonTag::Cr2OldOffset)) {
      // Old Canon TIF files contains the offset in makernote tags
      Ok((self.tiff.root_ifd(), off.value.force_usize(0)))
    } else {
      Err(RawlerError::decoder_failed("CR2: Couldn't find raw info".to_string()))
    }
  }

  /// The IFD with the raw image data
  fn get_raw_ifd(&self) -> Result<&IFD> {
    self.get_raw_ifd_with_offset().map(|(raw, _)| raw)
  }

  fn get_mode(makernote: &Option<IFD>) -> Result<Cr2Mode> {
    if let Some(settings) = makernote.as_ref().and_then(|mn| mn.get_entry(Cr2MakernoteTag::CameraSettings)) {
      match settings.get_u16(46) {
        Ok(Some(0)) => Ok(Cr2Mode::Raw),
        Ok(Some(1)) => Ok(Cr2Mode::Sraw1),
        Ok(Some(2)) => Ok(Cr2Mode::Sraw2),
        Ok(None) => Ok(Cr2Mode::Raw),
        Ok(Some(v)) => Err(decoder_error!("Unknown sraw quality value found: {}", v)),
        Err(_) => Err(RawlerError::decoder_failed("Unknown sraw quality value".to_string())),
      }
    } else {
      Ok(Cr2Mode::Raw)
    }
  }

  /// Construct new CR2 decoder
  /// This parses the RawFile again to include specific sub IFDs.
  pub fn new(file: &RawSource, _tiff: GenericTiffReader, rawloader: &'a RawLoader) -> Result<Cr2Decoder<'a>> {
    debug!("CR2 decoder choosen");

    // Parse the TIFF again, with custom settings
    let tiff = GenericTiffReader::new(&mut file.reader(), 0, 0, None, &[33424])?;

    let exif = Self::new_exif_ifd(file, &tiff, rawloader)?;
    let makernote = Self::new_makernote(file, &tiff, &exif, rawloader)?;

    let mode = Self::get_mode(&makernote)?;

    debug!("sRaw quality: {:?}", mode);
    let mode_str = match mode {
      Cr2Mode::Raw => "",
      Cr2Mode::Sraw1 => "sRaw1",
      Cr2Mode::Sraw2 => "sRaw2",
    };

    let camera = rawloader.lookup_camera_with_mode(tiff.root_ifd(), mode_str)?;

    let xpacket = Self::read_xpacket(file, &tiff, rawloader)?;

    let model_id = makernote
      .as_ref()
      .and_then(|mn| mn.get_entry(Cr2MakernoteTag::ModelId).and_then(|v| v.get_u32(0).transpose()))
      .transpose()
      .map_err(|_| RawlerError::decoder_failed("CR2: invalid model id".to_string()))?;
    Ok(Cr2Decoder {
      tiff,
      rawloader,
      exif,
      makernote: makernote.map(Arc::new),
      mode,
      xpacket,
      camera,
      model_id,
    })
  }

  /// Search for EXIF IFD, if not found, fallback to root IFD.
  /// This is useful for EOS D2000 where EXIF tags are located in the root.
  fn new_exif_ifd(_file: &RawSource, tiff: &GenericTiffReader, _rawloader: &RawLoader) -> Result<IFD> {
    if let Some(exif_ifd) = tiff
      .root_ifd()
      .sub_ifds()
      .get(&TiffCommonTag::ExifIFDPointer.into())
      .and_then(|subs| subs.get(0))
    {
      Ok(exif_ifd.clone())
    } else {
      debug!("No EXIF IFD found, fallback to root IFD");
      Ok(tiff.root_ifd().clone())
    }
    /*
    if let Some(exif_ifd) = tiff.root_ifd().get_ifd(LegacyTiffRootTag::ExifIFDPointer, &mut file.reader())? {
      return Ok(exif_ifd);
    } else {
      return Ok(tiff.root_ifd().clone());
    }
     */
  }

  fn get_focal_len(&self) -> Result<Option<Rational>> {
    if let Some(Entry {
      value: Value::Short(focal), ..
    }) = self.makernote.as_ref().and_then(|mn| mn.get_entry(Cr2MakernoteTag::FocalLen))
    {
      return Ok(focal.get(1).map(|v| Rational::new(*v as u32, 1)));
    }
    Ok(None)
  }

  /// Get lens description by analyzing TIFF tags and makernotes
  fn get_lens_description(&self) -> Result<Option<&'static LensDescription>> {
    let exif_lens_name = if let Some(Entry {
      value: Value::Ascii(lens_id), ..
    }) = self.exif.get_entry(ExifTag::LensModel)
    {
      lens_id.strings().get(0)
    } else {
      None
    };
    match self.makernote.as_ref().and_then(|mn| mn.get_entry(Cr2MakernoteTag::CameraSettings)) {
      // The lens ID is at index 22
      Some(Entry {
        value: Value::Short(settings), ..
      }) if settings.len() > 22 => {
        let lens_info = settings[22];
        debug!("Lens Info tag: {}", lens_info);
        let mut resolver = LensResolver::new()
          .with_lens_keyname(exif_lens_name)
          .with_camera(self.camera.metadata()) // must follow with_lens_keyname() as it my override key
          .with_lens_id((lens_info as u32, 0))
          .with_focal_len(self.get_focal_len()?)
          .with_mounts(&[CANON_CN_MOUNT.into(), CANON_EF_MOUNT.into()]);
        if let Some(Entry { value: Value::Rational(v), .. }) = self.exif.get_entry(ExifTag::LensSpecification) {
          if let Ok(spec) = <[Rational; 4]>::try_from(v.clone()) {
            resolver = resolver.with_lens_info(spec);
          }
        }
        return Ok(resolver.resolve());
      }
      _ => {
        log::warn!("Camera settings in makernote not found or too short, no lens data available");
      }
    }
    Ok(None)
  }

  /// Parse the Canon makernote IFD
  fn new_makernote(file: &RawSource, tiff: &GenericTiffReader, exif_ifd: &IFD, _rawloader: &RawLoader) -> Result<Option<IFD>> {
    if let Some(entry) = exif_ifd.get_entry(TiffCommonTag::Makernote) {
      let offset = entry
        .offset()
        .ok_or_else(|| RawlerError::decoder_failed("Makernote internal offset is not present"))?;
      let makernote = tiff.parse_ifd(&mut file.reader(), offset as u32, 0, 0, exif_ifd.endian, &[])?;
      return Ok(Some(makernote));
    }
    info!("No makernote tag found");
    Ok(None)
  }

  /// Read XMP data from TIFF entry
  /// This is useful as it stores the image rating (if present).
  fn read_xpacket(_file: &RawSource, tiff: &GenericTiffReader, _rawloader: &RawLoader) -> Result<Option<Vec<u8>>> {
    if let Some(entry) = tiff.root_ifd().get_entry(TiffCommonTag::Xmp) {
      if let Entry { value: Value::Byte(xmp), .. } = entry {
        Ok(Some(xmp.clone()))
      } else {
        Err(RawlerError::decoder_failed("Image has XMP data but invalid tag type!"))
      }
    } else {
      Ok(None)
    }
  }

  /*
  pub fn new_makernote(buf: &'a[u8], offset: usize, base_offset: usize, chain_level: isize, e: Endian) -> Result<LegacyTiffIFD<'a>> {
    let mut off = 0;
    let data = &buf[offset..];
    let mut endian = e;

    // Some have MM or II to indicate endianness - read that
    if data[off..off+2] == b"II"[..] {
      off +=2;
      endian = Endian::Little;
    } if data[off..off+2] == b"MM"[..] {
      off +=2;
      endian = Endian::Big;
    }

    Ok(LegacyTiffIFD::new(buf, offset+off, base_offset, 0, chain_level+1, endian, &vec![])?)
  }
  */

  /// Build firmware value from string
  fn get_firmware(&self) -> Result<Option<u32>> {
    Ok(
      match self
        .makernote
        .as_ref()
        .and_then(|mn| mn.get_entry(Cr2MakernoteTag::FirmwareVer).and_then(|v| v.as_string()))
      {
        Some(fw) => {
          let number = firmware_number(fw);
          if number.is_none() {
            log::warn!("CR2: firmware version {:?} is not a version number", fw);
          }
          number
        }
        None => None,
      },
    )
  }

  /// Get the SRAW white balance coefficents from COLORDATA tag
  /// The offsets are always at offset 78.
  /// These coefficents are used for SRAW YUV2RGB conversion.
  fn get_sraw_wb(&self, rawfile: &RawSource, _cam: &Camera) -> Result<[f32; 4]> {
    if let Some(levels) = self
      .makernote
      .as_ref()
      .and_then(|mn| mn.get_entry_raw(Cr2MakernoteTag::ColorData, &mut rawfile.reader()).transpose())
      .transpose()?
    {
      let offset = 78;
      return Ok([
        levels.get_force_u16(offset) as f32,
        (levels.get_force_u16(offset + 1) as f32 + levels.get_force_u16(offset + 2) as f32) / 2.0,
        levels.get_force_u16(offset + 3) as f32,
        f32::NAN,
      ]);
    }
    Ok([f32::NAN, f32::NAN, f32::NAN, f32::NAN])
  }

  /// Get the white balance coefficents from WBINFO tag (PowerShot G9)
  /// WBINFO holds a table of GRBG levels (8 x u32 per entry),
  /// the entry is selected by the WhiteBalance value from SHOTINFO.
  fn get_powershot_wb(&self, rawfile: &RawSource) -> Result<Option<[f32; 4]>> {
    let Some(mn) = self.makernote.as_ref() else {
      return Ok(None);
    };
    let Some(shot_info) = mn.get_entry(Cr2MakernoteTag::ShotInfo) else {
      return Ok(None);
    };
    let Some(levels) = mn.get_entry_raw(Cr2MakernoteTag::WBInfo, &mut rawfile.reader())? else {
      return Ok(None);
    };
    let wb_index = shot_info.force_u16(7) as usize;
    let entry = if wb_index < 18 { b"012347800000005896"[wb_index] - b'0' } else { 0 } as usize;
    let offset = entry * 8 + 2;
    Ok(Some(normalize_wb([
      levels.get_force_u32(offset + 1) as f32,
      levels.get_force_u32(offset) as f32,
      levels.get_force_u32(offset + 3) as f32,
      levels.get_force_u32(offset + 2) as f32,
    ])))
  }

  /// BaselineExposure for HighlightTonePriority, from the LightingOpt makernote
  /// of newer cameras or from custom function 0x0203 of older ones
  ///
  /// With the setting on, the raw data is 1 EV darker, while EXIF reports the
  /// same ISO, measured on an EOS 40D and an EOS 60D at ISO 800.
  fn highlight_tone_priority_exposure(&self) -> Option<SRational> {
    let makernote = self.makernote.as_ref()?;
    // The LightingOpt makernote of older cameras ends before HighlightTonePriority
    if let Some(lighting_opt) = makernote.get_entry(Cr2MakernoteTag::LightningOpt).filter(|entry| entry.count() > 3) {
      return super::cr3::highlight_tone_priority_exposure(&lighting_opt.value);
    }
    let custom_functions = makernote.get_entry(Cr2MakernoteTag::CustomFunc2)?;
    (custom_function(&custom_functions.value, 0x0203) == Some(1)).then(|| SRational::new(1, 1))
  }

  /// Image is a multiple exposure of the camera
  fn is_multi_exposure(&self) -> bool {
    let multi_exp = self.makernote.as_ref().and_then(|mn| mn.get_entry(Cr2MakernoteTag::MultiExp));
    multi_exp.is_some_and(|entry| matches!(entry.get_u32(1), Ok(Some(mode)) if mode != 0))
  }

  /// Get the white balance coefficents from COLORDATA tag
  /// The offsets are different, so we take the offset from camera params.
  fn get_wb(&self, rawfile: &RawSource, _cam: &Camera) -> Result<[f32; 4]> {
    // The camera white balances the raw data of a multiple exposure, the
    // coefficients in COLORDATA are not to be applied anymore
    if self.is_multi_exposure() {
      return Ok([1.0, 1.0, 1.0, f32::NAN]);
    }
    if let Some(colordata) = self.makernote.as_ref().and_then(|mn| mn.get_entry(Cr2MakernoteTag::ColorData)) {
      let raw_wb = colordata::parse_colordata(colordata)?.wb;
      return Ok(normalize_wb(raw_wb));
    }
    if let Some(wb) = self.get_powershot_wb(rawfile)? {
      Ok(wb)
    } else if let Some(levels) = self.makernote.as_ref().and_then(|mn| mn.get_entry(TiffCommonTag::Cr2OldWB)) {
      // The EOS-1D / EOS-1Ds uses this tag.
      Ok(normalize_wb([
        levels.force_f32(0),
        levels.force_f32(1),
        levels.force_f32(1),
        levels.force_f32(2),
      ]))
    } else {
      // At least the D2000 has no WB
      Ok([f32::NAN, f32::NAN, f32::NAN, f32::NAN])
    }
  }

  /// Get the black level from COLORDATA tag for raw data with `precision` bits
  /// The offsets are different, so we take the offset from camera params.
  fn get_blacklevel(&self, cam: &Camera, cpp: usize, precision: usize) -> Result<Option<BlackLevel>> {
    // sRAW/mRAW: the camera subtracts the black level before YCbCr encoding,
    // so the RGB output has no black offset (same as dcraw/LibRaw).
    if cpp == 3 {
      return Ok(Some(BlackLevel::zero(1, 1, cpp)));
    }
    if let Some(colordata) = self.makernote.as_ref().and_then(|mn| mn.get_entry(Cr2MakernoteTag::ColorData)) {
      if let Some(blacklevel) = colordata::parse_colordata(colordata)?.blacklevel_for(precision) {
        return Ok(Some(BlackLevel::new(&blacklevel, cam.cfa.width, cam.cfa.height, cpp)));
      }
    }
    Ok(None)
  }

  /// Get the white level from COLORDATA tag for raw data with `precision` bits
  /// The offsets are different, so we take the offset from camera params.
  ///
  /// sRAW/mRAW data has no white level of its own. Its Y values cover
  /// `SRAW_Y_RANGE` of the raw data range, from the black level to the
  /// specular white level, and the conversion to RGB multiplies them by the
  /// green sRAW coefficient. So the white level of the RGB values is
  ///
  /// `(specular white level - black level) * SRAW_Y_RANGE * green coefficient / SRAW_COEFF_ONE`
  ///
  /// The green coefficient is 1170 for older models and 1024 for newer ones,
  /// the white level is 4.0 or 3.5 times the raw data range.
  fn get_whitelevel(&self, rawfile: &RawSource, cam: &Camera, cpp: usize, precision: usize) -> Result<Option<WhiteLevel>> {
    // convert_to_rgb() multiplies the YCbCr values by the sRAW coefficients and
    // shifts the products right by 8 bits, so a coefficient of 1 << 8 keeps a
    // value unchanged
    const SRAW_COEFF_ONE: f32 = (1 << 8) as f32;
    // Part of the raw data range, from the black level to the specular white
    // level, that the Y values of sRAW/mRAW data cover. Measured on ISO series
    // of the EOS 40D and EOS 60D and on sRAW and mRAW files of 13 other models.
    const SRAW_Y_RANGE: f32 = 7.0 / 8.0;

    let Some(entry) = self.makernote.as_ref().and_then(|mn| mn.get_entry(Cr2MakernoteTag::ColorData)) else {
      return Ok(None);
    };
    let colordata = colordata::parse_colordata(entry)?;
    if cpp == 3 {
      let (Some(white), Some(black)) = (colordata.specular_whitelevel, colordata.blacklevel) else {
        return Ok(None);
      };
      // Mean of the black levels of the CFA colors
      let black = black.iter().map(|&level| f32::from(level)).sum::<f32>() / black.len() as f32;
      let green = self.get_sraw_wb(rawfile, cam)?[1];
      let whitelevel = (f32::from(white) - black) * SRAW_Y_RANGE * green / SRAW_COEFF_ONE;
      return Ok(whitelevel.is_finite().then(|| WhiteLevel(vec![whitelevel.round() as u32; cpp])));
    }
    Ok(colordata.specular_whitelevel_for(precision).map(|whitelevel| WhiteLevel(vec![whitelevel; cpp])))
  }

  /// Get the SENSOR information, if available
  /// If not, fall back to sensor dimension reported by width/hight values.
  fn get_sensor_area(&self) -> Result<Option<Rect>> {
    if let Some(sensorinfo) = self.makernote.as_ref().and_then(|mn| mn.get_entry(Cr2MakernoteTag::SensorInfo)) {
      match &sensorinfo.value {
        Value::Short(v) => {
          debug!("Sensor info: {:?}", v);
          let crop = sensor_info_crop(v);
          if crop.is_none() {
            log::warn!("CR2: SensorInfo has no valid crop: {:?}", v);
          }
          Ok(crop)
        }
        _ => Err(RawlerError::decoder_failed("Makernote contains invalid type for SensorInfo tag".to_string())),
      }
    } else {
      Ok(None)
    }
  }

  /// Interpolate YCbCr (YUV) data
  fn interpolate_yuv(&self, ljpeg: &LjpegDecompressor, width: usize, _height: usize, image: &mut [u16]) {
    if ljpeg.super_h() == 1 && ljpeg.super_v() == 1 {
      return; // No interpolation needed
    }
    // Iterate over a block of 3 rows, smaller chunks are okay
    // but must always a multiple of row width.
    image.par_chunks_mut(width * 3).for_each(|slice| {
      // Do horizontal interpolation.
      // [y1 Cb Cr ] [ y2 . . ] [y1 Cb Cr ] [ y2 . . ] ...
      if ljpeg.super_h() == 2 {
        debug_assert_eq!(slice.len() % width, 0);
        for row in 0..(slice.len() / width) {
          for col in (6..width).step_by(6) {
            let pix1 = row * width + col - 6;
            let pix2 = pix1 + 3;
            let pix3 = row * width + col;
            slice[pix2 + 1] = ((slice[pix1 + 1] as i32 + slice[pix3 + 1] as i32 + 1) / 2) as u16;
            slice[pix2 + 2] = ((slice[pix1 + 2] as i32 + slice[pix3 + 2] as i32 + 1) / 2) as u16;
          }
        }
      }
      // Do vertical interpolation
      //          pixel n      pixel n+1       pixel n+2    pixel n+3       ...
      // row i  : [y1 Cb  Cr ] [ y2 Cb*  Cr* ] [y1 Cb  Cr ] [ y2 Cb*  Cr* ] ...
      // row i+1: [y3 Cb* Cr*] [ y4 Cb** Cr**] [y3 Cb* Cr*] [ y4 Cb** Cr**] ...
      // row i+2: [y1 Cb  Cr ] [ y2 Cb*  Cr* ] [y1 Cb  Cr ] [ y2 Cb*  Cr* ] ...
      // row i+3: [y3 Cb* Cr*] [ y4 Cb** Cr**] [y3 Cb* Cr*] [ y4 Cb** Cr**] ...
      if ljpeg.super_v() == 2 && slice.len() == width * 3 {
        for col in (0..width).step_by(3) {
          let pix1 = col;
          let pix2 = width + col;
          let pix3 = 2 * width + col;
          slice[pix2 + 1] = ((slice[pix1 + 1] as i32 + slice[pix3 + 1] as i32 + 1) / 2) as u16;
          slice[pix2 + 2] = ((slice[pix1 + 2] as i32 + slice[pix3 + 2] as i32 + 1) / 2) as u16;
        }
      }
    });

    /* Old non-parallel code
    if ljpeg.super_h() == 2 {
      for row in 0..height {
        for col in (6..width).step_by(6) {
          let pix1 = row * width + col - 6;
          let pix2 = pix1 + 3;
          let pix3 = row * width + col;
          image[pix2 + 1] = ((image[pix1 + 1] as i32 + image[pix3 + 1] as i32 + 1) / 2) as u16;
          image[pix2 + 2] = ((image[pix1 + 2] as i32 + image[pix3 + 2] as i32 + 1) / 2) as u16;
        }
      }
    }


    if ljpeg.super_v() == 2 {
      for row in (1..height - 1).step_by(2) {
        for col in (0..width).step_by(3) {
          let pix1 = (row - 1) * width + col;
          let pix2 = row * width + col;
          let pix3 = (row + 1) * width + col;
          image[pix2 + 1] = ((image[pix1 + 1] as i32 + image[pix3 + 1] as i32 + 1) / 2) as u16;
          image[pix2 + 2] = ((image[pix1 + 2] as i32 + image[pix3 + 2] as i32 + 1) / 2) as u16;
        }
      }
    }
    */
  }

  /// Convert YCbCr (YUV) data to linear RGB
  fn convert_to_rgb(&self, rawfile: &RawSource, cam: &Camera, ljpeg: &LjpegDecompressor, width: usize, height: usize, image: &mut [u16]) -> Result<()> {
    debug!("YUV2RGB: Regular WB: {:?}", self.get_wb(rawfile, cam));
    debug!("YUV2RGB: SRAW WB: {:?}", self.get_sraw_wb(rawfile, cam));
    debug!("Model ID: 0x{:X}", self.model_id.unwrap_or(0));
    check_yuv_layout(width, image.len())?;

    let do_interpolate = match std::env::var("RAWLER_CR2_YUV_INTERPOLATE") {
      Ok(value) => value.parse::<bool>().unwrap_or_else(|_| {
        log::warn!("RAWLER_CR2_YUV_INTERPOLATE must be true or false, not {:?}, using true", value);
        true
      }),
      Err(_) => true,
    };
    if do_interpolate {
      self.interpolate_yuv(ljpeg, width, height, image);
    }

    let coeffs = self.get_sraw_wb(rawfile, cam)?;
    let (c1, c2, c3) = if cam.find_hint("invert_sraw_wb") {
      let c1 = (1024.0 * 1024.0 / coeffs[0]) as i32;
      let c2 = coeffs[1] as i32;
      let c3 = (1024.0 * 1024.0 / coeffs[2]) as i32;
      (c1, c2, c3)
    } else {
      (coeffs[0] as i32, coeffs[1] as i32, coeffs[2] as i32)
    };

    // Starting with 40D, sRaw format was introduced. This uses
    // version 0. With 5D Mark II, version 1 gets used.
    // And with 5D Mark III, back to version 0 method
    // but without an offset of 512 for y.
    let version = if cam.find_hint("sraw_40d") {
      0
    } else if cam.find_hint("sraw_new") {
      2
    } else {
      1
    };

    let fw = self.get_firmware()?;
    debug!("Firmware: {:?}", fw);

    // This magic comes from dcraw.
    // Seems to because of rounding during interpolation, we need to
    // adjust the hue a little bit (only guessing)
    let hue = match self.model_id {
      None => 0,
      Some(model_id) => {
        if model_id >= 0x80000281 || (model_id == 0x80000218 && fw.unwrap_or(0) > 1000006) {
          (((ljpeg.super_h() * ljpeg.super_v()) - 1) >> 1) as i32
        } else {
          (ljpeg.super_h() * ljpeg.super_v()) as i32
        }
      }
    };
    debug!("SRAW hue correction: {:?}", hue);

    // Now calculate RGB for each YUV tuple.
    let coeffs = [c1 as i64, c2 as i64, c3 as i64];
    image.par_chunks_exact_mut(3).for_each(|pix| ycbcr_to_rgb(version, coeffs, hue as i64, pix));
    Ok(())
  }
}

/// Convert the YCbCr `pix` to RGB with the sRAW coefficients `coeffs` and
/// the conversion of `version`
///
/// The products are computed in i64: they overflow i32 for the
/// coefficients of crafted files, which come from the COLORDATA tag.
fn ycbcr_to_rgb(version: u8, coeffs: [i64; 3], hue: i64, pix: &mut [u16]) {
  let [c1, c2, c3] = coeffs;
  let y = pix[0] as i64;
  let cb = pix[1] as i64 - 16383;
  let cr = pix[2] as i64 - 16383;
  let (r, g, b) = match version {
    0 => {
      let y = y - 512; // correction for 40D and others
      (c1 * (y + cr), c2 * (y + ((-778 * cb - (cr << 11)) >> 12)), c3 * (y + cb))
    }
    1 => {
      // found in EOS 5D Mark II
      let cb = (cb << 2) + hue;
      let cr = (cr << 2) + hue;
      (
        c1 * (y + ((50 * cb + 22929 * cr) >> 14)),
        c2 * (y + ((-5640 * cb - 11751 * cr) >> 14)),
        c3 * (y + ((29040 * cb - 101 * cr) >> 14)),
      )
    }
    // found in EOS 5D Mark III and others
    _ => (c1 * (y + cr), c2 * (y + ((-778 * cb - (cr << 11)) >> 12)), c3 * (y + cb)),
  };
  let clamp = |value: i64| (value >> 8).clamp(0, 0xffff) as u16;
  pix[0] = clamp(r);
  pix[1] = clamp(g);
  pix[2] = clamp(b);
}

fn normalize_wb(raw_wb: [f32; 4]) -> [f32; 4] {
  debug!("CR2 raw wb: {:?}", raw_wb);
  // We never have more then RGB colors so far (no RGBE etc.)
  // So we combine G1 and G2 to get RGB wb.
  let div = raw_wb[1]; // G1 should be 1024 and we use this as divisor
  let mut norm = raw_wb;
  norm.iter_mut().for_each(|v| {
    if v.is_normal() {
      *v /= div
    }
  });
  [norm[0], (norm[1] + norm[2]) / 2.0, norm[3], f32::NAN]
}

/// Set the dimension of the decoded `image` to `width` x `height` samples,
/// an error if the number of samples differs. The dimension, not the data,
/// gives the number of samples, as an image for a dummy decode has no data.
fn set_dimension(image: &mut PixU16, width: usize, height: usize) -> Result<()> {
  let dim = image.dim();
  if width.checked_mul(height) != Some(dim.w * dim.h) {
    return Err(decoder_error!(
      "CR2: image of {}x{} samples does not match the {}x{} decoded samples",
      width,
      height,
      dim.w,
      dim.h
    ));
  }
  image.update_dimension(Dim2::new(width, height));
  Ok(())
}

/// Check that YCbCr data of `len` samples has rows of `width` samples of
/// 3 components each, as the interpolation and conversion to RGB expect
fn check_yuv_layout(width: usize, len: usize) -> Result<()> {
  if width == 0 || !width.is_multiple_of(3) || !len.is_multiple_of(width) {
    return Err(decoder_error!("CR2: sRAW data of {} samples has no rows of {} YCbCr samples", len, width));
  }
  Ok(())
}

/// Copy `len` samples of `input` at `from` to `out` at `to`, an error if
/// they are out of bounds
fn copy_samples(out: &mut [u16], to: usize, input: &[u16], from: usize, len: usize) -> Result<()> {
  let out_of_bounds = || decoder_error!("CR2: stripe of {} samples at {} is outside of the image", len, from);
  let src = from.checked_add(len).and_then(|end| input.get(from..end)).ok_or_else(out_of_bounds)?;
  let dst = to.checked_add(len).and_then(|end| out.get_mut(to..end)).ok_or_else(out_of_bounds)?;
  dst.copy_from_slice(src);
  Ok(())
}

/// Put the vertical stripes of `fieldwidths` samples of the decoded LJPEG
/// data `input` in place in `out`, an image of `width` x `height` samples
///
/// The output for full height of a vertical stripe is composed by the lines
/// of all input stripes N:
/// outb(line0) = slice[0](line[0])
/// outb(line1) = slice[1](line[0])
/// outb(line2) = slice[N-1](line[0])
fn unstripe(input: &[u16], out: &mut [u16], width: usize, height: usize, fieldwidths: impl Iterator<Item = usize>) -> Result<()> {
  let mut fieldstart = 0;
  let mut fieldpos = 0;
  for fieldwidth in fieldwidths {
    for row in 0..height {
      copy_samples(out, row * width + fieldstart, input, fieldpos + row * fieldwidth, fieldwidth)?;
    }
    fieldstart += fieldwidth;
    fieldpos += fieldwidth * height;
  }
  Ok(())
}

/// Put `nfields` vertical stripes of `fieldwidth` samples of the decoded
/// LJPEG data `input` in place in `out`, an image of `width` x `height`
/// samples. The LJPEG data has 2 rows of `input_width` samples at a time.
fn unstripe_two_rows(input: &[u16], input_width: usize, out: &mut [u16], width: usize, height: usize, fieldwidth: usize, nfields: usize) -> Result<()> {
  if input_width == 0 {
    return Err(decoder_error!("CR2: LJPEG data has a width of 0"));
  }
  let mut fieldstart = 0;
  let mut inpos = 0;
  for _ in 0..nfields {
    for row in (0..height).step_by(2) {
      for col in (0..fieldwidth).step_by(3) {
        copy_samples(out, row * width + fieldstart + col, input, inpos, 3)?;
        copy_samples(out, (row + 1) * width + fieldstart + col, input, inpos + input_width, 3)?;
        inpos += 3;
        if inpos % input_width == 0 {
          // we've used a full input line and we're reading 2 by 2 so skip one
          inpos += input_width;
        }
      }
    }
    fieldstart += fieldwidth;
  }
  Ok(())
}

/// Firmware version `fw` as a number with 3 digits for each part, like
/// 1000006 for "Firmware Version 1.0.6". None if a part is empty or the
/// number overflows.
fn firmware_number(fw: &str) -> Option<u32> {
  let version: String = fw.chars().filter(|c| c.is_ascii_digit() || c == &'.').collect();
  version.split('.').rev().enumerate().try_fold(0_u32, |number, (i, part)| {
    let part: u32 = part.parse().ok()?;
    number.checked_add(10_u32.checked_pow(i as u32 * 3)?.checked_mul(part)?)
  })
}

/// Crop of the SensorInfo makernote `values`, at index 5 to 8. Right and
/// bottom are the last column and row. None if they are missing or before
/// left and top.
fn sensor_info_crop(values: &[u16]) -> Option<Rect> {
  match values.get(5..9) {
    Some(&[left, top, right, bottom]) if left <= right && top <= bottom => Some(Rect::new_with_points(
      Point::new(left as usize, top as usize),
      Point::new(right as usize + 1, bottom as usize + 1),
    )),
    _ => None,
  }
}

/// First value of custom function `function` in the CustomFunc2 makernote
///
/// The makernote starts with its size and the number of groups. Each group has
/// a number, its byte length from the length on and the number of functions.
/// Each function has an id, the number of values and the values.
fn custom_function(custom_functions: &Value, function: u32) -> Option<u32> {
  let value = |index: usize| custom_functions.get_u32(index).ok().flatten();
  let mut group = 2;
  for _ in 0..value(1)? {
    let end = group + 1 + value(group + 1)? as usize / 4;
    let mut pos = group + 3;
    while pos + 2 <= end {
      let (id, count) = (value(pos)?, value(pos + 1)? as usize);
      if id == function && count > 0 {
        return value(pos + 2);
      }
      pos += 2 + count;
    }
    group = end;
  }
  None
}

crate::tags::tiff_tag_enum!(Cr2MakernoteTag);

/// Specific Canon CR2 Makernotes tags.
/// These are only related to the Makernote IFD.
#[derive(Debug, Copy, Clone, PartialEq, enumn::N)]
#[repr(u16)]
pub enum Cr2MakernoteTag {
  CameraSettings = 0x0001,
  FocalLen = 0x0002,
  FlashInfo = 0x0003,
  ShotInfo = 0x0004,
  Panorama = 0x0005,
  ImageType = 0x0006,
  FirmwareVer = 0x0007,
  FileNumber = 0x0008,
  OwnerName = 0x0009,
  UnknownD30 = 0x000a,
  SerialNum = 0x000c,
  CameraInfo = 0x000d,
  FileLen = 0x000e,
  CustomFunc = 0x000f,
  ModelId = 0x0010,
  MovieInfo = 0x0011,
  AFInfo = 0x0012,
  ThumbArea = 0x0013,
  SerialFormat = 0x0014,
  SuperMacro = 0x001a,
  DateStampMode = 0x001c,
  MyColors = 0x001d,
  FirmwareRev = 0x001e,
  Categories = 0x0023,
  FaceDetect1 = 0x0024,
  FaceDetect2 = 0x0025,
  AFInfo2 = 0x0026,
  ContrastInfo = 0x0027,
  ImgUniqueID = 0x0028,
  WBInfo = 0x0029,
  FaceDetect3 = 0x002f,
  TimeInfo = 0x0035,
  BatteryType = 0x0038,
  AFInfo3 = 0x003c,
  RawDataOffset = 0x0081,
  OrigDecisionDataOffset = 0x0083,
  CustomFunc1D = 0x0090,
  PersFunc = 0x0091,
  PersFuncValues = 0x0092,
  FileInfo = 0x0093,
  AFPointsInFocus1D = 0x0094,
  LensModel = 0x0095,
  InternalSerial = 0x0096,
  DustRemovalData = 0x0097,
  CropInfo = 0x0098,
  CustomFunc2 = 0x0099,
  AspectInfo = 0x009a,
  ProcessingInfo = 0x00a0,
  ToneCurveTable = 0x00a1,
  SharpnessTable = 0x00a2,
  SharpnessFreqTable = 0x00a3,
  WhiteBalanceTable = 0x00a4,
  ColorBalance = 0x00a9,
  MeasuredColor = 0x00aa,
  ColorTemp = 0x00ae,
  CanonFlags = 0x00b0,
  ModifiedInfo = 0x00b1,
  TnoeCurveMatching = 0x00b2,
  WhiteBalanceMatching = 0x00b3,
  ColorSpace = 0x00b4,
  PreviewImageInfo = 0x00b6,
  VRDOffset = 0x00d0,
  SensorInfo = 0x00e0,
  ColorData = 0x4001,
  CRWParam = 0x4002,
  ColorInfo = 0x4003,
  Flavor = 0x4005,
  PictureStyleUserDef = 0x4008,
  PictureStylePC = 0x4009,
  CustomPictureStyleFileName = 0x4010,
  AFMicroAdj = 0x4013,
  VignettingCorr = 0x4015,
  VignettingCorr2 = 0x4016,
  LightningOpt = 0x4018,
  LensInfo = 0x4019,
  AmbienceInfo = 0x4020,
  MultiExp = 0x4021,
  FilterInfo = 0x4024,
  HDRInfo = 0x4025,
  AFConfig = 0x4028,
  RawBurstModeRoll = 0x403f,
}

//const CR2_MODEL_40D: u32 = 0x80000190;

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn ycbcr_to_rgb_does_not_overflow() {
    for version in 0..3 {
      // Coefficients of 1 << 8 keep the values
      let mut pix = [1000, 16383, 16383];
      ycbcr_to_rgb(version, [256; 3], 0, &mut pix);
      let y = if version == 0 { 488 } else { 1000 };
      assert_eq!(pix, [y; 3]);
      // The largest values with coefficients that overflow i32 are clamped
      let mut pix = [u16::MAX; 3];
      ycbcr_to_rgb(version, [i32::MAX as i64; 3], 7, &mut pix);
      assert_eq!([pix[0], pix[2]], [u16::MAX; 2]);
    }
  }

  #[test]
  fn dimensions() {
    let mut image = PixU16::new(6, 2);
    assert!(set_dimension(&mut image, 3, 4).is_ok());
    assert_eq!(image.dim(), Dim2::new(3, 4));
    assert!(set_dimension(&mut image, 5, 2).is_err());
    assert!(set_dimension(&mut image, usize::MAX, 2).is_err());
    // Images of a dummy decode have no data
    assert!(set_dimension(&mut PixU16::new_uninit(6, 2), 12, 1).is_ok());
    assert!(check_yuv_layout(6, 12).is_ok());
    assert!(check_yuv_layout(0, 12).is_err());
    assert!(check_yuv_layout(4, 12).is_err());
    assert!(check_yuv_layout(9, 12).is_err());
  }

  #[test]
  fn stripes() -> Result<()> {
    // 2 stripes of 2 and 1 samples of an image of 3 x 2 samples
    let input = [1, 2, 3, 4, 5, 6];
    let mut out = [0; 6];
    unstripe(&input, &mut out, 3, 2, [2, 1].into_iter())?;
    assert_eq!(out, [1, 2, 5, 3, 4, 6]);
    // Stripes beyond the decoded data and the image
    assert!(unstripe(&input, &mut out, 3, 2, [2, 2].into_iter()).is_err());
    assert!(unstripe(&input, &mut out, 3, 2, [usize::MAX].into_iter()).is_err());
    // 2 rows at a time, a stripe of 3 samples of an image of 3 x 2 samples
    let mut out = [0; 6];
    unstripe_two_rows(&input, 3, &mut out, 3, 2, 3, 1)?;
    assert_eq!(out, input);
    assert!(unstripe_two_rows(&input, 0, &mut out, 3, 2, 3, 1).is_err());
    assert!(unstripe_two_rows(&input, 3, &mut out, 3, 2, 6, 1).is_err());
    Ok(())
  }

  #[test]
  fn firmware_numbers() {
    assert_eq!(firmware_number("Firmware Version 1.0.6"), Some(1000006));
    assert_eq!(firmware_number("1.1.1.2"), Some(1001001002));
    assert_eq!(firmware_number("1.0.300"), Some(1000300));
    assert_eq!(firmware_number("1..2"), None);
    assert_eq!(firmware_number("1.0."), None);
    assert_eq!(firmware_number("Firmware"), None);
    assert_eq!(firmware_number("1.0.0.0.6"), None);
  }

  #[test]
  fn sensor_info_crops() {
    let values = [0, 5568, 3708, 0, 0, 84, 50, 5567, 3707];
    assert_eq!(
      sensor_info_crop(&values),
      Some(Rect::new_with_points(Point::new(84, 50), Point::new(5568, 3708)))
    );
    // Too short, right before left, bottom before top
    assert_eq!(sensor_info_crop(&values[..8]), None);
    assert_eq!(sensor_info_crop(&[0, 0, 0, 0, 0, 84, 50, 80, 3707]), None);
    assert_eq!(sensor_info_crop(&[0, 0, 0, 0, 0, 84, 50, 5567, 40]), None);
  }
}
