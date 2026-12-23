// SPDX-License-Identifier: LGPL-2.1-only
// Copyright 2021 Daniel Vogelbacher <daniel@chaospixel.com>

use image::DynamicImage;
use log::{debug, warn};
use num::Zero;
use std::convert::{TryFrom, TryInto};
use std::fmt::Debug;
use std::sync::Arc;

use crate::bits::Endian;
use crate::decoders::makernotes::{CR3_CTMD_RECORD_BASE, MakernoteSection, VirtualMakernotes};
use crate::decoders::*;
#[cfg(feature = "crx")]
use crate::decompressors::crx::decompress_crx_image;
use crate::envparams::{rawler_crx_raw_trak, rawler_ignore_previews};
use crate::exif::ExifGPS;
use crate::formats::bmff::FileBox;
use crate::formats::bmff::ext_cr3::cmp1::Cmp1Box;
use crate::formats::bmff::ext_cr3::cr3desc::Cr3DescBox;
use crate::formats::bmff::ext_cr3::iad1::{Iad1Box, Iad1Type};
use crate::formats::bmff::trak::TrakBox;
use crate::formats::tiff::reader::TiffReader;
use crate::formats::tiff::{Entry, GenericTiffReader, Rational, SRational, Value};
use crate::imgop::{Dim2, Point, Rect};
use crate::lens::{LensDescription, LensId, LensResolver};
use crate::{RawImage, pumps::ByteStream};

const CANON_CN_MOUNT: &str = "cn-mount";
const CANON_EF_MOUNT: &str = "ef-mount";
const CANON_RF_MOUNT: &str = "rf-mount";

/// Decoder for CR3 and CRM files
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Cr3Decoder<'a> {
  camera: CameraLookup,
  rawloader: &'a RawLoader,
  bmff: Bmff,
  // Basic EXIF information
  cmt1: GenericTiffReader,
  // EXIF
  cmt2: GenericTiffReader,
  // Makernotes
  cmt3: GenericTiffReader,
  // GPS
  cmt4: GenericTiffReader,
  // Metadata cache
  md_cache: DecoderCache<Cr3Metadata>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
struct Cr3Metadata {
  ctmd_exposure: Option<CtmdExposureInfo>,
  ctmd_focallen: Option<Rational>,
  ctmd_rec7_exif: Option<GenericTiffReader>,
  ctmd_rec7_makernotes: Option<GenericTiffReader>,
  // CTMD Makernotes: COLORDATA
  ctmd_rec8: Option<GenericTiffReader>,
  ctmd_rec9: Option<GenericTiffReader>,
  xpacket: Option<Vec<u8>>,
  image_unique_id: Option<[u8; 16]>,
  lens_description: Option<&'static LensDescription>,
  exif: Option<GenericTiffReader>,
  makernotes: Option<GenericTiffReader>,
  wb: Option<[f32; 4]>,
  blacklevels: Option<[u16; 4]>,
  whitelevel: Option<u16>,
}

#[allow(dead_code)]
const CR3_CTMD_BLOCK_EXIFIFD: u16 = 0x8769;
const CR3_CTMD_BLOCK_MAKERNOTES: u16 = 0x927c;

/// Scale of Light Raw data to Standard Raw data of the same exposure, measured
/// on the EOS R5 and EOS R5 Mark II
const LIGHT_RAW_SCALE: f32 = 0.7;

/// Type values for CCTP records
#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
enum Cr3ImageType {
  CrxBix = 0,
  CrxSmall = 1,
  PreviewBig = 2,
  Ctmd = 3,
  CrxDual = 4,
}

