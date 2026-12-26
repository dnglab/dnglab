use image::DynamicImage;

use crate::CFA;
use crate::RawImage;
use crate::RawLoader;
use crate::RawlerError;
use crate::Result;
use crate::analyze::FormatDump;
use crate::decompressors::packed::decompress_12le_unpacked_left_aligned;
use crate::decompressors::packed::decompress_12le_wcontrol;
use crate::exif::Exif;
use crate::formats::jfif::Jfif;
use crate::formats::tiff::Entry;
use crate::formats::tiff::GenericTiffReader;
use crate::formats::tiff::IFD;
use crate::formats::tiff::Rational;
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
use crate::tags::tiff_tag_enum;

use self::v4decompressor::decode_panasonic_v4;
use self::v5decompressor::decode_panasonic_v5;
use self::v6decompressor::decode_panasonic_v6;
use self::v7decompressor::decode_panasonic_v7;
use self::v8decompressor::decode_panasonic_v8;

use super::BlackLevel;
use super::Camera;
use super::CameraLookup;
use super::Decoder;
use super::FormatHint;
use super::Orientation;
use super::RawDecodeParams;
use super::RawMetadata;
use super::WellKnownIFD;
use super::image_bytes;
use super::makernotes::{MakernoteSection, VirtualMakernotes};
use super::tiff_ifd;
use std::io::Cursor;
use std::sync::Arc;

pub(crate) mod v4decompressor;
pub(crate) mod v5decompressor;
pub(crate) mod v6decompressor;
pub(crate) mod v7decompressor;
pub(crate) mod v8decompressor;

#[derive(Debug, Clone)]
pub struct Rw2Decoder<'a> {
  #[allow(unused)]
  rawloader: &'a RawLoader,
  tiff: GenericTiffReader,
  camera_ifd: Option<IFD>,
  camera: CameraLookup,
}

