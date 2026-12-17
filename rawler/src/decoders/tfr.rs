use image::{DynamicImage, ImageBuffer, Rgb};
use log::debug;
use serde::{Deserialize, Serialize};

use crate::analyze::FormatDump;
use crate::decompressors::ljpeg::*;
use crate::decompressors::packed::decompress_16le;
use crate::exif::Exif;
use crate::formats::tiff::reader::TiffReader;
use crate::formats::tiff::{Entry, GenericTiffReader, Rational, Value};
use crate::imgop::{Dim2, Rect};
use crate::lens::{LensDescription, LensResolver};
use crate::pixarray::PixU16;
use crate::rawsource::RawSource;
use crate::tags::{DngTag, ExifTag, TiffCommonTag};
use crate::{RawImage, RawLoader};
use crate::{RawlerError, Result};

use super::Camera;
use super::WellKnownIFD;
use super::image_bytes;
use super::makernotes;
use super::tiff_ifd;
use super::{BlackLevel, CFAConfig, CameraLookup, Decoder, FormatHint, Orientation, RawDecodeParams, RawMetadata, RawPhotometricInterpretation, WhiteLevel};
use crate::formats::tiff::IFD;
use std::sync::Arc;

/// 3FR format encapsulation for analyzer
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TfrFormat {
  tiff: GenericTiffReader,
}

#[derive(Debug, Clone)]
pub struct TfrDecoder<'a> {
  camera: CameraLookup,
  #[allow(unused)]
  rawloader: &'a RawLoader,
  tiff: GenericTiffReader,
}

impl<'a> TfrDecoder<'a> {
  pub fn new(_file: &RawSource, tiff: GenericTiffReader, rawloader: &'a RawLoader) -> Result<TfrDecoder<'a>> {
    debug!("3FR decoder choosen");
    let camera = rawloader.lookup_camera(tiff.root_ifd())?;
    //let makernotes = new_makernote(file, 8).map_err(|ioerr| RawlerError::with_io_error("load 3FR makernotes", file.path(), ioerr))?;
    Ok(TfrDecoder {
      camera,
      tiff,
      rawloader,
      // makernotes,
    })
  }
}

impl<'a> Decoder for TfrDecoder<'a> {
  fn raw_image(&self, file: &RawSource, _params: &RawDecodeParams, dummy: bool) -> Result<RawImage> {
    let camera = self.camera.supported()?;
    let raw = self.get_raw_ifd()?;

    let whitelevel = raw
      .get_entry(TiffCommonTag::WhiteLevel)
      .map(|tag| WhiteLevel::new(vec![tag.force_u16(0) as u32]));

    let blacklevel = raw
      .get_entry(TiffCommonTag::BlackLevels)
      .map(|tag| BlackLevel::new(&[tag.force_u16(0)], 1, 1, 1));

    let width = fetch_tiff_tag!(raw, TiffCommonTag::ImageWidth).force_usize(0);
    let height = fetch_tiff_tag!(raw, TiffCommonTag::ImageLength).force_usize(0);
    let offset = fetch_tiff_tag!(raw, TiffCommonTag::StripOffsets).force_usize(0);
    // The decoders below store 16 bits per pixel
    image_bytes("3FR", width, height, 16)?;

    let src = file.subview_until_eof(offset as u64)?;

    let image = if is_uncompressed(raw, camera)? {
      decompress_16le(src, width, height, dummy).map_err(RawlerError::decoder_failed)?
    } else {
      self.decode_compressed(src, width, height, dummy)?
    };

    let crop = Rect::from_tiff(raw).or_else(|| camera.crop_area.and_then(|area| Rect::new_with_borders(Dim2::new(width, height), &area)));

    //crate::devtools::dump_image_u16(&image.data, width, height, "/tmp/tfrdump.pnm");

    let cpp = 1;
    let photometric = RawPhotometricInterpretation::Cfa(CFAConfig::new_from_camera(camera));
    let mut img = RawImage::new(camera.clone(), image, cpp, self.get_wb()?, photometric, blacklevel, whitelevel, dummy);
    img.orientation = Orientation::from_tiff(self.tiff.root_ifd());

    img.crop_area = crop;

    Ok(img)
  }

  fn check_supported(&self) -> Result<()> {
    self.camera.supported().map(|_| ())
  }