impl<'a> Cr3Decoder<'a> {
  /// Construct new CR3 or CRM deocder
  pub fn new(_rawfile: &RawSource, bmff: Bmff, rawloader: &'a RawLoader) -> Result<Cr3Decoder<'a>> {
    if let Some(Cr3DescBox { cmt1, cmt2, cmt3, cmt4, .. }) = bmff.filebox.moov.cr3desc.as_ref() {
      let mode = Self::get_mode(cmt3.tiff.root_ifd())?;
      let camera = rawloader.lookup_camera_with_mode(cmt1.tiff.root_ifd(), mode)?;
      let decoder = Cr3Decoder {
        camera,
        rawloader,
        cmt1: cmt1.tiff.clone(),
        cmt2: cmt2.tiff.clone(),
        cmt3: cmt3.tiff.clone(),
        cmt4: cmt4.tiff.clone(),
        bmff,
        md_cache: DecoderCache::new(),
      };
      Ok(decoder)
    } else {
      Err(RawlerError::decoder_failed("It's not a CR3 file: CMT boxes not found."))
    }
  }

  // Search for quality tag inside makernotes and derive
  // our mode string for configuration.
  fn get_mode(makernotes: &IFD) -> Result<&str> {
    Ok(if let Some(entry) = makernotes.get_entry(0x0001) {
      match entry.force_u16(3) {
        4 => "raw",
        7 => "craw",
        130 => "crm",
        131 => "crm",
        _ => "undefined",
      }
    } else {
      "undefined"
    })
  }

  /// Get trak from moov box
  fn moov_trak(&self, trak_id: usize) -> Option<&TrakBox> {
    self.bmff.filebox.moov.traks.get(trak_id)
  }

  /// Get IAD1 box for specific trak
  fn iad1_box(&self, trak_idx: usize) -> Option<&Iad1Box> {
    let trak = self.moov_trak(trak_idx)?;
    let craw = trak.mdia.minf.stbl.stsd.craw.as_ref();
    craw.and_then(|craw| craw.cdi1.as_ref()).map(|cdi1| &cdi1.iad1)
  }

  /// Get CMP1 box for specific trak
  fn cmp1_box(&self, trak_idx: usize) -> Option<&Cmp1Box> {
    let trak = self.moov_trak(trak_idx)?;
    let craw = trak.mdia.minf.stbl.stsd.craw.as_ref();
    craw.and_then(|craw| craw.cmp1.as_ref())
  }

  /// Read CTMD records for given sample
  /// Each sample (for movie files) have their own CTMD records
  fn read_ctmd(&self, rawfile: &RawSource, sample_idx: usize) -> Result<Option<Ctmd>> {
    // Search for a trak which has a CTMD box (there should be only one)
    if let Some(ctmd_trak_index) = self
      .bmff
      .filebox
      .moov
      .traks
      .iter()
      .enumerate()
      .find(|(_, trak)| trak.mdia.minf.stbl.stsd.ctmd.is_some())
      .map(|(id, _)| id)
    {
      log::debug!("CTMD trak_index: {}", ctmd_trak_index);
      let ctmd_trak = &self.bmff.filebox.moov.traks[ctmd_trak_index];
      let (offset, size) = ctmd_trak
        .mdia
        .minf
        .stbl
        .get_sample_offset(sample_number(sample_idx).ok_or_else(|| decoder_error!("CTMD sample index {} out of bound", sample_idx))?)
        .ok_or_else(|| decoder_error!("CTMD sample index {} out of bound", sample_idx))?;
      debug!("CR3 CTMD mdat offset for sample_idx {}: {}, len: {}", sample_idx, offset, size);
      let buf = rawfile
        .subview(offset as u64, size as u64)
        .map_err(|e| RawlerError::with_io_error("CR3: failed to read CTMD", rawfile.path(), e))?;

      //dump_buf("/tmp/ctmd.buf", &buf);
      let mut substream = ByteStream::new(buf, Endian::Little);
      let ctmd = Ctmd::new(&mut substream)?;
      Ok(Some(ctmd))
    } else {
      log::warn!("No CTMD trak found");
      Ok(None)
    }
  }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Cr3Format {
  pub filebox: FileBox,
}

impl<'a> Decoder for Cr3Decoder<'a> {
  fn format_dump(&self) -> FormatDump {
    FormatDump::Cr3(Cr3Format {
      filebox: self.bmff.filebox.clone(),
    })
  }

  fn raw_metadata(&self, file: &RawSource, params: &RawDecodeParams) -> Result<RawMetadata> {
    let cr3md = self.read_cr3_metadata(file, params)?;

    let mut exif = Exif::default();
    exif.extend_from_ifd(self.cmt1.root_ifd())?;
    exif.extend_from_ifd(self.cmt2.root_ifd())?;
    exif.extend_from_gps_ifd(self.cmt4.root_ifd())?;

    if exif.gps.is_none() {
      exif.gps = Some(ExifGPS::default());
    }

    if let Some(gps) = &mut exif.gps {
      for (tag, entry) in self.cmt4.root_ifd().entries() {
        match tag {
          // Special handling for Exif.GPSInfo.GPSLatitude and Exif.GPSInfo.GPSLongitude.
          // Exif.GPSInfo.GPSTimeStamp is wrong, too and can be fixed with the same logic.
          // Canon CR3 contains only two rationals, but these tags are specified as a vector
          // of three reationals (degrees, minutes, seconds).
          // We fix this by extending with 0/1 as seconds value.
          0x0002 | 0x0004 | 0x0007 => match &entry.value {
            Value::Rational(v) => {
              let fixed_value = if v.len() == 2 { vec![v[0], v[1], Rational::new(0, 1)] } else { v.clone() };
              match tag {
                0x0002 => gps.gps_latitude = fixed_value.try_into().ok(),
                0x0004 => gps.gps_longitude = fixed_value.try_into().ok(),
                0x0007 => gps.gps_timestamp = fixed_value.try_into().ok(),
                _ => unreachable!(),
              }
            }
            _ => {
              warn!("CR3: Exif.GPSInfo.GPSLatitude and Exif.GPSInfo.GPSLongitude expected to be of type RATIONAL, GPS data is ignored");
            }
          },
          _ => {}
        }
      }
    }

    let mut mdata = RawMetadata::new_with_lens(self.camera.metadata(), exif, cr3md.lens_description.cloned());

    if let Some(unique_id) = &cr3md.image_unique_id {
      // For CR3, we use the already included Makernote tag with unique image ID
      mdata.unique_image_id = Some(u128::from_le_bytes(*unique_id));
    }

    Ok(mdata)
  }

  fn xpacket(&self, file: &RawSource, params: &RawDecodeParams) -> Result<Option<Vec<u8>>> {
    let cr3md = self.read_cr3_metadata(file, params)?;
    Ok(cr3md.xpacket)
  }

  /// CR3 can store multiple samples in trak
  fn raw_image_count(&self) -> Result<usize> {
    let raw_trak_id = rawler_crx_raw_trak()
      .or_else(|| self.get_trak_index(Cr3ImageType::CrxBix))
      .ok_or_else(|| RawlerError::decoder_failed("Unable to find trak index"))?;
    let moov_trak = self
      .moov_trak(raw_trak_id)
      .ok_or_else(|| decoder_error!("Unable to get MOOV trak {}", raw_trak_id))?;
    Ok(moov_trak.mdia.minf.stbl.stsz.sample_count as usize)
  }

  /// Decode raw image
  fn raw_image(&self, file: &RawSource, params: &RawDecodeParams, dummy: bool) -> Result<RawImage> {
    let camera = self.camera.supported()?;
    let sample_idx = params.image_index;
    if sample_idx >= self.raw_image_count()? {
      return Err(decoder_error!("Raw image index {} out of range ({})", sample_idx, self.raw_image_count()?));
    }

    let cr3md = self.read_cr3_metadata(file, params)?;

    if let Some(cr3desc) = &self.bmff.filebox.moov.cr3desc {
      for item in cr3desc.cctp.ccdts.iter() {
        log::debug!("CCDT: trak {} type {} dual {}", item.trak_index, item.image_type, item.dual_pixel);
      }
    }

    let raw_trak_id = rawler_crx_raw_trak()
      .or_else(|| self.get_trak_index(Cr3ImageType::CrxBix))
      .ok_or_else(|| RawlerError::decoder_failed("Unable to find trak index"))?;

    // Load trak with raw MDAT section
    let moov_trak = self
      .moov_trak(raw_trak_id)
      .ok_or_else(|| decoder_error!("Unable to get MOOV trak {}", raw_trak_id))?;
    let (offset, size) = moov_trak
      .mdia
      .minf
      .stbl
      .get_sample_offset(sample_idx as u32 + 1)
      .ok_or_else(|| decoder_error!("stbl sample not found"))?;
    debug!("RAW mdat offset: {}, len: {}", offset, size);

    let cmp1 = self
      .cmp1_box(raw_trak_id)
      .ok_or_else(|| decoder_error!("CMP1 box not found for trak {}", raw_trak_id))?;
    debug!("cmp1 mdat hdr size: {}", cmp1.mdat_hdr_size);

    let mut wb = cr3md.wb.unwrap_or_else(|| {
      // This is known for R5 C CRM Standard-Raw files
      log::warn!("No WB info in CR3 metadata found, fallback to 1.0 coefficients");
      [1.0, 1.0, 1.0, f32::NAN]
    });
    let mut whitelevel = cr3md.whitelevel.unwrap_or(((1_u32 << camera.bps.unwrap_or(16)) - 1) as u16);

    // Special handling for CRM movie files
    if let Some(entry) = self.cmt3.get_entry(0x0001) {
      if 130 == entry.force_u16(3) {
        // Light Raw
        // WB is already applied, use 1.0
        wb = [1.0, 1.0, 1.0, f32::NAN];
        // The data is scaled down, but the metadata has the white level of Standard Raw
        let black = cr3md.blacklevels.map_or(0, |levels| levels[0]);
        whitelevel = black + (whitelevel.saturating_sub(black) as f32 * LIGHT_RAW_SCALE) as u16;
      }
      if 131 == entry.force_u16(3) { // Standard Raw
        // Nothing special for Standard raw
      }
    }

    let image = if !dummy {
      require_feature!("crx", "the CRX decompression of Canon CR3 files", {
        // Raw data buffer
        let buf = file
          .subview(offset as u64, size as u64)
          .map_err(|e| RawlerError::with_io_error("CR3: failed to read raw data", file.path(), e))?;
        PixU16::new_with(
          decompress_crx_image(buf, cmp1).map_err(|e| decoder_error!("Failed to decode raw").context(e))?,
          cmp1.f_width as usize,
          cmp1.f_height as usize,
        )
      })
    } else {
      PixU16::new_uninit(cmp1.f_width as usize, cmp1.f_height as usize)
    };

    let cpp = 1;
    let blacklevel = cr3md.blacklevels.map(|x| BlackLevel::new(&x, camera.cfa.width, camera.cfa.height, cpp));
    let whitelevel = WhiteLevel(vec![whitelevel as u32]);
    let photometric = RawPhotometricInterpretation::Cfa(CFAConfig::new_from_camera(camera));
    let mut img = RawImage::new(camera.clone(), image, cpp, wb, photometric, blacklevel, Some(whitelevel), dummy);
    img.orientation = Orientation::from_tiff(self.cmt1.root_ifd());
    img.baseline_exposure = self
      .cmt3
      .get_entry(Cr3MakernoteTag::LightningOpt)
      .and_then(|entry| highlight_tone_priority_exposure(&entry.value))
      .or_else(|| self.cmt3.get_entry(Cr3MakernoteTag::LogInfo).and_then(|entry| canon_log_exposure(&entry.value)));

    // IAD1 box contains sensor information
    // We use the sensor crop from IAD1 as recommended image crop.
    let dim = img.dim();
    match self.iad1_box(raw_trak_id) {
      Some(iad1) => {
        match &iad1.iad1_type {
          // IAD1 (small, used for CRM movie files), the crop is used as ActiveArea
          Iad1Type::Small(small) => {
            img.crop_area = iad1_rect(
              small.crop_left_offset,
              small.crop_top_offset,
              small.crop_right_offset,
              small.crop_bottom_offset,
              dim,
            );
            if img.crop_area.is_none() {
              warn!("IAD1 has no valid crop: {:?}", small);
            }
            img.active_area = img.crop_area;
          }
          // IAD1 (big, used for full size raws)
          Iad1Type::Big(big) => {
            let rect_crop = iad1_rect(big.crop_left_offset, big.crop_top_offset, big.crop_right_offset, big.crop_bottom_offset, dim);
            img.crop_area = rect_crop;

            // The active area of R5 1.6 crop files ends at row 3513, but the image
            // has 3510 rows, so it is limited to the image.
            let rect_active = iad1_rect(
              big.active_area_left_offset,
              big.active_area_top_offset,
              big.active_area_right_offset,
              big.active_area_bottom_offset,
              dim,
            );
            log::debug!("IAD1 active area: {:?}", rect_active);
            img.active_area = match (rect_crop, rect_active) {
              (Some(crop), Some(active)) if crop_in_active_area(crop, active) => Some(active),
              // After applying the active area the crop is out of bounds. This is
              // known to happen with R5II 1.6 crop raw files, the active_area in
              // IAD1 is ignored and the crop is used instead.
              (Some(crop), active) => {
                if camera.find_hint("activearea_bug") {
                  log::debug!("Raw file has invalid active_area parameters in IAD1, using crop_area instead");
                } else {
                  warn!(
                    "IAD1 crop {:?} is not inside the active area {:?}, using the crop. Does the camera need the activearea_bug hint?",
                    crop, active
                  );
                }
                Some(crop)
              }
              (None, active) => {
                warn!("IAD1 has no valid crop: {:?}", big);
                active
              }
            };

            // CR3 images have no masked areas: the left and top borders of IAD1
            // are not only optical black, and ColorData has the black level.
          }
        }
      }

      None => {
        warn!("No IAD1 box found for sensor data");
      }
    }
    debug!("Canon active area: {:?}", img.active_area);
    debug!("Canon crop area: {:?}", img.crop_area);
    debug!("Black areas: {:?}", img.blackareas);
    Ok(img)
  }

  fn check_supported(&self) -> Result<()> {
    self.camera.supported().map(|_| ())
  }

  /// The small thumbnail JPEG (160x120) of the THMB box
  fn thumbnail_image(&self, file: &RawSource, params: &RawDecodeParams) -> Result<Option<DynamicImage>> {
    if rawler_ignore_previews() {
      return Ok(None);
    }
    // There is one thumbnail per file, roll files have none for the other images
    if params.image_index != 0 {
      return Ok(None);
    }
    match self.bmff.filebox.moov.cr3desc.as_ref().map(|desc| &desc.thmb) {
      Some(thmb) if thmb.jpeg_len > 0 => load_embedded_jpeg(file, thmb.jpeg_offset, thmb.jpeg_len as u64, "THMB thumbnail"),
      _ => Ok(None),
    }
  }

  /// The full size JPEG of the preview trak
  fn full_image(&self, file: &RawSource, params: &RawDecodeParams) -> Result<Option<DynamicImage>> {
    if rawler_ignore_previews() {
      return Ok(None);
    }

    let sample_idx = params.image_index;
    let preview_trak_id = self.get_trak_index(Cr3ImageType::PreviewBig).unwrap_or(0);
    let preview_trak = self
      .moov_trak(preview_trak_id)
      .ok_or_else(|| decoder_error!("Unable to get preview trak {}", preview_trak_id))?;

    let preview_count = preview_trak.mdia.minf.stbl.stsz.sample_count as usize;
    if sample_idx >= preview_count {
      warn!(
        "CR3 preview sample index {} out of range for trak {} ({} samples)",
        sample_idx, preview_trak_id, preview_count
      );
      return Ok(None);
    }

    let (offset, size) = preview_trak
      .mdia
      .minf
      .stbl
      .get_sample_offset(sample_idx as u32 + 1)
      .ok_or_else(|| decoder_error!("CR3 preview sample {} not found in trak {}", sample_idx, preview_trak_id))?;

    debug!(
      "JPEG full image trak: {}, sample_idx: {}, mdat offset: {}, len: {}",
      preview_trak_id, sample_idx, offset, size
    );

    load_embedded_jpeg(
      file,
      offset as u64,
      size as u64,
      &format!("preview trak {} sample {}", preview_trak_id, sample_idx),
    )
  }

  /// The preview JPEG (1620 pixels wide for most cameras) of the PRVW box,
  /// the full size JPEG if there is none
  fn preview_image(&self, file: &RawSource, params: &RawDecodeParams) -> Result<Option<DynamicImage>> {
    if rawler_ignore_previews() {
      return Err(RawlerError::decoder_failed("Unable to extract preview image"));
    }
    // There is one PRVW box per file, roll files have only the full size
    // JPEG for the other images
    if params.image_index == 0 {
      if let Some(prvw) = self.bmff.filebox.cr3preview.as_ref().and_then(|preview| preview.prvw.as_ref()) {
        if let Some(img) = load_embedded_jpeg(file, prvw.jpeg_offset, prvw.jpeg_len as u64, "PRVW preview")? {
          return Ok(Some(img));
        }
      }
    }
    self.full_image(file, params)
  }

  fn ifd(&self, file: &RawSource, params: &RawDecodeParams, wk_ifd: WellKnownIFD) -> Result<Option<Arc<IFD>>> {
    Ok(match wk_ifd {
      // The basic EXIF tags, the EXIF tags and the GPS tags are in separate CMT boxes
      WellKnownIFD::Root => Some(Arc::new(self.cmt1.root_ifd().clone())),
      WellKnownIFD::Exif => Some(Arc::new(self.cmt2.root_ifd().clone())),
      WellKnownIFD::ExifGps => Some(Arc::new(self.cmt4.root_ifd().clone())),
      WellKnownIFD::Makernote => Some(Arc::new(self.cmt3.root_ifd().clone())),
      WellKnownIFD::VirtualMakernotes => {
        let mut container = VirtualMakernotes::new(self.format_hint());
        if let Some(Cr3DescBox { cmt1, cmt2, cmt3, cmt4, .. }) = self.bmff.filebox.moov.cr3desc.as_ref() {
          container.add_blob(MakernoteSection::Cr3Cmt1, cmt1.data.clone(), Some(cmt1.tiff.root_ifd().clone()));
          container.add_blob(MakernoteSection::Cr3Cmt2, cmt2.data.clone(), Some(cmt2.tiff.root_ifd().clone()));
          container.add_blob(MakernoteSection::Cr3Cmt3, cmt3.data.clone(), Some(cmt3.tiff.root_ifd().clone()));
          container.add_blob(MakernoteSection::Cr3Cmt4, cmt4.data.clone(), Some(cmt4.tiff.root_ifd().clone()));
        }
        if let Some(ctmd) = self.read_ctmd(file, params.image_index)? {
          for (rec_type, record) in &ctmd.records {
            if *rec_type > 0xFF {
              warn!("CTMD record type {} is out of range, ignoring it", rec_type);
              continue;
            }
            let tag = CR3_CTMD_RECORD_BASE + rec_type;
            // The TIFF blocks of the record as a nested container
            let mut blocks = VirtualMakernotes::nested();
            for (block_tag, data) in &record.blocks {
              let parsed = match GenericTiffReader::new_with_buffer(data, 0, 0, Some(0)) {
                Ok(tiff) => Some(tiff.root_ifd().clone()),
                Err(err) => {
                  warn!("Failed to parse CTMD record {} block 0x{:X}: {}", rec_type, block_tag, err);
                  None
                }
              };
              blocks.add_blob(*block_tag, data.clone(), parsed);
            }
            container.add_blob(tag, record.payload.clone(), blocks.build());
          }
        }
        container.build().map(Arc::new)
      }
      _ => None,
    })
  }

  fn format_hint(&self) -> FormatHint {
    FormatHint::CR3
  }
}

impl<'a> Cr3Decoder<'a> {
  fn read_lens_id(&self) -> Result<LensId> {
    // The lens ID is at index 22 of CameraSettings and 61 of FileInfo, 0 if missing
    let value = |tag: Cr3MakernoteTag, index: usize| match self.cmt3.get_entry(tag) {
      Some(Entry { value: Value::Short(v), .. }) => v.get(index).map_or(0, |v| *v as u32),
      _ => 0,
    };
    Ok((value(Cr3MakernoteTag::CameraSettings, 22), value(Cr3MakernoteTag::FileInfo, 61)))
  }

  /// The EXIF LensSpecification, which tells lenses sharing an id apart.
  fn read_lens_spec(&self) -> Option<[Rational; 4]> {
    if let Some(Entry { value: Value::Rational(v), .. }) = self.cmt2.get_entry(ExifTag::LensSpecification) {
      return v.clone().try_into().ok();
    }
    None
  }

  fn read_lens_name(&self) -> Result<Option<&String>> {
    if let Some(Entry {
      value: crate::formats::tiff::Value::Ascii(lens_id),
      ..
    }) = self.cmt2.get_entry(ExifTag::LensModel)
    {
      return Ok(lens_id.strings().get(0));
    }
    Ok(None)
  }

  fn read_cr3_metadata(&self, rawfile: &RawSource, params: &RawDecodeParams) -> Result<Cr3Metadata> {
    if let Some(md) = self.md_cache.get(params) {
      return Ok(md);
    }
    let mut md = Cr3Metadata::default();

    if let Some(Entry {
      value: crate::formats::tiff::Value::Byte(v),
      ..
    }) = self.cmt3.get_entry(Cr3MakernoteTag::ImgUniqueID)
    {
      if v.len() == 16 {
        debug!("CR3 makernote ImgUniqueID: {:x?}", v);
        md.image_unique_id = Some(
          v.as_slice()
            .try_into()
            .map_err(|_| RawlerError::decoder_failed("Invalid ImgUniqueID slice size"))?,
        );
      }
    }

    if let Some(entry) = self.cmt3.get_entry(0x0001) {
      let quality = match entry.force_u16(3) {
        4 => "RAW",
        5 => "Superfine",
        7 => "CRAW",
        130 => "LightRaw",
        131 => "StandardRaw",
        _ => "unknown",
      };
      debug!("Canon quality mode: {}", quality);
    }

    if let Some(entry) = self.cmt3.get_entry(Cr3MakernoteTag::LogInfo) {
      let clog = match entry.force_u32(11) {
        0 => "OFF",
        1 => "CLog1",
        2 => "CLog2",
        3 => "CLog3",
        _ => "unknown",
      };
      debug!("Canon CLog mode: {}", clog);
    }

    if let Some(xpacket_box) = self.bmff.filebox.cr3xpacket.as_ref() {
      let offset = xpacket_box.header.offset + xpacket_box.header.header_len;
      let size = xpacket_box.header.size - xpacket_box.header.header_len;
      let buf = rawfile
        .subview(offset, size)
        .map_err(|e| RawlerError::with_io_error("CR3: failed to read XPACKET", rawfile.path(), e))?;
      md.xpacket = Some(buf.to_vec());
    }

    if let Some(ctmd) = self.read_ctmd(rawfile, params.image_index)? {
      if let Some(rec5) = ctmd.exposure_info()? {
        debug!("CTMD Rec(5): {:?}", rec5);
        md.ctmd_exposure = Some(rec5);
      }
      md.ctmd_focallen = ctmd.focal_len()?;

      if let Some(rec7) = ctmd.get_as_tiff(7, CR3_CTMD_BLOCK_EXIFIFD)? {
        md.ctmd_rec7_exif = Some(rec7);
      }
      if let Some(rec7) = ctmd.get_as_tiff(7, CR3_CTMD_BLOCK_MAKERNOTES)? {
        md.ctmd_rec7_makernotes = Some(rec7);
      }
      if let Some(rec8) = ctmd.get_as_tiff(8, CR3_CTMD_BLOCK_MAKERNOTES)? {
        if let Some(colordata) = rec8.get_entry(Cr3MakernoteTag::ColorData) {
          let colordata = cr2::parse_colordata(colordata)?;
          //rec8.root_ifd().dump::<TiffCommonTag>(10).iter().for_each(|line| eprintln!("MKD: {}", line));
          md.wb = Some(normalize_wb(colordata.wb));
          md.blacklevels = colordata.blacklevel;
          md.whitelevel = colordata.specular_whitelevel;
          /*
          if let crate::formats::tiff::Value::Short(v) = &levels.value {
            if let Some(offset) = self.camera.param_usize("colordata_wbcoeffs") {
              let raw_wb = [v[offset] as f32, v[offset + 1] as f32, v[offset + 2] as f32, v[offset + 3] as f32];
              md.wb = Some(normalize_wb(raw_wb));
            }
            if let Some(offset) = self.camera.param_usize("colordata_blacklevel") {
              debug!("Blacklevel offset: {:x}", offset);
              md.blacklevels = Some([v[offset], v[offset + 1], v[offset + 2], v[offset + 3]]);
            }
            if let Some(offset) = self.camera.param_usize("colordata_whitelevel") {
              md.whitelevel = Some(v[offset]);
            }
          }
           */
        }
        md.ctmd_rec8 = Some(rec8);
      }
      if let Some(rec9) = ctmd.get_as_tiff(9, CR3_CTMD_BLOCK_MAKERNOTES)? {
        md.ctmd_rec9 = Some(rec9);
      }
    }

    let mut resolver = LensResolver::new()
      .with_lens_keyname(self.read_lens_name()?)
      .with_camera(self.camera.metadata()) // must follow with_lens_keyname() as it my override key
      .with_lens_id(self.read_lens_id()?)
      .with_aperture(md.ctmd_exposure.as_ref().map(|x| x.fnumber))
      .with_focal_len(md.ctmd_focallen)
      .with_mounts(&[CANON_CN_MOUNT.into(), CANON_EF_MOUNT.into(), CANON_RF_MOUNT.into()]);
    if let Some(spec) = self.read_lens_spec() {
      resolver = resolver.with_lens_info(spec);
    }
    md.lens_description = resolver.resolve();

    debug!("CR3 blacklevels: {:?}", md.blacklevels);
    debug!("CR3 whitelevel: {:?}", md.whitelevel);

    self.md_cache.set(params, md.clone());
    Ok(md)
  }

  fn get_trak_index(&self, image_type: Cr3ImageType) -> Option<usize> {
    if let Some(cr3desc) = &self.bmff.filebox.moov.cr3desc {
      // The trak index from the file starts with 1
      cr3desc
        .cctp
        .ccdts
        .iter()
        .find(|ccdt| ccdt.image_type == image_type as u64)
        .and_then(|rec| rec.trak_index.checked_sub(1))
        .map(|index| index as usize)
    } else {
      None
    }
  }
}

/// Decode an embedded JPEG, `None` if it is no JPEG, like the HEIF previews of HDR PQ files
fn load_embedded_jpeg(file: &RawSource, offset: u64, len: u64, what: &str) -> Result<Option<DynamicImage>> {
  let buf = file
    .subview(offset, len)
    .map_err(|e| RawlerError::with_io_error(format!("CR3: failed to read {}", what), file.path(), e))?;
  match image::load_from_memory_with_format(buf, image::ImageFormat::Jpeg) {
    Ok(img) => Ok(Some(img)),
    Err(e) => {
      warn!("CR3 {} contains no JPEG image, is it PQ/HEIF? Error: {}", what, e);
      Ok(None)
    }
  }
}

/// CTMD section with multiple records
#[derive(Clone, Debug)]
struct Ctmd {
  pub records: HashMap<u16, CtmdRecord>,
}

/// Record inside CTMD section
#[allow(dead_code)]
#[derive(Clone, Debug)]
struct CtmdRecord {
  pub rec_size: u32,
  pub rec_type: u16,
  pub reserved1: u8,
  pub reserved2: u8,
  pub reserved3: u8,
  pub reserved4: u8,
  pub reserved5: i8,
  pub reserved6: i8,
  pub payload: Vec<u8>,
  pub blocks: HashMap<u16, Vec<u8>>,
}

impl Ctmd {
  pub fn new(data: &mut ByteStream) -> Result<Self> {
    let mut records = HashMap::new();

    while data.remaining_bytes() >= 12 {
      let size = data.get_u32()?;
      // A record is at least its 12-byte header and fits in what is left.
      // A zeroed record (a file still being copied) or a truncated one ends the list.
      if (size as usize) < 12 || data.remaining_bytes() < size as usize - 4 {
        log::debug!("CTMD record: size {}, remaining: {} - is invalid, stop", size, data.remaining_bytes());
        break;
      }
      let mut rec = CtmdRecord {
        rec_size: size,
        rec_type: data.get_u16()?,
        reserved1: data.get_u8()?,
        reserved2: data.get_u8()?,
        reserved3: data.get_u8()?,
        reserved4: data.get_u8()?,
        reserved5: data.get_i8()?,
        reserved6: data.get_i8()?,
        payload: data.get_bytes(size as usize - 12)?,
        blocks: HashMap::new(),
      };
      debug!(
        "CTMD Rec {:02}:  {}, {}, {}, {}, {}, {}",
        rec.rec_type, rec.reserved1, rec.reserved2, rec.reserved3, rec.reserved4, rec.reserved5, rec.reserved6
      );
      //dump_buf(&format!("/tmp/ctmd_rec{}.bin", rec.rec_type), rec.payload.as_slice());
      if [7, 8, 9, 10, 11, 12].contains(&rec.rec_type) {
        let mut bs = ByteStream::new(rec.payload.as_slice(), Endian::Little);
        let mut _block_id = 0;
        while bs.remaining_bytes() >= (4 + 2 + 2) {
          let sz = bs.get_u32()? as usize;
          let tag = bs.get_u16()?;
          let _uk = bs.get_u16()?;
          if sz >= 8 && bs.remaining_bytes() >= (sz - 8) {
            log::debug!("CTMD BLOCK: size {}, tag {}, remaining: {}", sz, tag, bs.remaining_bytes());
            let data = bs.get_bytes(sz as usize - 8)?;
            //dump_buf(&format!("/tmp/ctmd_rec{}_block{}_tag0x{:X}_uk{:X}.bin", rec.rec_type, block_id, tag, uk), data.as_slice());
            if [CR3_CTMD_BLOCK_EXIFIFD, CR3_CTMD_BLOCK_MAKERNOTES].contains(&tag) {
              match rec.blocks.entry(tag) {
                std::collections::hash_map::Entry::Occupied(_) => {
                  warn!("CTMD record {} has a second block 0x{:X}, ignoring it", rec.rec_type, tag)
                }
                std::collections::hash_map::Entry::Vacant(block) => {
                  block.insert(data);
                }
              }
            }
            _block_id += 1;
          } else {
            log::debug!(
              "CTMD BLOCK: size {}, tag {}, remaining: {} - is invalid, maybe not a block",
              sz,
              tag,
              bs.remaining_bytes()
            );
            break;
          }
        }
      } else {
        log::debug!("CTMD record type {} unknown, ignoring.", rec.rec_type);
        //dump_buf(&format!("/tmp/ctmd_rec{}.bin", rec.rec_type), rec.payload.as_slice());
      }
      records.insert(rec.rec_type, rec);
    }
    Ok(Self { records })
  }

  pub fn get_as_tiff(&self, record: u16, tag: u16) -> Result<Option<GenericTiffReader>> {
    if let Some(block) = self.records.get(&record).and_then(|rec| rec.blocks.get(&tag)) {
      Ok(Some(GenericTiffReader::new_with_buffer(block, 0, 0, Some(0))?))
    } else {
      warn!("Unable to find CTMD record {}, tag 0x{:X}", record, tag);
      Ok(None)
    }
  }

  pub fn exposure_info(&self) -> Result<Option<CtmdExposureInfo>> {
    if let Some(rec) = self.records.get(&5) {
      let mut buf = ByteStream::new(rec.payload.as_slice(), Endian::Little);
      let fnumber = Rational::new(buf.get_u16()?.into(), buf.get_u16()?.into());
      let exposure = Rational::new(buf.get_u16()?.into(), buf.get_u16()?.into());
      let iso_speed = buf.get_u32()?;
      let unknown = buf.get_bytes(buf.remaining_bytes())?;
      Ok(Some(CtmdExposureInfo {
        fnumber,
        exposure,
        iso_speed,
        unknown,
      }))
    } else {
      Ok(None)
    }
  }

  pub fn focal_len(&self) -> Result<Option<Rational>> {
    if let Some(rec) = self.records.get(&4) {
      if rec.payload.len() < 4 {
        return Ok(None);
      }
      let mut buf = ByteStream::new(rec.payload.as_slice(), Endian::Little);
      let focal_len = Rational::new(buf.get_u16()?.into(), buf.get_u16()?.into());
      if focal_len.d.is_zero() {
        // Canon EOS R_RAW_ISO_100_nocrop_nodual.CR3 has an invalid Rational value
        return Ok(None);
      }
      Ok(Some(focal_len))
    } else {
      Ok(None)
    }
  }
}

/// Sample number of the sample index `sample_idx`, the numbers start with 1.
/// None if it exceeds the u32 of the sample tables.
fn sample_number(sample_idx: usize) -> Option<u32> {
  u32::try_from(sample_idx).ok()?.checked_add(1)
}

/// Rectangle of the IAD1 coordinates `left`, `top`, `right` and `bottom`,
/// limited to an image of `dim` pixels
///
/// The coordinates are inclusive: `right` and `bottom` are the last column and
/// row of the rectangle.
fn iad1_rect(left: u16, top: u16, right: u16, bottom: u16, dim: Dim2) -> Option<Rect> {
  let right = usize::min(dim.w, right as usize + 1);
  let bottom = usize::min(dim.h, bottom as usize + 1);
  // Empty or inverted after the limit to the image
  if left as usize >= right || top as usize >= bottom {
    return None;
  }
  Some(Rect::new_with_points(Point::new(left as usize, top as usize), Point::new(right, bottom)))
}

/// The `crop` is inside the `active` area
fn crop_in_active_area(crop: Rect, active: Rect) -> bool {
  crop.x() >= active.x()
    && crop.y() >= active.y()
    && crop.width() <= active.width()
    && crop.height() <= active.height()
    && (crop.x() - active.x()) + crop.width() <= active.width()
}

/// BaselineExposure for the HighlightTonePriority value at index 3 of the LightingOpt makernote
///
/// With D+ (1) and D+2 (2) the raw data is darker, while EXIF reports the same ISO.
/// Both are 1 EV darker than with the setting off, measured on an EOS R5 Mark II at ISO 800.
pub(crate) fn highlight_tone_priority_exposure(lighting_opt: &Value) -> Option<SRational> {
  match lighting_opt.get_u32(3) {
    Ok(Some(1 | 2)) => Some(SRational::new(1, 1)),
    _ => None,
  }
}

/// BaselineExposure for the Canon Log version at index 11 of the LogInfo makernote
///
/// With Canon Log the raw data is darker, while EXIF reports the same ISO. Canon Log is
/// 2 EV darker at ISO 400 and Canon Log 3 is 3 EV darker at ISO 800, measured on an EOS R5.
fn canon_log_exposure(log_info: &Value) -> Option<SRational> {
  match log_info.get_u32(11) {
    Ok(Some(1)) => Some(SRational::new(2, 1)),
    Ok(Some(3)) => Some(SRational::new(3, 1)),
    _ => None,
  }
}

fn normalize_wb(raw_wb: [f32; 4]) -> [f32; 4] {
  debug!("CR3 raw wb: {:?}", raw_wb);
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CtmdExposureInfo {
  pub fnumber: Rational,
  pub exposure: Rational,
  pub iso_speed: u32,
  pub unknown: Vec<u8>,
}

crate::tags::tiff_tag_enum!(Cr3MakernoteTag);

#[derive(Debug, Copy, Clone, PartialEq, enumn::N)]
#[repr(u16)]
pub enum Cr3MakernoteTag {
  CameraSettings = 0x0001,
  FocusInfo = 0x0002,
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
  LogInfo = 0x4026,
  AFConfig = 0x4028,
  RawBurstModeRoll = 0x403f,
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn ctmd_stops_at_a_zeroed_record() -> Result<()> {
    let zeros = [0u8; 64];
    let ctmd = Ctmd::new(&mut ByteStream::new(&zeros, Endian::Little))?;
    assert!(ctmd.records.is_empty());
    Ok(())
  }

  #[test]
  fn ctmd_stops_at_a_record_larger_than_the_data() -> Result<()> {
    let mut data = vec![0u8; 32];
    data[0..4].copy_from_slice(&1000u32.to_le_bytes());
    let ctmd = Ctmd::new(&mut ByteStream::new(&data, Endian::Little))?;
    assert!(ctmd.records.is_empty());
    Ok(())
  }

  #[test]
  fn ctmd_reads_a_record_that_fits() -> Result<()> {
    let mut data = vec![0u8; 20];
    data[0..4].copy_from_slice(&20u32.to_le_bytes());
    data[4..6].copy_from_slice(&1u16.to_le_bytes());
    let ctmd = Ctmd::new(&mut ByteStream::new(&data, Endian::Little))?;
    assert_eq!(ctmd.records[&1].payload.len(), 8);
    Ok(())
  }

  #[test]
  fn ctmd_keeps_the_first_of_two_blocks() -> Result<()> {
    // Record 7 with two makernote blocks of 1 byte
    let block = |byte: u8| [&9u32.to_le_bytes()[..], &CR3_CTMD_BLOCK_MAKERNOTES.to_le_bytes(), &[0, 0, byte]].concat();
    let payload = [block(1), block(2)].concat();
    let mut data = (12 + payload.len() as u32).to_le_bytes().to_vec();
    data.extend_from_slice(&7u16.to_le_bytes());
    data.extend_from_slice(&[0; 6]);
    data.extend_from_slice(&payload);
    let ctmd = Ctmd::new(&mut ByteStream::new(&data, Endian::Little))?;
    assert_eq!(ctmd.records[&7].blocks[&CR3_CTMD_BLOCK_MAKERNOTES], [1]);
    Ok(())
  }

  #[test]
  fn highlight_tone_priority_sets_exposure() {
    let lighting_opt = |priority| Value::Long(vec![64, 0, 3, priority]);
    assert_eq!(highlight_tone_priority_exposure(&lighting_opt(0)), None);
    assert_eq!(highlight_tone_priority_exposure(&lighting_opt(1)), Some(SRational::new(1, 1)));
    assert_eq!(highlight_tone_priority_exposure(&lighting_opt(2)), Some(SRational::new(1, 1)));
    assert_eq!(highlight_tone_priority_exposure(&lighting_opt(3)), None);
  }

  #[test]
  fn highlight_tone_priority_ignores_invalid_values() {
    assert_eq!(highlight_tone_priority_exposure(&Value::Long(vec![64, 0, 3])), None);
    assert_eq!(highlight_tone_priority_exposure(&Value::Undefined(vec![1; 16])), None);
  }

  #[test]
  fn iad1_rect_includes_the_last_column_and_row() {
    // Active area of the EOS 90D, it ends at the last column and row of the image
    let dim = Dim2::new(7128, 4732);
    assert_eq!(iad1_rect(144, 72, 7127, 4731, dim), Some(Rect::new(Point::new(144, 72), Dim2::new(6984, 4660))));
  }

  #[test]
  fn iad1_rect_is_limited_to_the_image() {
    // Active area of an EOS R5 1.6 crop file, it ends 4 rows below the image
    let dim = Dim2::new(5248, 3510);
    assert_eq!(iad1_rect(128, 96, 5247, 3513, dim), Some(Rect::new(Point::new(128, 96), Dim2::new(5120, 3414))));
  }

  #[test]
  fn sample_numbers() {
    assert_eq!(sample_number(0), Some(1));
    assert_eq!(sample_number(u32::MAX as usize - 1), Some(u32::MAX));
    assert_eq!(sample_number(u32::MAX as usize), None);
    assert_eq!(sample_number(usize::MAX), None);
  }

  #[test]
  fn iad1_rect_is_none_when_empty_or_inverted() {
    let dim = Dim2::new(5248, 3510);
    assert_eq!(iad1_rect(200, 96, 100, 3509, dim), None);
    assert_eq!(iad1_rect(128, 3600, 5247, 3700, dim), None);
    assert_eq!(iad1_rect(6000, 96, 6100, 3509, dim), None);
  }

  #[test]
  fn crop_must_be_inside_the_active_area() {
    let active = Rect::new(Point::new(128, 96), Dim2::new(5120, 3414));
    assert!(crop_in_active_area(Rect::new(Point::new(140, 100), Dim2::new(5000, 3400)), active));
    // Left of the active area, and beyond its right edge
    assert!(!crop_in_active_area(Rect::new(Point::new(100, 100), Dim2::new(5000, 3400)), active));
    assert!(!crop_in_active_area(Rect::new(Point::new(300, 100), Dim2::new(5000, 3400)), active));
  }
}