impl<'a> Rw2Decoder<'a> {
  pub fn new(_file: &RawSource, tiff: GenericTiffReader, rawloader: &'a RawLoader) -> Result<Rw2Decoder<'a>> {
    let raw = {
      let data = tiff.find_ifds_with_tag(TiffCommonTag::PanaOffsets);
      if !data.is_empty() {
        data[0]
      } else {
        tiff
          .find_first_ifd_with_tag(TiffCommonTag::StripOffsets)
          .ok_or_else(|| decoder_error!("Failed to find a IFD with StripOffsets tag"))?
      }
    };

    let width = fetch_tiff_tag!(raw, TiffCommonTag::PanaWidth).force_usize(0);
    let height = fetch_tiff_tag!(raw, TiffCommonTag::PanaLength).force_usize(0);

    let mode = {
      // A height of 0 has no ratio, the size check of raw_image() rejects it
      let ratio = width.saturating_mul(100).checked_div(height).unwrap_or(0);
      if ratio < 125 {
        "1:1"
      } else if ratio < 145 {
        "4:3"
      } else if ratio < 165 {
        "3:2"
      } else {
        "16:9"
      }
    };
    let camera = rawloader.lookup_camera_with_mode(tiff.root_ifd(), mode)?;

    let camera_ifd = if let Some(ifd) = tiff.get_entry(PanasonicTag::CameraIFD) {
      ifd.get_data().ok().and_then(|buf| IFD::new_root(&mut std::io::Cursor::new(buf), 0).ok())
    } else {
      None
    };

    Ok(Rw2Decoder {
      rawloader,
      tiff,
      camera_ifd,
      camera,
    })
  }
}

impl<'a> Decoder for Rw2Decoder<'a> {
  fn raw_image(&self, file: &RawSource, _params: &RawDecodeParams, dummy: bool) -> Result<RawImage> {
    let camera = self.camera.supported()?;
    let width;
    let height;

    let raw = self.get_raw_ifd()?;
    let split = raw.has_entry(TiffCommonTag::PanaOffsets);

    let compression = raw.get_entry(PanasonicTag::Compression).map(|entry| entry.force_u16(0)).unwrap_or_default(); // TODO BUG
    //let compression = fetch_tiff_tag!(raw, PanasonicTag::Compression).force_u16(0);

    let raw_format = raw.get_entry(PanasonicTag::RawFormat).map(|entry| entry.force_u16(0)).unwrap_or_default(); // TODO BUG

    let bps = fetch_tiff_tag!(raw, PanasonicTag::BitsPerSample).force_u32(0);
    let multishot = raw.get_entry(PanasonicTag::Multishot).map(|entry| entry.force_u32(0) == 65536).unwrap_or(false);

    let image = {
      if split {
        width = fetch_tiff_tag!(raw, TiffCommonTag::PanaWidth).force_usize(0);
        height = fetch_tiff_tag!(raw, TiffCommonTag::PanaLength).force_usize(0);
        image_bytes("RW2", width, height, 16)?;
        let offset = fetch_tiff_tag!(raw, TiffCommonTag::PanaOffsets).force_usize(0);
        //let size = fetch_tiff_tag!(raw, TiffCommonTag::StripByteCounts).force_usize(0);
        log::debug!("PanaOffset: {}", offset);
        if raw_format == 8 {
          // V8 reads its strips from the file by itself, so skip the copy of src
          decode_panasonic_v8(file, width, height, bps, self.tiff.root_ifd(), dummy)?
        } else {
          let src = file.subview_until_eof_padded(offset as u64)?; // TODO add size and check all samples
          Rw2Decoder::decode_panasonic(file, &src, width, height, split, raw_format, bps, self.tiff.root_ifd(), dummy)?
        }
      } else {
        width = fetch_tiff_tag!(raw, TiffCommonTag::PanaWidth).force_usize(0);
        height = fetch_tiff_tag!(raw, TiffCommonTag::PanaLength).force_usize(0);
        image_bytes("RW2", width, height, 16)?;
        let offset = fetch_tiff_tag!(raw, TiffCommonTag::StripOffsets).force_usize(0);
        //let size = fetch_tiff_tag!(raw, TiffCommonTag::StripByteCounts).force_usize(0);
        log::debug!("StripOffset: {}", offset);
        let src = file.subview_until_eof_padded(offset as u64)?; // TODO add size and check all samples

        if src.len() >= width * height * 2 {
          decompress_12le_unpacked_left_aligned(&src, width, height, dummy).map_err(RawlerError::decoder_failed)?
        } else if src.len() >= width * height * 3 / 2 {
          decompress_12le_wcontrol(&src, width, height, dummy).map_err(RawlerError::decoder_failed)?
        } else {
          Rw2Decoder::decode_panasonic(file, &src, width, height, split, raw_format, bps, self.tiff.root_ifd(), dummy)?
        }
      }
    };

    log::debug!(
      "RW2 raw: {}, compression: {}, bps: {}, width: {}, height: {}, multishot: {}",
      raw_format,
      compression,
      bps,
      width,
      height,
      multishot
    );

    let cpp = 1;
    let blacklevel = self.get_blacklevel(camera)?;
    let mut camera = camera.clone();
    if let Some(cfa) = self.get_cfa()? {
      camera.cfa = cfa;
    }
    let photometric = RawPhotometricInterpretation::Cfa(CFAConfig::new_from_camera(&camera));
    let mut img = RawImage::new(camera, image, cpp, normalize_wb(self.get_wb()?), photometric, blacklevel, None, dummy);
    img.orientation = Orientation::from_tiff(self.tiff.root_ifd());

    // The white level of a camera belongs to its highest bit depth, it can't be
    // above the range of the bit depth of this file
    if let Some(max_value) = 1_u32.checked_shl(bps).map(|range| range - 1).filter(|max_value| *max_value > 0) {
      img.whitelevel.0.iter_mut().for_each(|white| *white = (*white).min(max_value));
    }

    if let Some(area) = self.get_active_area()? {
      img.active_area = Some(area);
      img.crop_area = Some(area);
    } else if let Some(area) = self.get_crop()? {
      img.crop_area = Some(area);
    }

    Ok(img)
  }

  fn check_supported(&self) -> Result<()> {
    self.camera.supported().map(|_| ())
  }