  fn preview_image(&self, file: &RawSource, params: &RawDecodeParams) -> Result<Option<DynamicImage>> {
    if params.image_index != 0 {
      return Ok(None);
    }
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
          .ok_or_else(|| RawlerError::decoder_failed("TFR: failed to create ImageBuffer from raw data"))?,
      )))
    } else {
      let img = image::load_from_memory_with_format(buf, image::ImageFormat::Jpeg).map_err(|err| decoder_error!("Failed to read JPEG: {:?}", err))?;
      Ok(Some(img))
    }
  }

  fn format_dump(&self) -> FormatDump {
    FormatDump::Tfr(TfrFormat { tiff: self.tiff.clone() })
  }

  fn ifd(&self, _file: &RawSource, _params: &RawDecodeParams, wk_ifd: WellKnownIFD) -> Result<Option<Arc<IFD>>> {
    Ok(match wk_ifd {
      WellKnownIFD::Root | WellKnownIFD::Exif | WellKnownIFD::ExifGps => tiff_ifd(self.tiff.root_ifd(), wk_ifd),
      WellKnownIFD::Raw => Some(Arc::new(self.get_raw_ifd()?.clone())),
      // The preview image is in IFD0
      WellKnownIFD::Preview => Some(Arc::new(self.tiff.root_ifd().clone())),
      WellKnownIFD::VirtualMakernotes => makernotes::from_exif(self.format_hint(), self.tiff.find_first_ifd_with_tag(ExifTag::MakerNotes), None).map(Arc::new),
      _ => None,
    })
  }

  fn format_hint(&self) -> FormatHint {
    FormatHint::TFR
  }

  fn raw_metadata(&self, _file: &RawSource, _params: &RawDecodeParams) -> Result<RawMetadata> {
    let exif = Exif::new(self.tiff.root_ifd())?;
    let mut mdata = RawMetadata::new_with_lens(self.camera.metadata(), exif, self.get_lens_description()?.cloned());
    // Read Unique ID
    if let Some(Entry {
      value: Value::Byte(unique_id), ..
    }) = self.tiff.root_ifd().get_entry(DngTag::RawDataUniqueID)
    {
      if let Ok(id) = unique_id.as_slice().try_into() {
        mdata.unique_image_id = Some(u128::from_le_bytes(id));
      }
    }
    Ok(mdata)
  }

  fn xpacket(&self, _file: &RawSource, _params: &RawDecodeParams) -> Result<Option<Vec<u8>>> {
    match self.tiff.root_ifd().get_entry(TiffCommonTag::Xmp) {
      Some(Entry { value: Value::Byte(buf), .. }) => Ok(Some(buf.clone())),
      _ => Ok(None),
    }
  }
}

impl<'a> TfrDecoder<'a> {
  /// The IFD with the raw image data
  fn get_raw_ifd(&self) -> Result<&IFD> {
    self
      .tiff
      .find_first_ifd_with_tag(TiffCommonTag::WhiteLevel)
      .ok_or_else(|| decoder_error!("Failed to find a IFD with WhiteLevel tag"))
  }

  /// Get lens description by analyzing TIFF tags and makernotes
  fn get_lens_description(&self) -> Result<Option<&'static LensDescription>> {
    if let Some(exif) = self.tiff.root_ifd().get_sub_ifd(TiffCommonTag::ExifIFDPointer) {
      let lens_make = exif.get_entry(ExifTag::LensMake).and_then(|entry| entry.as_string());
      let lens_model = exif.get_entry(ExifTag::LensModel).and_then(|entry| entry.as_string());
      let focal_len = match exif.get_entry(ExifTag::FocalLength) {
        Some(Entry { value: Value::Rational(x), .. }) => x.get(0).cloned(),
        Some(Entry { value: Value::Short(x), .. }) => x.get(0).copied().map(Rational::from),
        _ => None,
      };
      let resolver = LensResolver::new()
        .with_camera(self.camera.metadata())
        .with_lens_make(lens_make)
        .with_lens_model(lens_model)
        .with_focal_len(focal_len)
        .with_mounts(&["x-mount".into()]);
      return Ok(resolver.resolve());
    }
    Ok(None)
  }

  fn get_wb(&self) -> Result<[f32; 4]> {
    as_shot_wb(fetch_tiff_tag!(self.tiff, TiffCommonTag::AsShotNeutral))
  }

  fn decode_compressed(&self, src: &[u8], width: usize, height: usize, dummy: bool) -> Result<PixU16> {
    if dummy {
      return Ok(PixU16::new_uninit(width, height));
    }
    let decompressor = LjpegDecompressor::new_full(src, true, false).map_err(RawlerError::decoder_failed)?;
    decompressor.check_data_holds(width, height).map_err(RawlerError::decoder_failed)?;
    let mut out = PixU16::try_new(width, height)?;
    decompressor
      .decode(out.pixels_mut(), 0, width, width, height, dummy)
      .map_err(RawlerError::decoder_failed)?;
    Ok(out)
  }
}

/// Whether the raw data is uncompressed 16-bit little-endian rather than
/// lossless JPEG, by the Compression tag of the raw IFD: Phocus stores
/// imported files (FFF) compressed, whatever the camera wrote. Files without
/// the tag go by the camera's `uncompressed` hint.
fn is_uncompressed(raw: &IFD, camera: &Camera) -> Result<bool> {
  match raw.get_entry(TiffCommonTag::Compression).map(|tag| tag.force_usize(0)) {
    Some(1) => Ok(true),
    Some(7) => Ok(false),
    Some(compression) => Err(decoder_error!("3FR: unsupported compression {}", compression)),
    None => Ok(camera.find_hint("uncompressed")),
  }
}