  fn preview_image(&self, _file: &RawSource, params: &RawDecodeParams) -> Result<Option<DynamicImage>> {
    if params.image_index != 0 {
      return Ok(None);
    }
    if let Some(data) = self.tiff.get_entry(PanasonicTag::JpegData) {
      let buf = data.get_data()?;
      let img = image::load_from_memory_with_format(buf, image::ImageFormat::Jpeg).map_err(|e| decoder_error!("Unable to load jpeg preview: {:?}", e))?;
      return Ok(Some(img));
    }
    Ok(None)
  }

  fn format_dump(&self) -> FormatDump {
    todo!()
  }

  fn raw_metadata(&self, _file: &RawSource, _params: &RawDecodeParams) -> Result<RawMetadata> {
    let jpeg = self.tiff.get_entry(PanasonicTag::JpegData).and_then(|entry| entry.get_data().ok());
    let mut exif = exif_with_embedded_jpeg(self.tiff.root_ifd(), jpeg)?;
    if exif.iso_speed.unwrap_or(0) == 0 && exif.iso_speed_ratings.unwrap_or(0) == 0 && exif.recommended_exposure_index.unwrap_or(0) == 0 {
      // Use ISO from PanasonicRaw IFD
      if let Some(iso) = self.tiff.get_entry(PanasonicTag::ISO) {
        exif.iso_speed_ratings = Some(iso.force_u16(0));
      }
    }
    let mdata = RawMetadata::new_with_lens(self.camera.metadata(), exif, self.get_lens_description()?.cloned());
    Ok(mdata)
  }

  fn ifd(&self, _file: &RawSource, _params: &RawDecodeParams, wk_ifd: WellKnownIFD) -> Result<Option<Arc<IFD>>> {
    Ok(match wk_ifd {
      WellKnownIFD::Root | WellKnownIFD::Exif | WellKnownIFD::ExifGps => tiff_ifd(self.tiff.root_ifd(), wk_ifd),
      WellKnownIFD::Raw => Some(Arc::new(self.get_raw_ifd()?.clone())),
      WellKnownIFD::VirtualMakernotes => {
        let mut container = VirtualMakernotes::new(self.format_hint());
        container.add_exif_makernote(self.tiff.find_first_ifd_with_tag(ExifTag::MakerNotes), None);
        if let Some(data) = self.tiff.get_entry(PanasonicTag::CameraIFD).and_then(|entry| entry.value.get_data().ok()) {
          container.add_blob(MakernoteSection::PanasonicCameraIFD, data.to_vec(), self.camera_ifd.clone());
        }
        container.build().map(Arc::new)
      }
      _ => None,
    })
  }

  fn format_hint(&self) -> FormatHint {
    FormatHint::RW2
  }
}

impl<'a> Rw2Decoder<'a> {
  /// The IFD with the raw image data, the one with PanaOffsets or else the one with StripOffsets
  fn get_raw_ifd(&self) -> Result<&IFD> {
    self
      .tiff
      .find_first_ifd_with_tag(TiffCommonTag::PanaOffsets)
      .or_else(|| self.tiff.find_first_ifd_with_tag(TiffCommonTag::StripOffsets))
      .ok_or_else(|| decoder_error!("Failed to find a IFD with StripOffsets tag"))
  }

  fn get_wb(&self) -> Result<[f32; 4]> {
    if self.tiff.has_entry(PanasonicTag::PanaWBsR) && self.tiff.has_entry(PanasonicTag::PanaWBsB) {
      let r = fetch_tiff_tag!(self.tiff, PanasonicTag::PanaWBsR).force_u32(0) as f32;
      let b = fetch_tiff_tag!(self.tiff, PanasonicTag::PanaWBsB).force_u32(0) as f32;
      Ok([r, 256.0, 256.0, b])
    } else if self.tiff.has_entry(PanasonicTag::PanaWBs2R) && self.tiff.has_entry(PanasonicTag::PanaWBs2G) && self.tiff.has_entry(PanasonicTag::PanaWBs2B) {
      let r = fetch_tiff_tag!(self.tiff, PanasonicTag::PanaWBs2R).force_u32(0) as f32;
      let g = fetch_tiff_tag!(self.tiff, PanasonicTag::PanaWBs2G).force_u32(0) as f32;
      let b = fetch_tiff_tag!(self.tiff, PanasonicTag::PanaWBs2B).force_u32(0) as f32;
      Ok([r, g, g, b])
    } else {
      Err(RawlerError::decoder_failed("RW2: Couldn't find WB".to_string()))
    }
  }

  fn get_cfa(&self) -> Result<Option<CFA>> {
    if self.tiff.has_entry(PanasonicTag::CFAPattern) {
      let pattern = fetch_tiff_tag!(self.tiff, PanasonicTag::CFAPattern).force_u16(0);
      Ok(Some(match pattern {
        1 => CFA::new("RGGB"),
        2 => CFA::new("GRBG"),
        3 => CFA::new("GBRG"),
        4 => CFA::new("BGGR"),
        _ => return Err(decoder_error!("RW2: Unknown CFA pattern: {}", pattern)),
      }))
    } else {
      Ok(None)
    }
  }

  fn get_blacklevel(&self, camera: &Camera) -> Result<Option<BlackLevel>> {
    // A +15 offset is required if the PanasonicTag::RawDataOffset tag is not present, or if the version is <=4.
    let raw_format = self.tiff.get_entry(PanasonicTag::RawFormat).map(|e| e.force_u16(0)).unwrap_or(0);
    let offset = if !self.tiff.has_entry(PanasonicTag::RawDataOffset) || raw_format <= 4 {
      15
    } else {
      0
    };

    if self.tiff.has_entry(PanasonicTag::BlackLevelRed) {
      let r = fetch_tiff_tag!(self.tiff, PanasonicTag::BlackLevelRed).force_u16(0);
      let g = fetch_tiff_tag!(self.tiff, PanasonicTag::BlackLevelGreen).force_u16(0);
      let b = fetch_tiff_tag!(self.tiff, PanasonicTag::BlackLevelBlue).force_u16(0);
      let [r, g, b] = [r, g, b].map(|level| level.saturating_add(offset));
      Ok(Some(BlackLevel::new(&[r, g, g, b], camera.cfa.width, camera.cfa.height, 1)))
    } else {
      Ok(None)
    }
  }

  /// Get lens description by analyzing TIFF tags and makernotes
  fn get_lens_description(&self) -> Result<Option<&'static LensDescription>> {
    const MFT_MOUNT: &str = "MFT-mount";
    if let Some(ifd) = &self.camera_ifd {
      if ifd.has_entry(CameraIfdTag::LensTypeMake) && ifd.has_entry(CameraIfdTag::LensTypeModel) {
        let make_id = fetch_tiff_tag!(ifd, CameraIfdTag::LensTypeMake);
        let model_id = fetch_tiff_tag!(ifd, CameraIfdTag::LensTypeModel);

        if make_id.value_type() == 3 && model_id.value_type() == 3 {
          let composite_id = format!(
            "{:02X} {:02X} {:02X}",
            make_id.force_u16(0) & 0xFF,
            model_id.force_u16(0) & 0xFF,
            model_id.force_u16(0) >> 8
          );
          log::debug!("RW2 lens composite ID: {}", composite_id);
          let resolver = LensResolver::new()
            .with_camera(self.camera.metadata())
            .with_olympus_id(Some(composite_id))
            .with_focal_len(self.get_focal_len()?)
            .with_mounts(&[MFT_MOUNT.into()]);
          return Ok(resolver.resolve());
        } else {
          log::info!("Unknown value types for lens tags: {}, {}", make_id.value_type(), model_id.value_type());
        }
      }
    }
    log::warn!("No lens data available");
    Ok(None)
  }

  fn get_focal_len(&self) -> Result<Option<Rational>> {
    if let Some(exif) = self.tiff.find_first_ifd_with_tag(ExifTag::MakerNotes) {
      if let Some(Entry {
        value: Value::Short(focal), ..
      }) = exif.get_entry(ExifTag::FocalLength)
      {
        return Ok(focal.get(1).map(|v| Rational::new(*v as u32, 1)));
      }
    }
    Ok(None)
  }