/// White balance from the AsShotNeutral `levels`, unknown for levels that
/// are not positive
fn as_shot_wb(levels: &Value) -> Result<[f32; 4]> {
  if levels.count() != 3 {
    return Err(decoder_error!("3FR: AsShotNeutral has {} values, 3 are needed", levels.count()));
  }
  let neutral = [0, 1, 2].map(|i| levels.force_f32(i));
  if !neutral.iter().all(|level| level.is_finite() && *level > 0.0) {
    log::warn!("3FR: invalid AsShotNeutral {:?}, the white balance is unknown", neutral);
    return Ok([f32::NAN; 4]);
  }
  Ok([1.0 / neutral[0], 1.0 / neutral[1], 1.0 / neutral[2], f32::NAN])
}

#[cfg(test)]
mod tests {
  use std::io::Cursor;

  use super::*;
  use crate::RawImageData;
  use crate::formats::tiff::writer::TiffWriter;
  use crate::ljpeg92::LjpegCompressor;

  type TestResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;

  const WIDTH: usize = 16;
  const HEIGHT: usize = 8;

  /// Pixels that start far enough from the first prediction of 32768 to
  /// leave out the difference of 32768, which `dng_bug` reads differently
  fn pixels() -> Vec<u16> {
    (0..WIDTH * HEIGHT).map(|i| (256 + i * 37 % 3840) as u16).collect()
  }

  fn uncompressed_data() -> Vec<u8> {
    pixels().iter().flat_map(|p| p.to_le_bytes()).collect()
  }

  fn compressed_data() -> TestResult<Vec<u8>> {
    Ok(LjpegCompressor::new(&pixels(), WIDTH, HEIGHT, 1, 16, 1, 0, 0)?.encode()?)
  }

  /// 3FR file of the camera `model` with the raw data `data`
  fn tfr_file(model: &str, compression: Option<u16>, data: &[u8]) -> TestResult<Vec<u8>> {
    let mut buf = Cursor::new(Vec::new());
    let mut tiff = TiffWriter::new(&mut buf)?;
    let offset = tiff.write_data(data)?;
    let mut root = tiff.new_directory();
    root.add_tag(TiffCommonTag::Make, "Hasselblad");
    root.add_tag(TiffCommonTag::Model, model);
    root.add_tag(TiffCommonTag::ImageWidth, WIDTH as u32);
    root.add_tag(TiffCommonTag::ImageLength, HEIGHT as u32);
    if let Some(compression) = compression {
      root.add_tag(TiffCommonTag::Compression, compression);
    }
    root.add_tag(TiffCommonTag::StripOffsets, offset);
    root.add_tag(TiffCommonTag::StripByteCounts, data.len() as u32);
    root.add_tag(TiffCommonTag::WhiteLevel, 4095_u16);
    let neutral = [Rational::new(1, 2), Rational::new(1, 1), Rational::new(1, 2)];
    root.add_tag(TiffCommonTag::AsShotNeutral, &neutral[..]);
    tiff.build(root)?;
    Ok(buf.into_inner())
  }

  fn decode(file: &[u8]) -> Result<Vec<u16>> {
    let source = RawSource::new_from_slice(file);
    let decoder = crate::get_decoder(&source)?;
    match decoder.raw_image(&source, &RawDecodeParams::default(), false)?.data {
      RawImageData::Integer(data) => Ok(data),
      RawImageData::Float(_) => Err(decoder_error!("float data")),
    }
  }

  #[test]
  fn compression_tag_over_the_camera_hint() -> TestResult<()> {
    // The X2D 100C has the uncompressed hint, but Phocus stores its files
    // compressed
    let jpeg = compressed_data()?;
    assert_eq!(decode(&tfr_file("X2D 100C", Some(7), &jpeg)?)?, pixels());
    assert_eq!(decode(&tfr_file("X2D 100C", Some(1), &uncompressed_data())?)?, pixels());
    let result = decode(&tfr_file("X2D 100C", Some(5), &uncompressed_data())?);
    assert!(
      matches!(&result, Err(RawlerError::DecoderFailed { message, .. }) if message.contains("compression 5")),
      "{:?}",
      result
    );
    Ok(())
  }

  #[test]
  fn camera_hint_without_compression_tag() -> TestResult<()> {
    assert_eq!(decode(&tfr_file("X2D 100C", None, &uncompressed_data())?)?, pixels());
    let jpeg = compressed_data()?;
    assert_eq!(decode(&tfr_file("Hasselblad H6D-100cMS", None, &jpeg)?)?, pixels());
    Ok(())
  }

  #[test]
  fn wb_from_as_shot_neutral() -> Result<()> {
    let wb = as_shot_wb(&Value::from(&[Rational::new(1, 2), Rational::new(1, 1), Rational::new(1, 4)][..]))?;
    assert_eq!(wb[..3], [2.0, 1.0, 4.0]);
    assert!(as_shot_wb(&Value::from(&[Rational::new(1, 2), Rational::new(1, 1)][..])).is_err());
    let wb = as_shot_wb(&Value::from(&[Rational::new(0, 1), Rational::new(1, 1), Rational::new(1, 4)][..]))?;
    assert!(wb.iter().all(|v| v.is_nan()));
    Ok(())
  }
}