  fn get_crop(&self) -> Result<Option<Rect>> {
    if self.tiff.has_entry(PanasonicTag::CropLeft) {
      let crop_left = fetch_tiff_tag!(self.tiff, PanasonicTag::CropLeft).force_usize(0);
      let crop_top = fetch_tiff_tag!(self.tiff, PanasonicTag::CropTop).force_usize(0);
      let crop_right = fetch_tiff_tag!(self.tiff, PanasonicTag::CropRight).force_usize(0);
      let crop_bottom = fetch_tiff_tag!(self.tiff, PanasonicTag::CropBottom).force_usize(0);
      Ok(area_between("crop", crop_left, crop_top, crop_right, crop_bottom))
    } else {
      Ok(None)
    }
  }

  fn get_active_area(&self) -> Result<Option<Rect>> {
    if self.tiff.has_entry(PanasonicTag::SensorLeftBorder) {
      let sensor_left = fetch_tiff_tag!(self.tiff, PanasonicTag::SensorLeftBorder).force_usize(0);
      let sensor_top = fetch_tiff_tag!(self.tiff, PanasonicTag::SensorTopBorder).force_usize(0);
      let sensor_right = fetch_tiff_tag!(self.tiff, PanasonicTag::SensorRightBorder).force_usize(0);
      let sensor_bottom = fetch_tiff_tag!(self.tiff, PanasonicTag::SensorBottomBorder).force_usize(0);
      Ok(area_between("sensor area", sensor_left, sensor_top, sensor_right, sensor_bottom))
    } else {
      Ok(None)
    }
  }

  pub(crate) fn decode_panasonic(
    file: &RawSource,
    buf: &[u8],
    width: usize,
    height: usize,
    split: bool,
    raw_format: u16,
    bps: u32,
    ifd: &IFD,
    dummy: bool,
  ) -> Result<PixU16> {
    log::debug!("width: {}, height: {}, bps: {}", width, height, bps);
    Ok(match raw_format {
      3 => decode_panasonic_v4(buf, width, height, split, dummy).map_err(RawlerError::decoder_failed)?,
      4 => decode_panasonic_v4(buf, width, height, split, dummy).map_err(RawlerError::decoder_failed)?,
      5 => decode_panasonic_v5(buf, width, height, bps, dummy).map_err(RawlerError::decoder_failed)?,
      6 => decode_panasonic_v6(buf, width, height, bps, dummy).map_err(RawlerError::decoder_failed)?,
      7 => decode_panasonic_v7(buf, width, height, bps, dummy).map_err(RawlerError::decoder_failed)?,
      8 => decode_panasonic_v8(file, width, height, bps, ifd, dummy)?,
      _ => return Err(decoder_error!("RW2: raw format {} is not supported", raw_format)),
    })
  }
}

/// Area between the borders `left`, `top`, `right` and `bottom`, `None` with
/// a warning if they are in the wrong order
fn area_between(name: &str, left: usize, top: usize, right: usize, bottom: usize) -> Option<Rect> {
  match (right.checked_sub(left), bottom.checked_sub(top)) {
    (Some(width), Some(height)) => Some(Rect::new(Point::new(left, top), Dim2::new(width, height))),
    _ => {
      log::warn!(
        "RW2: {} with left {}, top {}, right {} and bottom {} is invalid, ignoring it",
        name,
        left,
        top,
        right,
        bottom
      );
      None
    }
  }
}

/// EXIF of the raw's own IFDs, with what they lack taken from the EXIF of the
/// embedded JPEG. Some bodies, like the DC-S1RM2, write the GPS IFD and part
/// of the EXIF tags only into the JPEG.
fn exif_with_embedded_jpeg(root: &IFD, jpeg: Option<&[u8]>) -> Result<Exif> {
  let mut exif = jpeg.and_then(embedded_jpeg_exif).unwrap_or_default();
  // A GPS IFD of the raw replaces the JPEG's whole, two fixes are not mixed
  if root.get_sub_ifd(ExifTag::GPSInfo).is_some() {
    exif.gps = None;
  }
  exif.extend_from_root(root)?;
  Ok(exif)
}

/// EXIF of the APP1 segment of a JPEG, `None` if it has none or is broken
fn embedded_jpeg_exif(jpeg: &[u8]) -> Option<Exif> {
  match Jfif::parse(Cursor::new(jpeg)) {
    Ok(jfif) => jfif.exif_ifd().and_then(|ifd| Exif::new(ifd).ok()),
    Err(err) => {
      log::warn!("RW2: failed to read the embedded JPEG, ignoring its EXIF: {}", err);
      None
    }
  }
}

fn normalize_wb(raw_wb: [f32; 4]) -> [f32; 4] {
  log::debug!("RW2 raw wb: {:?}", raw_wb);
  let div = raw_wb[1];
  if !div.is_normal() {
    return [f32::NAN; 4];
  }
  let mut norm = raw_wb;
  norm.iter_mut().for_each(|v| {
    if v.is_normal() {
      *v /= div
    }
  });
  [norm[0], (norm[1] + norm[2]) / 2.0, norm[3], f32::NAN]
}

tiff_tag_enum!(PanasonicTag);
tiff_tag_enum!(CameraIfdTag);

/// Common tags, generally used in root IFD or SubIFDs
#[derive(Debug, Copy, Clone, PartialEq, enumn::N)]
#[repr(u16)]
pub enum PanasonicTag {
  PanaWidth = 0x0002,
  PanaLength = 0x0003,
  SensorTopBorder = 0x0004,
  SensorLeftBorder = 0x0005,
  SensorBottomBorder = 0x0006,
  SensorRightBorder = 0x0007,
  SamplesPerPixel = 0x0008,
  CFAPattern = 0x0009,
  BitsPerSample = 0x000a,
  Compression = 0x000b,
  PanaWBsR = 0x0011,
  PanaWBsB = 0x0012,
  ISO = 0x0017,

  BlackLevelRed = 0x001c,
  BlackLevelGreen = 0x001d,
  BlackLevelBlue = 0x001e,

  PanaWBs2R = 0x0024,
  PanaWBs2G = 0x0025,
  PanaWBs2B = 0x0026,
  RawFormat = 0x002d,
  JpegData = 0x002e,
  CropTop = 0x002f,
  CropLeft = 0x0030,
  CropBottom = 0x0031,
  CropRight = 0x0032,

  CF2StripHeight = 0x0037,
  CF2Unknown1 = 0x0039, // Gamma table CF2_GammaSlope?
  CF2Unknown2 = 0x003a, // Gamma table CF2_GammaPoint?
  CF2ClipVal = 0x003b,  // CF2_GammaClipVal
  CF2HufInitVal0 = 0x003c,
  CF2HufInitVal1 = 0x003d,
  CF2HufInitVal2 = 0x003e,
  CF2HufInitVal3 = 0x003f,
  CF2HufTable = 0x0040,
  CF2HufShiftDown = 0x0041,
  CF2NumberOfStripsH = 0x0042,
  CF2NumberOfStripsV = 0x0043,
  CF2StripByteOffsets = 0x0044,
  CF2StripLineOffsets = 0x0045,
  CF2StripDataSize = 0x0046,
  CF2StripWidths = 0x0047,
  CF2StripHeights = 0x0048,
  CF2StripWidth = 0x0064,

  RawDataOffset = 0x0118,

  CameraIFD = 0x0120,
  Multishot = 0x0121,
}

/// Common tags, generally used in root IFD or SubIFDs
#[derive(Debug, Copy, Clone, PartialEq, enumn::N)]
#[repr(u16)]
pub enum CameraIfdTag {
  LensTypeMake = 0x1201,
  LensTypeModel = 0x1202,
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn areas_between_borders() {
    assert_eq!(area_between("crop", 2, 4, 10, 8), Some(Rect::new(Point::new(2, 4), Dim2::new(8, 4))));
    assert_eq!(area_between("crop", 10, 4, 2, 8), None);
    assert_eq!(area_between("crop", 2, 8, 10, 4), None);
  }

  /// A TIFF with an EXIF IFD of `exposure` and white balance `wb`, and a GPS
  /// IFD of `latitude` if given
  fn tiff_with_exif(exposure: Rational, wb: Option<u16>, latitude: Option<u32>) -> Vec<u8> {
    use crate::formats::tiff::writer::TiffWriter;
    use crate::tags::ExifGpsTag;
    let mut buf = std::io::Cursor::new(Vec::new());
    let mut tiff = TiffWriter::new(&mut buf).unwrap();
    let mut root = tiff.new_directory();
    let mut exif = tiff.new_directory();
    exif.add_tag(ExifTag::ExposureTime, exposure);
    if let Some(wb) = wb {
      exif.add_tag(ExifTag::WhiteBalance, wb);
    }
    root.add_tag(ExifTag::ExifOffset, exif.build(&mut tiff).unwrap());
    if let Some(latitude) = latitude {
      let mut gps = tiff.new_directory();
      gps.add_tag(ExifGpsTag::GPSLatitudeRef, "N");
      gps.add_tag(ExifGpsTag::GPSLatitude, [Rational::new(latitude, 1), Rational::new(0, 1), Rational::new(0, 1)]);
      root.add_tag(ExifTag::GPSInfo, gps.build(&mut tiff).unwrap());
    }
    root.add_tag(TiffCommonTag::Make, "Panasonic");
    tiff.build(root).unwrap();
    buf.into_inner()
  }

  /// A JPEG of SOI, an APP1 segment with `tiff` as its EXIF, and EOI
  fn jpeg_with_exif(tiff: &[u8]) -> Vec<u8> {
    let mut data = vec![0xFF, 0xD8, 0xFF, 0xE1];
    data.extend_from_slice(&u16::try_from(2 + 6 + tiff.len()).unwrap().to_be_bytes());
    data.extend_from_slice(b"Exif\0\0");
    data.extend_from_slice(tiff);
    data.extend_from_slice(&[0xFF, 0xD9]);
    data
  }

  fn root_of(tiff: &[u8]) -> IFD {
    GenericTiffReader::new_with_buffer(tiff, 0, 0, None).unwrap().root_ifd().clone()
  }

  #[test]
  fn exif_gaps_are_filled_from_the_embedded_jpeg() {
    let raw = root_of(&tiff_with_exif(Rational::new(1, 100), None, None));
    let jpeg = jpeg_with_exif(&tiff_with_exif(Rational::new(1, 50), Some(1), Some(12)));
    let exif = exif_with_embedded_jpeg(&raw, Some(&jpeg)).unwrap();
    // The raw's own tags win, the JPEG fills the rest
    assert_eq!(exif.exposure_time, Some(Rational::new(1, 100)));
    assert_eq!(exif.white_balance, Some(1));
    let gps = exif.gps.expect("GPS of the embedded JPEG");
    assert_eq!(gps.gps_latitude_ref.as_deref(), Some("N"));
    assert_eq!(gps.gps_latitude, Some([Rational::new(12, 1), Rational::new(0, 1), Rational::new(0, 1)]));
  }

  #[test]
  fn gps_of_the_raw_replaces_the_embedded_jpeg_one() {
    let raw = root_of(&tiff_with_exif(Rational::new(1, 100), None, Some(34)));
    let mut jpeg_tiff = tiff_with_exif(Rational::new(1, 50), None, Some(12));
    let jpeg = jpeg_with_exif(&jpeg_tiff);
    let gps = exif_with_embedded_jpeg(&raw, Some(&jpeg)).unwrap().gps.unwrap();
    assert_eq!(gps.gps_latitude.map(|l| l[0]), Some(Rational::new(34, 1)));
    // Without an embedded JPEG, or with a broken one, the raw's own EXIF stays
    assert_eq!(exif_with_embedded_jpeg(&raw, None).unwrap(), Exif::new(&raw).unwrap());
    jpeg_tiff.truncate(4);
    let broken = jpeg_with_exif(&jpeg_tiff);
    assert_eq!(exif_with_embedded_jpeg(&raw, Some(&broken)).unwrap(), Exif::new(&raw).unwrap());
    assert_eq!(exif_with_embedded_jpeg(&raw, Some(&[0xFF, 0xD8, 0xFF])).unwrap(), Exif::new(&raw).unwrap());
  }

  #[test]
  fn wb_without_green_is_unknown() {
    assert!(normalize_wb([1.0, 0.0, 0.0, 1.0]).iter().all(|v| v.is_nan()));
    assert_eq!(normalize_wb([512.0, 256.0, 256.0, 384.0])[..3], [2.0, 1.0, 1.5]);
  }
}
