use chrono::FixedOffset;
use chrono::NaiveDateTime;
use chrono::TimeZone;
use image::DynamicImage;
use image::ImageBuffer;
use image::ImageFormat;
use image::Luma;
use image::Rgb;
use log::debug;
use log::info;
use log::warn;
use rayon::iter::ParallelIterator;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::hash::Hash;
use std::panic;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use std::time::SystemTime;

use crate::Result;
use crate::alloc_image_ok;
use crate::alloc_image_typed_ok;
use crate::analyze::FormatDump;
use crate::bits::scale_u16;
use crate::decompressors::Decompressor;
use crate::decompressors::decompress_lines_fn;
use crate::decompressors::decompress_strips_fn;
use crate::decompressors::deflate::{DeflateDecompressor, DeflateIntDecompressor};
use crate::decompressors::jpeg::{JpegDecompressor, ModernJpegDecompressor};
use crate::decompressors::jpegxl::JpegXLDecompressor;
use crate::decompressors::packed::{PackedDecompressor, PackedIntDecompressor};
use crate::decompressors::vc5::decompress_vc5;
use crate::exif::Exif;
use crate::formats::ciff;
use crate::formats::jfif;
use crate::formats::tiff::CompressionMethod;
use crate::formats::tiff::ExtractFromIFD;
use crate::formats::tiff::GenericTiffReader;
use crate::formats::tiff::IFD;
use crate::formats::tiff::PhotometricInterpretation;
use crate::formats::tiff::SampleFormat;
use crate::formats::tiff::Value;
use crate::formats::tiff::ifd::DataMode;
use crate::formats::tiff::reader::TiffReader;
use crate::imgop::Dim2;
use crate::imgop::Point;
use crate::imgop::Rect;
use crate::lens::LensDescription;
use crate::pixarray::ImageRegionMut;
use crate::pixarray::ImageViewMut;
use crate::pixarray::Pix2D;
use crate::pixarray::PixU16;
use crate::pixarray::SubPixel;
use crate::pixarray::{deinterleave_cols, deinterleave_rows, deinterleave2x2, reorder_sub_tile_blocks};
use crate::rawsource::RawSource;
use crate::tags::DngTag;

macro_rules! fetch_ciff_tag {
  ($tiff:expr, $tag:expr) => {
    $tiff.find_entry($tag).ok_or_else(|| decoder_error!("Couldn't find tag {}", stringify!($tag)))?
  };
}

macro_rules! fetch_tiff_tag {
  ($ifd:expr, $tag:expr) => {
    $ifd
      .get_entry($tag)
      .map(|entry| &entry.value)
      .ok_or_else(|| decoder_error!("Couldn't find tag {}", stringify!($tag)))?
  };
}

#[allow(unused_macros)]
macro_rules! fetch_tiff_tag_variant {
  ($ifd:expr, $tag:expr, $variant:path) => {
    if let $variant(tmp) = $ifd
      .get_entry($tag)
      .map(|entry| &entry.value)
      .ok_or_else(|| decoder_error!("Couldn't find tag {}", stringify!($tag)))?
    {
      tmp
    } else {
      return Err(decoder_error!("fetch_tiff_tag_variant!(): tag {} has unepxected datatype", stringify!($tag)));
    }
  };
}

/*
macro_rules! fetch_ifd {
  ($tiff:expr, $tag:expr) => {
    $tiff
      .find_first_ifd($tag)
      .ok_or(format!("Couldn't find ifd with tag {}", stringify!($tag)).to_string())?
  };
}
 */

pub mod ari;
pub mod arw;
mod camera;
pub mod cr2;
pub mod cr3;
pub mod crw;
pub mod dcr;
pub mod dcs;
pub mod dng;
pub mod erf;
pub mod iiq;
pub mod kdc;
pub mod makernotes;
pub mod mef;
pub mod mos;
pub mod mrw;
pub mod nef;
pub mod nkd;
pub mod nrw;
pub mod orf;
pub mod pef;
pub mod qtk;
pub mod raf;
pub mod rw2;
pub mod srw;
pub mod sti;
pub mod tfr;
mod unwrapped;
pub mod x3f;

pub(crate) use camera::CameraLookup;
pub use camera::{BestQualityScale, Camera, DefaultScale, UnsupportedReason};

use crate::RawlerError;
use crate::formats::bmff::Bmff;
use crate::tags::ExifTag;
use crate::tags::TiffCommonTag;

pub use super::rawimage::*;

pub static CAMERAS_TOML: &str = include_str!(concat!(env!("OUT_DIR"), "/cameras.toml"));
pub static SAMPLE: &str = "\nPlease submit samples at https://raw.pixls.us/";
pub static BUG: &str = "\nPlease file a bug with a sample file at https://github.com/dnglab/dnglab/issues";

const SUPPORTED_FILES_EXT: [&str; 32] = [
  "ARI", "ARW", "ARQ", "CR2", "CR3", "CRM", "CRW", "DCR", "DCS", "DNG", "ERF", "IIQ", "KDC", "MEF", "MOS", "MRW", "NEF", "NRW", "ORF", "ORI", "PEF", "RAF",
  "RAW", "RW2", "RWL", "SRW", "STI", "3FR", "FFF", "X3F", "QTK", "GPR",
];

/// Get list of supported file extensions. All names
/// are upper-case.
pub fn supported_extensions() -> &'static [&'static str] {
  &SUPPORTED_FILES_EXT[..]
}

pub trait Readable: std::io::Read + std::io::Seek {}

pub type ReadableBoxed = Box<dyn Readable>;

#[derive(Default, Clone, Debug, Hash, Eq, PartialEq)]
pub struct RawDecodeParams {
  pub image_index: usize,
  /// Check the raw image digest of DNG files while decoding the raw image,
  /// a mismatch is an error
  pub verify_digest: bool,
}

/// Check that `params.image_index` selects an image the file actually contains.
///
/// Most formats hold a single raw image, and their decoders ignore
/// `image_index` entirely, so `Decoder::raw_image()` would happily return image
/// 0 when asked for image 5. Call this before decoding so an out-of-range index
/// is reported instead of quietly yielding the wrong frame.
///
/// The entry points in this crate ([`RawLoader::decode()`],
/// [`crate::analyze::extract_raw_pixels()`], DNG conversion and the develop
/// pipeline) all call it already; it is public for callers that drive a
/// [`Decoder`] directly.
pub fn validate_image_index(decoder: &dyn Decoder, params: &RawDecodeParams) -> Result<()> {
  let count = decoder.raw_image_count()?;
  if params.image_index >= count {
    return Err(decoder_error!(
      "Raw image index {} is out of range, this file contains {} raw image(s)",
      params.image_index,
      count
    ));
  }
  Ok(())
}

#[derive(Default, Debug, Clone)]
struct DecoderCache<T>
where
  T: Default + Clone,
{
  cache: Arc<std::sync::RwLock<HashMap<RawDecodeParams, T>>>,
}

impl<T> DecoderCache<T>
where
  T: Default + Clone,
{
  fn new() -> Self {
    Self::default()
  }

  fn get(&self, params: &RawDecodeParams) -> Option<T> {
    self.cache.read().expect("DecoderCache is poisoned").get(params).cloned()
  }

  fn set(&self, params: &RawDecodeParams, value: T) {
    self.cache.write().expect("DecoderCache is poisoned").insert(params.clone(), value);
  }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum WellKnownIFD {
  Root,
  Raw,
  Preview,
  Exif,
  ExifGps,
  VirtualDngRootTags,
  VirtualDngRawTags,
  /// The makernote IFD of the camera maker, parsed by the decoder
  Makernote,
  /// Container with all makernote data of the file, see [`makernotes`]
  VirtualMakernotes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
pub enum FormatHint {
  #[default]
  Unknown,
  CR2,
  CR3,
  CRW,
  NEF,
  ARW,
  RAF,
  RW2,
  ARI,
  DNG,
  DCR,
  DCS,
  ERF,
  IIQ,
  KDC,
  MEF,
  MOS,
  MRW,
  NRW,
  ORF,
  PEF,
  QTK,
  SRW,
  STI,
  TFR,
  X3F,
}

#[derive(Default, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RawMetadata {
  pub exif: Exif,
  pub model: String,
  pub make: String,
  pub lens: Option<LensDescription>,
  pub unique_image_id: Option<u128>,
  pub rating: Option<u32>,
}

impl RawMetadata {
  pub(crate) fn new(camera: &Camera, exif: Exif) -> Self {
    Self {
      exif,
      model: camera.clean_model.clone(),
      make: camera.clean_make.clone(),
      unique_image_id: None,
      lens: None,
      rating: None,
    }
  }

  pub(crate) fn new_with_lens(camera: &Camera, mut exif: Exif, lens: Option<LensDescription>) -> Self {
    if let Some(lens) = &lens {
      exif.extend_from_lens(lens);
    } else {
      // No lens found in database, keep the lens information from source EXIF (if any).
      log::warn!(
        "Lens resolver found no matching lens, falling back to EXIF lens data: make: {:?}, model: {:?}, spec: {:?}",
        exif.lens_make,
        exif.lens_model,
        exif.lens_spec
      );
    }
    Self {
      exif,
      model: camera.clean_model.clone(),
      make: camera.clean_make.clone(),
      unique_image_id: None,
      lens,
      rating: None,
    }
  }

  pub fn last_modified(&self) -> Result<Option<SystemTime>> {
    let tz = self.timezone_offset(1).or_else(|| self.exif.offset_time.as_deref().and_then(fixed_offset));
    exif_time(self.exif.modify_date.as_deref(), tz)
  }

  /// Time the image was captured: DateTimeOriginal in the time zone of
  /// OffsetTimeOriginal, TimeZoneOffset or OffsetTime, otherwise in the local
  /// time zone
  pub fn capture_time(&self) -> Result<Option<SystemTime>> {
    let tz = self
      .exif
      .offset_time_original
      .as_deref()
      .and_then(fixed_offset)
      .or_else(|| self.timezone_offset(0))
      .or_else(|| self.exif.offset_time.as_deref().and_then(fixed_offset));
    exif_time(self.exif.date_time_original.as_deref(), tz)
  }

  /// Value `index` of TimeZoneOffset in hours: 0 for DateTimeOriginal, 1 for ModifyDate
  fn timezone_offset(&self, index: usize) -> Option<FixedOffset> {
    let offset = *self.exif.timezone_offset.as_ref()?.get(index)?;
    let tz = FixedOffset::east_opt(offset as i32 * 3600);
    if tz.is_none() {
      log::warn!("TZ Offset overflow");
    }
    tz
  }
}

/// Time zone of an EXIF offset like "+02:00"
fn fixed_offset(offset: &str) -> Option<FixedOffset> {
  FixedOffset::from_str(offset).map_err(|err| log::warn!("Invalid fixed offset: {}", err)).ok()
}

/// Time of an EXIF date ("YYYY:MM:DD HH:MM:SS") in the time zone `tz`, or in
/// the local time zone without it
fn exif_time(date: Option<&str>, tz: Option<FixedOffset>) -> Result<Option<SystemTime>> {
  let Some(date) = date
    .map(|date| NaiveDateTime::parse_from_str(date, "%Y:%m:%d %H:%M:%S"))
    .transpose()
    .map_err(|err| RawlerError::decoder_failed(err.to_string()))?
  else {
    return Ok(None);
  };
  // Any timezone? Then correct...
  if let Some(tz) = tz {
    let time = tz
      .from_local_datetime(&date)
      .earliest()
      .ok_or(decoder_error!("Failed to convert datetime to local: {:?}", date))?;
    return Ok(Some(time.into()));
  }
  match chrono::Local.from_local_datetime(&date).earliest() {
    Some(time) => Ok(Some(time.into())),
    None => {
      log::warn!("Failed to convert ts to local time");
      Ok(None)
    }
  }
}

pub trait Decoder: Send {
  fn raw_image(&self, file: &RawSource, params: &RawDecodeParams, dummy: bool) -> Result<RawImage>;

  /// Checks that raw_image() can decode this file, which requires the camera to be in
  /// the camera database. Metadata, thumbnails and previews are available regardless.
  fn check_supported(&self) -> Result<()>;

  fn raw_image_count(&self) -> Result<usize> {
    Ok(1)
  }

  /// Gives the metadata for a Raw. This is not the original data but
  /// a generalized set of metadata attributes.
  fn raw_metadata(&self, file: &RawSource, params: &RawDecodeParams) -> Result<RawMetadata>;

  fn xpacket(&self, _file: &RawSource, _params: &RawDecodeParams) -> Result<Option<Vec<u8>>> {
    Ok(None)
  }

  fn thumbnail_image(&self, _file: &RawSource, _params: &RawDecodeParams) -> Result<Option<DynamicImage>> {
    info!("Decoder has no thumbnail image support");
    Ok(None)
  }

  // TODO: clarify preview and full image
  fn full_image(&self, _file: &RawSource, _params: &RawDecodeParams) -> Result<Option<DynamicImage>> {
    warn!("Decoder has no full image support");
    Ok(None)
  }

  fn preview_image(&self, _file: &RawSource, _params: &RawDecodeParams) -> Result<Option<DynamicImage>> {
    info!("Decoder has no preview image support");
    Ok(None)
  }

  fn format_dump(&self) -> FormatDump;

  /// A well-known IFD of the file. Some IFDs, like the virtual makernotes of
  /// CR3 files, depend on the image that `params` selects.
  fn ifd(&self, _file: &RawSource, _params: &RawDecodeParams, _wk_ifd: WellKnownIFD) -> Result<Option<Arc<IFD>>> {
    Ok(None)
  }

  fn format_hint(&self) -> FormatHint;
}

/// Possible orientations of an image
///
/// Values are taken from the IFD tag Orientation (0x0112) in most cases but they can be
/// obtained from other metadata in the file.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[allow(missing_docs)]
pub enum Orientation {
  Normal,
  HorizontalFlip,
  Rotate180,
  VerticalFlip,
  Transpose,
  Rotate90,
  Transverse,
  Rotate270,
}

impl Orientation {
  /// Convert a u16 from the IFD tag Orientation (0x0112) into its corresponding
  /// enum value. An invalid value gives `None`.
  pub fn from_u16(orientation: u16) -> Option<Orientation> {
    match orientation {
      1 => Some(Orientation::Normal),
      2 => Some(Orientation::HorizontalFlip),
      3 => Some(Orientation::Rotate180),
      4 => Some(Orientation::VerticalFlip),
      5 => Some(Orientation::Transpose),
      6 => Some(Orientation::Rotate90),
      7 => Some(Orientation::Transverse),
      8 => Some(Orientation::Rotate270),
      _ => None,
    }
  }

  /// Convert a clockwise rotation in degrees into its corresponding enum value.
  /// A rotation that isn't a multiple of 90 degrees gives `None`.
  pub fn from_degrees(degrees: i32) -> Option<Orientation> {
    match degrees.rem_euclid(360) {
      0 => Some(Orientation::Normal),
      90 => Some(Orientation::Rotate90),
      180 => Some(Orientation::Rotate180),
      270 => Some(Orientation::Rotate270),
      _ => None,
    }
  }

  /// Extract orientation from a TiffIFD. If the given TiffIFD has an invalid
  /// value or contains no orientation data `None` is returned
  fn from_tiff(tiff: &IFD) -> Option<Orientation> {
    let orientation = tiff.get_entry(TiffCommonTag::Orientation)?.value.get_u16(0).ok().flatten()?;
    Orientation::from_u16(orientation)
  }

  /// Convert orientation to an image flip operation tuple. The first field is
  /// if x and y coordinates should be swapped (transposed). The second and
  /// third field is horizontal and vertical flipping respectively. For a
  /// correct result, flipping must be done before transposing.
  pub fn to_flips(&self) -> (bool, bool, bool) {
    match *self {
      Orientation::Normal => (false, false, false),
      Orientation::VerticalFlip => (false, false, true),
      Orientation::HorizontalFlip => (false, true, false),
      Orientation::Rotate180 => (false, true, true),
      Orientation::Transpose => (true, false, false),
      Orientation::Rotate90 => (true, false, true),
      Orientation::Rotate270 => (true, true, false),
      Orientation::Transverse => (true, true, true),
    }
  }

  /// Does the opposite of to_flips()
  pub fn from_flips(flips: (bool, bool, bool)) -> Self {
    match flips {
      (false, false, false) => Orientation::Normal,
      (false, false, true) => Orientation::VerticalFlip,
      (false, true, false) => Orientation::HorizontalFlip,
      (false, true, true) => Orientation::Rotate180,
      (true, false, false) => Orientation::Transpose,
      (true, false, true) => Orientation::Rotate90,
      (true, true, false) => Orientation::Rotate270,
      (true, true, true) => Orientation::Transverse,
    }
  }

  /// The orientation of applying `self` first and `next` afterwards
  pub fn then(self, next: Orientation) -> Orientation {
    // Matrices of the orientations for x to the right and y down
    let matrix = |orientation: Orientation| -> [[i8; 2]; 2] {
      match orientation {
        Orientation::Normal => [[1, 0], [0, 1]],
        Orientation::HorizontalFlip => [[-1, 0], [0, 1]],
        Orientation::Rotate180 => [[-1, 0], [0, -1]],
        Orientation::VerticalFlip => [[1, 0], [0, -1]],
        Orientation::Transpose => [[0, 1], [1, 0]],
        Orientation::Rotate90 => [[0, -1], [1, 0]],
        Orientation::Transverse => [[0, -1], [-1, 0]],
        Orientation::Rotate270 => [[0, 1], [-1, 0]],
      }
    };
    let (a, b) = (matrix(self), matrix(next));
    let product = [0, 1].map(|row| [0, 1].map(|col| b[row][0] * a[0][col] + b[row][1] * a[1][col]));
    [
      Orientation::Normal,
      Orientation::HorizontalFlip,
      Orientation::Rotate180,
      Orientation::VerticalFlip,
      Orientation::Transpose,
      Orientation::Rotate90,
      Orientation::Transverse,
      Orientation::Rotate270,
    ]
    .into_iter()
    .find(|orientation| matrix(*orientation) == product)
    .unwrap_or(Orientation::Normal)
  }

  /// Convert orientation to the Tiff Orientation value
  pub fn to_u16(&self) -> u16 {
    match *self {
      Orientation::Normal => 1,
      Orientation::HorizontalFlip => 2,
      Orientation::Rotate180 => 3,
      Orientation::VerticalFlip => 4,
      Orientation::Transpose => 5,
      Orientation::Rotate90 => 6,
      Orientation::Transverse => 7,
      Orientation::Rotate270 => 8,
    }
  }
}

pub(crate) fn ok_cfa_image(camera: Camera, cpp: usize, wb_coeffs: [f32; 4], image: PixU16, dummy: bool) -> Result<RawImage> {
  assert_eq!(cpp, 1);
  Ok(RawImage::new(
    camera.clone(),
    image,
    cpp,
    wb_coeffs,
    RawPhotometricInterpretation::Cfa(CFAConfig::new_from_camera(&camera)),
    None,
    None,
    dummy,
  ))
}

pub(crate) fn ok_cfa_image_with_blacklevels(camera: Camera, cpp: usize, wb_coeffs: [f32; 4], blacks: [u32; 4], image: PixU16, dummy: bool) -> Result<RawImage> {
  assert_eq!(cpp, 1);
  let blacklevel = BlackLevel::new(&blacks, camera.cfa.width, camera.cfa.height, cpp);
  let img = RawImage::new(
    camera.clone(),
    image,
    cpp,
    wb_coeffs,
    RawPhotometricInterpretation::Cfa(CFAConfig::new_from_camera(&camera)),
    Some(blacklevel),
    None,
    dummy,
  );
  Ok(img)
}

/*
pub(crate) fn ok_cfa_image_with_black_white(camera: Camera, cpp: usize, wb_coeffs: [f32; 4], black: u32, white: u32, image: PixU16, dummy: bool) -> Result<RawImage> {
  assert_eq!(cpp, 1);
  let blacklevel = BlackLevel::new(&vec![black; cpp], 1, 1, cpp);
  let whitelevel = WhiteLevel::new(vec![white; cpp]);
  let img = RawImage::new(
    camera.clone(),
    image,
    cpp,
    wb_coeffs,
    RawPhotometricInterpretation::Cfa(CFAConfig::new_from_camera(&camera)),
    Some(blacklevel),
    Some(whitelevel),
    dummy,
  );
  Ok(img)
}
   */

/// The root, EXIF or GPS IFD of a TIFF structure, `None` for other well-known IFDs
pub(crate) fn tiff_ifd(root: &IFD, wk_ifd: WellKnownIFD) -> Option<Arc<IFD>> {
  let sub_ifd = |tag: ExifTag| root.get_sub_ifd_all(tag).and_then(|list| list.first());
  match wk_ifd {
    WellKnownIFD::Root => Some(root),
    WellKnownIFD::Exif => sub_ifd(ExifTag::ExifOffset),
    WellKnownIFD::ExifGps => sub_ifd(ExifTag::GPSInfo),
    _ => None,
  }
  .cloned()
  .map(Arc::new)
}

pub(crate) fn dynamic_image_from_jpeg_interchange_format(ifd: &IFD, rawsource: &RawSource) -> Result<DynamicImage> {
  let offset = fetch_tiff_tag!(ifd, ExifTag::JPEGInterchangeFormat).force_usize(0) as u64;
  let size = fetch_tiff_tag!(ifd, ExifTag::JPEGInterchangeFormatLength).force_usize(0) as u64;
  let buf = rawsource.subview(offset, size)?;
  image::load_from_memory_with_format(buf, ImageFormat::Jpeg).map_err(|err| decoder_error!("Failed to read JPEG image: {:?}", err))
}

pub(crate) fn dynamic_image_from_ifd(ifd: &IFD, rawsource: &RawSource) -> Result<DynamicImage> {
  let tiff_width = fetch_tiff_tag!(ifd, TiffCommonTag::ImageWidth).force_usize(0);
  let tiff_height = fetch_tiff_tag!(ifd, TiffCommonTag::ImageLength).force_usize(0);
  let cpp = fetch_tiff_tag!(ifd, TiffCommonTag::SamplesPerPixel).force_usize(0);
  let bits = fetch_tiff_tag!(ifd, TiffCommonTag::BitsPerSample).force_u32(0);
  let image = plain_image_from_ifd(ifd, rawsource)?;
  match image {
    RawImageData::Integer(samples) => match bits {
      8 => {
        let buf: Vec<u8> = samples.into_iter().map(|p| p as u8).collect();
        match cpp {
          1 => Ok(DynamicImage::ImageLuma8(
            ImageBuffer::<Luma<u8>, Vec<u8>>::from_raw(tiff_width as u32, tiff_height as u32, buf.to_vec())
              .ok_or(decoder_error!("Create RGB thumbnail from strip failed"))?,
          )),
          3 => Ok(DynamicImage::ImageRgb8(
            ImageBuffer::<Rgb<u8>, Vec<u8>>::from_raw(tiff_width as u32, tiff_height as u32, buf.to_vec())
              .ok_or(decoder_error!("Create RGB thumbnail from strip failed"))?,
          )),
          _ => Err(decoder_error!("Unsupported image with {} samples per pixel", cpp)),
        }
      }
      9..=16 => {
        let samples = if bits == 16 {
          samples
        } else {
          samples.into_par_iter().map(|p| scale_u16(p, bits)).collect()
        };
        match cpp {
          1 => Ok(DynamicImage::ImageLuma16(
            ImageBuffer::<Luma<u16>, Vec<u16>>::from_raw((tiff_width) as u32, tiff_height as u32, samples).ok_or(decoder_error!("Create Y image failed"))?,
          )),
          3 => Ok(DynamicImage::ImageRgb16(
            ImageBuffer::<Rgb<u16>, Vec<u16>>::from_raw((tiff_width) as u32, tiff_height as u32, samples).ok_or(decoder_error!("Create RGB image failed"))?,
          )),
          _ => Err(decoder_error!("Unsupported image with {} samples per pixel", cpp)),
        }
      }
      _ => Err(decoder_error!("Unsupported image with {} bits per sample", bits)),
    },
    RawImageData::Float(samples) => match cpp {
      3 => Ok(DynamicImage::ImageRgb32F(
        // This may not work, rescaling required.
        ImageBuffer::<Rgb<f32>, Vec<f32>>::from_raw(tiff_width as u32, tiff_height as u32, samples).ok_or(decoder_error!("Create RGB image failed"))?,
      )),
      _ => Err(decoder_error!("Unsupported floating point image with {} samples per pixel", cpp)),
    },
  }
}

/// Decodes a complete image from a TIFF IFD into a [`RawImageData`] buffer.
///
/// Inspects the IFD for the compression method, sample format, storage layout
/// (strips vs. tiles), bit depth, and photometric interpretation, then
/// dispatches to the appropriate decompressor. After decompression the pixel
/// buffer is cropped to the nominal image dimensions (removing any codec
/// padding), and optional post-processing steps are applied:
///
/// * **Sub-tile blocks** — if a DNG `SubTileBlockSize` tag is present, the
///   blocks within each tile (or strip) are reordered before cropping.
/// * **Deinterleaving** — if DNG `RowInterleaveFactor` / DNG 1.7.1
///   `ColumnInterleaveFactor` tags are present, rows and columns are
///   reordered.
///
/// A DNG `LinearizationTable` is not applied here, as it must be applied
/// after OpcodeList1 (see [`RawImage::apply_scaling`]).
///
/// # Supported combinations
///
/// | Sample format | Compression                    | Storage        |
/// |---------------|--------------------------------|----------------|
/// | `Uint` (u16)  | None                           | Strips / Tiles |
/// | `Uint` (u16)  | ModernJPEG (lossy or lossless) | Strips / Tiles |
/// | `Uint` (u16)  | LossyJPEG                      | Strips / Tiles |
/// | `Uint` (u16)  | JPEG-XL                        | Strips / Tiles |
/// | `Uint` (u16)  | Deflate (8 / 16 bit)           | Strips / Tiles |
/// | `Uint` (>16 bits, as f32) | None / Deflate (32 bit)  | Strips / Tiles |
/// | `IEEEFP` (f32)| None                           | Strips / Tiles |
/// | `IEEEFP` (f32)| Deflate                        | Strips / Tiles |
/// | `IEEEFP` (f32)| JPEG-XL (16 bit)               | Strips / Tiles |
///
/// All other combinations return an error.
///
/// # Arguments
/// * `ifd` - The IFD that describes the image. Must contain at minimum
///   `ImageWidth`, `ImageLength`, `SamplesPerPixel`, `BitsPerSample`, and the
///   relevant strip/tile offset tags.
/// * `rawsource` - The raw file data used to read compressed pixel bytes.
///
/// # Errors
/// Returns an error if required tags are missing, the compression /
/// storage combination is unsupported, or any decompressor fails.
pub fn plain_image_from_ifd(ifd: &IFD, rawsource: &RawSource) -> Result<RawImageData> {
  plain_image_from_ifd_ext(ifd, rawsource, false, false)
}

/// Same as [`plain_image_from_ifd`], `ljpeg_dng_bug` enables the 16-bit LJPEG
/// deviation used by DNG files with DNGVersion < 1.1.0.0. With `dummy`, the
/// pixels are not decoded and the returned data is empty.
pub fn plain_image_from_ifd_ext(ifd: &IFD, rawsource: &RawSource, ljpeg_dng_bug: bool, dummy: bool) -> Result<RawImageData> {
  let endian = ifd.endian;
  let tiff_width = fetch_tiff_tag!(ifd, TiffCommonTag::ImageWidth).force_usize(0);
  let tiff_height = fetch_tiff_tag!(ifd, TiffCommonTag::ImageLength).force_usize(0);
  let cpp = fetch_tiff_tag!(ifd, TiffCommonTag::SamplesPerPixel).force_usize(0);
  let bits = fetch_tiff_tag!(ifd, TiffCommonTag::BitsPerSample).force_u32(0);
  let sample_format = SampleFormat::extract(ifd)?.unwrap_or(SampleFormat::Uint);
  let compression = CompressionMethod::extract(ifd)?.unwrap_or(CompressionMethod::None);

  log::debug!(
    "plain_image_from_ifd(): {}x{}, cpp={}, bits={}, compression={:?}, sample_format={:?}, data_mode={:?}, endian={:?}",
    tiff_width,
    tiff_height,
    cpp,
    bits,
    compression,
    sample_format,
    ifd.data_mode()?,
    endian,
  );

  match sample_format {
    // Unsigned integer data with more than 16 bits does not fit into u16 storage,
    // so it is returned as f32 holding the raw integer values.
    SampleFormat::Uint if bits > 16 => {
      let pixbuf = match (compression, ifd.data_mode()?) {
        (CompressionMethod::None, DataMode::Strips) => decode_strips::<f32>(rawsource, ifd, PackedIntDecompressor::new(bits, endian), dummy)?,
        (CompressionMethod::None, DataMode::Tiles) => decode_tiles::<f32>(rawsource, ifd, PackedIntDecompressor::new(bits, endian), dummy)?,
        // Deflate is allowed for 32-bit integer data
        (CompressionMethod::Deflate, data_mode) if bits == 32 => {
          let predictor = ifd.get_entry(TiffCommonTag::Predictor).map(|tag| tag.force_u16(0)).unwrap_or(1);
          let dc = DeflateIntDecompressor::new(cpp, predictor, bits, endian).map_err(RawlerError::decoder_failed)?;
          match data_mode {
            DataMode::Strips => decode_strips::<f32>(rawsource, ifd, dc, dummy)?,
            DataMode::Tiles => decode_tiles::<f32>(rawsource, ifd, dc, dummy)?,
          }
        }
        _ => {
          return Err(decoder_error!(
            "Unsupported compression method: {:?}, storage: {:?}, bits: {}",
            compression,
            ifd.data_mode()?,
            bits
          ));
        }
      };
      let pixbuf = reorder_and_crop(pixbuf, ifd, tiff_width, tiff_height, cpp)?;
      let pixbuf = deinterleave(pixbuf, ifd, tiff_width, tiff_height, cpp)?;
      Ok(RawImageData::Float(pixbuf.into_inner()))
    }
    SampleFormat::Uint => {
      let mut pixbuf = match (compression, ifd.data_mode()?) {
        (CompressionMethod::None, DataMode::Strips) => decode_strips::<u16>(rawsource, ifd, PackedDecompressor::new(bits, endian), dummy)?,
        (CompressionMethod::None, DataMode::Tiles) => decode_tiles::<u16>(rawsource, ifd, PackedDecompressor::new(bits, endian), dummy)?,
        (CompressionMethod::ModernJPEG, DataMode::Strips) => decode_strips::<u16>(rawsource, ifd, ModernJpegDecompressor::new(ljpeg_dng_bug), dummy)?,
        (CompressionMethod::ModernJPEG, DataMode::Tiles) => decode_tiles::<u16>(rawsource, ifd, ModernJpegDecompressor::new(ljpeg_dng_bug), dummy)?,
        (CompressionMethod::LossyJPEG, DataMode::Strips) => decode_strips::<u16>(rawsource, ifd, JpegDecompressor::new(), dummy)?,
        (CompressionMethod::LossyJPEG, DataMode::Tiles) => decode_tiles::<u16>(rawsource, ifd, JpegDecompressor::new(), dummy)?,
        (CompressionMethod::JPEGXL, DataMode::Strips) => decode_strips::<u16>(rawsource, ifd, JpegXLDecompressor::new(bits), dummy)?,
        (CompressionMethod::JPEGXL, DataMode::Tiles) => decode_tiles::<u16>(rawsource, ifd, JpegXLDecompressor::new(bits), dummy)?,
        (CompressionMethod::VC5, DataMode::Tiles) => decompress_vc5(rawsource, ifd, bits, dummy)?,
        // Deflate is allowed for 8 and 16-bit masks
        (CompressionMethod::Deflate, data_mode) => {
          let predictor = ifd.get_entry(TiffCommonTag::Predictor).map(|tag| tag.force_u16(0)).unwrap_or(1);
          let dc = DeflateIntDecompressor::new(cpp, predictor, bits, endian).map_err(RawlerError::decoder_failed)?;
          match data_mode {
            DataMode::Strips => decode_strips::<u16>(rawsource, ifd, dc, dummy)?,
            DataMode::Tiles => decode_tiles::<u16>(rawsource, ifd, dc, dummy)?,
          }
        }
        _ => {
          return Err(decoder_error!(
            "Unsupported compression method: {:?}, storage: {:?}",
            compression,
            ifd.data_mode()?
          ));
        }
      };

      pixbuf = reorder_and_crop(pixbuf, ifd, tiff_width, tiff_height, cpp)?;
      pixbuf = deinterleave(pixbuf, ifd, tiff_width, tiff_height, cpp)?;
      Ok(RawImageData::Integer(pixbuf.into_inner()))
    }
    // Floating Point (IEEE) storage
    SampleFormat::IEEEFP => {
      //let mut pixbuf: PixF32 = alloc_image_f32_plain!(decode_width * cpp, decode_height, false);
      let mut pixbuf = match (compression, ifd.data_mode()?) {
        (CompressionMethod::None, DataMode::Strips) => decode_strips::<f32>(rawsource, ifd, PackedDecompressor::new(bits, endian), dummy)?,
        (CompressionMethod::None, DataMode::Tiles) => decode_tiles::<f32>(rawsource, ifd, PackedDecompressor::new(bits, endian), dummy)?,
        (CompressionMethod::Deflate, data_mode) => {
          let predictor = ifd.get_entry(TiffCommonTag::Predictor).map(|tag| tag.force_u16(0)).unwrap_or(1);
          let dc = DeflateDecompressor::new(cpp, predictor, bits, endian).map_err(RawlerError::decoder_failed)?;
          match data_mode {
            DataMode::Strips => decode_strips::<f32>(rawsource, ifd, dc, dummy)?,
            DataMode::Tiles => decode_tiles::<f32>(rawsource, ifd, dc, dummy)?,
          }
        }
        (CompressionMethod::JPEGXL, DataMode::Strips) => decode_strips::<f32>(rawsource, ifd, JpegXLDecompressor::new(bits), dummy)?,
        (CompressionMethod::JPEGXL, DataMode::Tiles) => decode_tiles::<f32>(rawsource, ifd, JpegXLDecompressor::new(bits), dummy)?,
        _ => {
          return Err(decoder_error!(
            "Unsupported compression method: {:?}, storage: {:?}",
            compression,
            ifd.data_mode()?
          ));
        }
      };

      pixbuf = reorder_and_crop(pixbuf, ifd, tiff_width, tiff_height, cpp)?;
      pixbuf = deinterleave(pixbuf, ifd, tiff_width, tiff_height, cpp)?;
      Ok(RawImageData::Float(pixbuf.into_inner()))
    }
    _ => Err(decoder_error!("Unsupported sample format: {:?}", sample_format)),
  }
}

/// Reorder sub-tile blocks (DNG SubTileBlockSize) and crop the decoded buffer
/// to the image size.
///
/// The crop must happen before deinterleaving, as padded pixels (e.g. from
/// LJPEG tiles) would corrupt it.
fn reorder_and_crop<T>(mut pixbuf: Pix2D<T>, ifd: &IFD, width: usize, height: usize, cpp: usize) -> Result<Pix2D<T>>
where
  T: SubPixel,
{
  if let Some(block_size) = ifd.get_entry(DngTag::SubTileBlockSize) {
    let (block_rows, block_cols) = (block_size.force_usize(0), block_size.force_usize(1));
    // SubTileBlockSize is only in effect for more than one block row
    if block_rows > 1 {
      // Strips are handled as tiles with full image width
      let (tile_w, tile_h) = match ifd.data_mode()? {
        DataMode::Tiles => (
          fetch_tiff_tag!(ifd, TiffCommonTag::TileWidth).force_usize(0),
          fetch_tiff_tag!(ifd, TiffCommonTag::TileLength).force_usize(0),
        ),
        DataMode::Strips => (
          width,
          ifd
            .get_entry(TiffCommonTag::RowsPerStrip)
            .map(|tag| tag.force_usize(0))
            .unwrap_or(height)
            .min(height),
        ),
      };
      reorder_sub_tile_blocks(&mut pixbuf, cpp, tile_w, tile_h, block_rows, block_cols).map_err(RawlerError::decoder_failed)?;
    }
  }
  Ok(pixbuf.into_crop(Rect::new(Point::zero(), Dim2::new(width * cpp, height))))
}

/// Restore row and column order of interleaved images (DNG RowInterleaveFactor
/// and ColumnInterleaveFactor).
fn deinterleave<T>(pixbuf: Pix2D<T>, ifd: &IFD, width: usize, height: usize, cpp: usize) -> Result<Pix2D<T>>
where
  T: SubPixel,
{
  let row_ilf = ifd.get_entry(DngTag::RowInterleaveFactor).map(|tag| tag.force_usize(0)).unwrap_or(1);
  let col_ilf = ifd.get_entry(DngTag::ColumnInterleaveFactor).map(|tag| tag.force_usize(0)).unwrap_or(1);
  Ok(match (row_ilf, col_ilf) {
    (0, _) | (_, 0) => {
      return Err(decoder_error!("Invalid interleave factors: rows {}, columns {}", row_ilf, col_ilf));
    }
    (1, 1) => pixbuf,
    // DNG 1.7.1 may store JPEG-XL data in 2x2 interleaved format, the fast path
    // requires fields of equal size
    (2, 2) if cpp == 1 && width.is_multiple_of(2) && height.is_multiple_of(2) => deinterleave2x2(&pixbuf).map_err(RawlerError::decoder_failed)?,
    (row_ilf, col_ilf) => {
      let mut pixbuf = pixbuf;
      if row_ilf > 1 && row_ilf < height {
        pixbuf = deinterleave_rows(&pixbuf, row_ilf);
      }
      if col_ilf > 1 && col_ilf < width {
        pixbuf = deinterleave_cols(&pixbuf, cpp, col_ilf);
      }
      pixbuf
    }
  })
}

/// Bytes of `width` × `height` pixels of `bits` bits, an error of `format`
/// for an image without pixels or a size that overflows
pub(crate) fn image_bytes(format: &str, width: usize, height: usize, bits: usize) -> Result<usize> {
  width
    .checked_mul(height)
    .and_then(|pixels| pixels.checked_mul(bits))
    .filter(|_| width > 0 && height > 0)
    .map(|bits| bits.div_ceil(8))
    .ok_or_else(|| decoder_error!("{}: invalid image size {}x{}", format, width, height))
}

/// The bytes of a tag value, an error if it is no byte data or shorter than
/// `len` bytes
pub(crate) fn tag_data(value: &Value, len: usize) -> Result<&[u8]> {
  let data = value.get_data()?;
  if data.len() < len {
    return Err(decoder_error!("Tag data has {} bytes, but {} bytes are required", data.len(), len));
  }
  Ok(data)
}

/// Decodes a strip-organised raw image into a flat pixel buffer.
///
/// Reads strip offsets and byte counts from `raw` (TIFF tags `StripOffsets`,
/// `StripByteCounts`, `RowsPerStrip`, `ImageWidth`, `ImageLength`, and
/// `SamplesPerPixel`) and decompresses every strip with `dc`. Strips of data
/// with a fixed size (see [`Decompressor::data_size`]) are read with that size
/// if their StripByteCounts value is smaller and the file has the bytes.
///
/// # Arguments
/// * `file` - Source file handle used to read strip data.
/// * `raw` - The IFD describing the image (must contain the tags listed above).
/// * `dc` - A decompressor valid for any borrow lifetime.
/// * `dummy` - When `true`, allocates an uninitialised output buffer and skips
///   decompression (used for probing / benchmarking).
///
/// # Errors
/// Returns an error if required TIFF tags are missing, strip data cannot be
/// read, or the decompressor returns an error for any strip.
pub(super) fn decode_strips<T>(file: &RawSource, raw: &IFD, dc: impl for<'a> Decompressor<'a, T>, dummy: bool) -> Result<Pix2D<T>>
where
  T: SubPixel,
{
  let width = fetch_tiff_tag!(raw, TiffCommonTag::ImageWidth).force_usize(0);
  let height = fetch_tiff_tag!(raw, TiffCommonTag::ImageLength).force_usize(0);
  let cpp = fetch_tiff_tag!(raw, TiffCommonTag::SamplesPerPixel).force_usize(0);
  // More rows per strip than the image has are the same as one strip
  let rows_per_strip = raw
    .get_entry(TiffCommonTag::RowsPerStrip)
    .map(|tag| tag.force_usize(0))
    .unwrap_or(height)
    .min(height);
  if rows_per_strip == 0 {
    return Err(decoder_error!("Strips of 0 rows are invalid"));
  }
  // The samples have up to 32 bits
  let line_width = width
    .checked_mul(cpp)
    .ok_or_else(|| decoder_error!("Image of {} samples per pixel overflows", cpp))?;
  image_bytes("Strips", line_width, height, 32)?;
  // The last strip has the remaining rows
  let (strips, cont) = raw.strip_data_with_size(file, |strip| {
    let rows = rows_per_strip.min(height.saturating_sub(strip.saturating_mul(rows_per_strip)));
    dc.data_size(rows, line_width).map(|bytes| bytes as u64)
  })?;
  // If we have a continous buffer, we can optimize decompression of multiple strips.
  if let Some(src) = cont
    && dc.can_skip_rows()
  {
    // Some decompressors performing badly when skip_rows is > 0, because they need to
    // decompress the skipped rows anyway.
    Ok(
      decompress_lines_fn(line_width, height, dummy, &|line, row| {
        dc.decompress(src, row, std::iter::once(line), line_width)
      })
      .map_err(RawlerError::decoder_failed)?,
    )
  } else {
    Ok(
      decompress_strips_fn(line_width, height, rows_per_strip, dummy, &|lines, strip, _row| {
        let src = strips
          .get(strip)
          .ok_or_else(|| format!("Strip {} is missing, the image has {} strips", strip, strips.len()))?;
        dc.decompress(src, 0, lines.chunks_exact_mut(line_width), line_width)
      })
      .map_err(RawlerError::decoder_failed)?,
    )
  }
}

/// Decodes a tile-organised raw image into a flat pixel buffer.
///
/// Reads tile geometry and data offsets from `raw` (TIFF tags `TileWidth`,
/// `TileLength`, `TileOffsets`, `TileByteCounts`, `ImageWidth`, `ImageLength`,
/// and `SamplesPerPixel`) and decompresses every tile with `dc`.
///
/// An error is returned early if the number of tile offsets does not match the
/// expected column × row tile count.
///
/// # Arguments
/// * `file` - Source file handle used to read tile data.
/// * `raw` - The IFD describing the image (must contain the tags listed above).
/// * `dc` - A decompressor valid for any borrow lifetime.
/// * `dummy` - When `true`, allocates an uninitialised output buffer and skips
///   decompression (used for probing / benchmarking).
///
/// # Errors
/// Returns an error if required TIFF tags are missing, the tile count does not
/// match the offset table, tile data cannot be read, or the decompressor
/// returns an error for any tile.
pub(super) fn decode_tiles<T>(file: &RawSource, raw: &IFD, dc: impl for<'a> Decompressor<'a, T>, dummy: bool) -> Result<Pix2D<T>>
where
  T: SubPixel,
{
  let tiles_src = raw.tile_data(file)?;

  let width = fetch_tiff_tag!(raw, TiffCommonTag::ImageWidth).force_usize(0);
  let height = fetch_tiff_tag!(raw, TiffCommonTag::ImageLength).force_usize(0);
  let cpp = fetch_tiff_tag!(raw, TiffCommonTag::SamplesPerPixel).force_usize(0);
  let twidth = fetch_tiff_tag!(raw, TiffCommonTag::TileWidth).force_usize(0); // * cpp;
  let tlength = fetch_tiff_tag!(raw, TiffCommonTag::TileLength).force_usize(0);
  if twidth == 0 || tlength == 0 || cpp == 0 {
    return Err(decoder_error!(
      "Tiles of {}x{} pixels with {} samples per pixel are invalid",
      twidth,
      tlength,
      cpp
    ));
  }
  image_bytes("Tiles", width, height, 32)?;

  let coltiles = width.div_ceil(twidth);
  let rowtiles = height.div_ceil(tlength);
  // The tiles cover the image, the samples have up to 32 bits
  let (decode_width, decode_height) = coltiles
    .checked_mul(twidth)
    .zip(rowtiles.checked_mul(tlength))
    .ok_or_else(|| decoder_error!("Tiles of {}x{} pixels overflow", twidth, tlength))?;
  let decode_samples = decode_width
    .checked_mul(cpp)
    .ok_or_else(|| decoder_error!("Tiles of {} samples per pixel overflow", cpp))?;
  image_bytes("Tiles", decode_samples, decode_height, 32)?;
  if coltiles.checked_mul(rowtiles) != Some(tiles_src.len()) {
    return Err(decoder_error!(
      "DNG: trying to decode {} tiles from {} offsets",
      coltiles.saturating_mul(rowtiles),
      tiles_src.len()
    ));
  }

  let mut pixbuf = alloc_image_typed_ok!(T, decode_samples, decode_height, dummy);

  // Each tile decodes into its region of the image
  let view = ImageViewMut::new(&mut pixbuf.data, decode_width, decode_height, cpp);
  let tiles = ImageRegionMut::from(view).split_regions_mut_tiled(Dim2::new(twidth, tlength));

  let line_width = twidth * cpp;
  tiles_src
    .par_iter()
    .zip(tiles)
    .try_for_each(|(src, mut tile)| dc.decompress(src, 0, tile.rows_mut(), line_width))
    .map_err(RawlerError::decoder_failed)?;

  Ok(pixbuf)
}

/// Test for a TIFF file whose main image is an already rendered RGB image
///
/// Image editors and metadata tools copy the camera tags of the raw file to such
/// files, so make, model and makernotes don't tell them from raw files. Raw files
/// may also have an RGB image in IFD0, but only as a preview: it is marked as
/// reduced image, there is an IFD with CFA data, or the image is far too small for
/// the size of the file.
fn is_rendered_tiff(tiff: &GenericTiffReader, file_size: usize) -> bool {
  let root = tiff.root_ifd();
  let value = |tag: TiffCommonTag| root.get_entry(tag).map_or(0, |entry| entry.force_usize(0));

  let photometric = value(TiffCommonTag::PhotometricInt);
  let rgb = photometric == PhotometricInterpretation::RGB as usize || photometric == PhotometricInterpretation::YCbCr as usize;
  // Old-style JPEG is only used for the previews of raw files
  let preview = value(TiffCommonTag::NewSubFileType) & 1 == 1 || value(TiffCommonTag::Compression) == CompressionMethod::OldJPEG as usize;
  if !rgb || preview || value(TiffCommonTag::SamplesPerPixel) < 3 || tiff.find_first_ifd_with_tag(TiffCommonTag::CFAPattern).is_some() {
    return false;
  }

  // Size of the uncompressed image, the image in the file may be much smaller
  let image_bits = [
    TiffCommonTag::ImageWidth,
    TiffCommonTag::ImageLength,
    TiffCommonTag::SamplesPerPixel,
    TiffCommonTag::BitsPerSample,
  ]
  .into_iter()
  .fold(1, |size: usize, tag| size.saturating_mul(value(tag)));
  image_bits / 8 > file_size / 2
}

/// The struct that holds all the info about the cameras and is able to decode a file
#[derive(Debug, Clone, Default)]
pub struct RawLoader {
  cameras: HashMap<(String, String, String), Camera>,
  #[allow(dead_code)] // TODO: remove once naked cams supported again
  naked: HashMap<usize, Camera>,
}

impl RawLoader {
  /// Creates a new raw loader using the camera information included in the library
  pub fn new() -> RawLoader {
    let toml = match CAMERAS_TOML.parse::<toml::Value>() {
      Ok(val) => val,
      Err(e) => panic!("{}", format!("Error parsing cameras.toml: {:?}", e)),
    };

    let mut cams = Vec::new();
    for camera in toml
      .get("cameras")
      .expect("cameras.toml missing 'cameras' key")
      .as_array()
      .expect("'cameras' must be an array")
    {
      // Create a list of all the camera modes including the base one
      let mut cammodes = Vec::new();
      let ct = camera.as_table().expect("each camera entry must be a table");
      cammodes.push(ct);
      if let Some(val) = ct.get("modes") {
        for mode in val.as_array().expect("'modes' must be an array") {
          cammodes.push(mode.as_table().expect("each mode entry must be a table"));
        }
      }

      // Start with the basic camera
      let mut cam = Camera::new();
      cam.update_from_toml(cammodes[0]);
      // Create a list of alias names including the base one
      let mut camnames = vec![(cam.model.clone(), cam.clean_model.clone())];
      if let Some(val) = ct.get("model_aliases") {
        for alias in val.as_array().expect("'model_aliases' must be an array") {
          camnames.push((
            alias[0].as_str().expect("model alias name must be a string").to_string().clone(),
            alias[1].as_str().expect("model alias clean_name must be a string").to_string().clone(),
          ));
        }
      }

      // For each combination of alias and mode (including the base ones) create Camera.
      // All of them share the UniqueCameraModel of the base camera, the clean
      // name of an alias is its LocalizedCameraModel.
      let base_clean_model = cam.clean_model.clone();
      for (model, clean_model) in camnames {
        for ct in cammodes.clone() {
          let mut mcam = cam.clone();
          mcam.update_from_toml(ct);
          mcam.model = model.clone();
          mcam.clean_model = clean_model.clone();
          mcam.unique_camera_model = Some(format!("{} {}", mcam.clean_make, base_clean_model));
          mcam.localized_camera_model = (clean_model != base_clean_model).then(|| format!("{} {}", mcam.clean_make, clean_model));
          cams.push(mcam);
        }
      }
    }

    let mut map = HashMap::new();
    let mut naked = HashMap::new();
    for cam in cams {
      map.insert((cam.make.clone(), cam.model.clone(), cam.mode.clone()), cam.clone());
      if cam.filesize > 0 && cam.unsupported.is_none() {
        naked.insert(cam.filesize, cam);
      }
    }

    RawLoader { cameras: map, naked }
  }

  /// Get list of cameras
  pub fn get_cameras(&self) -> &HashMap<(String, String, String), Camera> {
    &self.cameras
  }

  /// Returns a decoder for a given buffer
  ///
  /// A decoder is returned for any file in a supported format, even if the camera
  /// is not in the camera database. Metadata, thumbnails and previews can be extracted
  /// from such files, but raw_image() fails with `RawlerError::Unsupported`.
  /// Use [`Decoder::check_supported()`] to test for this upfront.
  ///
  /// TIFF files with an already rendered RGB image are no raw files. They are rejected
  /// with `RawlerError::Unsupported`, even if they have the make and model of a camera.
  pub fn get_decoder<'b>(&'b self, rawfile: &RawSource) -> Result<Box<dyn Decoder + 'b>> {
    if mrw::is_mrw(rawfile) {
      let dec = Box::new(mrw::MrwDecoder::new(rawfile, self)?);
      return Ok(dec as Box<dyn Decoder>);
    }

    if raf::is_raf(rawfile) {
      let dec = Box::new(raf::RafDecoder::new(rawfile, self)?);
      return Ok(dec as Box<dyn Decoder>);
    }

    if ari::is_ari(rawfile) {
      let dec = Box::new(ari::AriDecoder::new(rawfile, self)?);
      return Ok(dec as Box<dyn Decoder>);
    }

    if qtk::is_qtk(rawfile) {
      let dec = Box::new(qtk::QtkDecoder::new(rawfile, self)?);
      return Ok(dec as Box<dyn Decoder>);
    }

    if ciff::is_ciff(rawfile) {
      let dec = Box::new(crw::CrwDecoder::new(rawfile, self)?);
      return Ok(dec as Box<dyn Decoder>);
    }

    if jfif::is_exif(rawfile) {
      let exif = jfif::Jfif::new(rawfile)?;
      if let Some(make) = exif
        .exif_ifd()
        .and_then(|ifd| ifd.get_entry(TiffCommonTag::Make))
        .and_then(|entry| entry.value.as_string().map(|s| s.as_str().trim_end()))
      {
        match make {
          "Konica Minolta Photo Imaging, Inc." => {
            let dec = Box::new(mrw::MrwDecoder::new_jfif(rawfile, exif, self)?);
            return Ok(dec as Box<dyn Decoder>);
          }
          _ => {
            log::warn!("Unknown make for EXIF file: {}", make);
          }
        }
      }
    }

    if x3f::is_x3f(rawfile) {
      let dec = Box::new(x3f::X3fDecoder::new(rawfile, self)?);
      return Ok(dec as Box<dyn Decoder>);
    }

    match Bmff::new(&mut rawfile.reader()) {
      Ok(bmff) => {
        if bmff.compatible_brand("crx ") {
          return Ok(Box::new(cr3::Cr3Decoder::new(rawfile, bmff, self)?));
        }
      }
      Err(e) => {
        debug!("It's not a BMFF file: {:?}", e);
      }
    }

    match GenericTiffReader::new(&mut rawfile.reader(), 0, 0, None, &[]) {
      Ok(tiff) => {
        debug!("File is a TIFF file!");

        macro_rules! use_decoder {
          ($dec:ty, $buf:ident, $tiff:ident, $rawdec:ident) => {
            Ok(Box::new(<$dec>::new(rawfile, $tiff, $rawdec)?) as Box<dyn Decoder>)
          };
        }

        if tiff.has_entry(DngTag::DNGVersion) {
          return Ok(Box::new(dng::DngDecoder::new(rawfile, tiff, self)?));
        }

        if is_rendered_tiff(&tiff, rawfile.buf().len()) {
          let camera_tag = |tag: TiffCommonTag| tiff.get_entry(tag).and_then(|entry| entry.as_string().cloned()).unwrap_or_default();
          return Err(RawlerError::Unsupported {
            what: String::from("TIFF file has a rendered RGB image instead of raw data"),
            make: camera_tag(TiffCommonTag::Make),
            model: camera_tag(TiffCommonTag::Model),
            mode: String::new(),
            reason: None,
          });
        }

        // The DCS520C and DCS560C are really CR2 cameras so we just special case them here
        if let Some(model) = tiff.get_entry(TiffCommonTag::Model) {
          if matches!(model.get_string().ok().map(String::as_str), Some("DCS520C" | "DCS560C")) {
            return use_decoder!(cr2::Cr2Decoder, rawfile, tiff, self);
          }
        }

        if let Some(make) = tiff
          .get_entry(TiffCommonTag::Make)
          .and_then(|entry| entry.value.as_string().map(|s| s.as_str().trim_end()))
        {
          match make {
            "Canon" => return use_decoder!(cr2::Cr2Decoder, rawfile, tiff, self),
            "PENTAX" => return use_decoder!(pef::PefDecoder, rawfile, tiff, self),
            "PENTAX Corporation" => return use_decoder!(pef::PefDecoder, rawfile, tiff, self),
            "RICOH IMAGING COMPANY, LTD." => return use_decoder!(pef::PefDecoder, rawfile, tiff, self),
            // The GX-1S and GX-1L are Pentax cameras sold under the Samsung name
            "SAMSUNG TECHWIN" => return use_decoder!(pef::PefDecoder, rawfile, tiff, self),
            "Phase One" => return use_decoder!(iiq::IiqDecoder, rawfile, tiff, self),
            "Phase One A/S" => return use_decoder!(iiq::IiqDecoder, rawfile, tiff, self),
            "Leaf" => return use_decoder!(iiq::IiqDecoder, rawfile, tiff, self),
            "Hasselblad" => return use_decoder!(tfr::TfrDecoder, rawfile, tiff, self),
            // The Lunar is a Sony NEX-7 sold under the Hasselblad name
            "HASSELBLAD" => return use_decoder!(arw::ArwDecoder, rawfile, tiff, self),
            "SONY" => return use_decoder!(arw::ArwDecoder, rawfile, tiff, self),
            "Mamiya-OP Co.,Ltd." => return use_decoder!(mef::MefDecoder, rawfile, tiff, self),
            "OLYMPUS IMAGING CORP." => return use_decoder!(orf::OrfDecoder, rawfile, tiff, self),
            "OLYMPUS CORPORATION" => return use_decoder!(orf::OrfDecoder, rawfile, tiff, self),
            "OLYMPUS OPTICAL CO.,LTD" => return use_decoder!(orf::OrfDecoder, rawfile, tiff, self),
            "OM Digital Solutions" => return use_decoder!(orf::OrfDecoder, rawfile, tiff, self),
            "SAMSUNG" => return use_decoder!(srw::SrwDecoder, rawfile, tiff, self),
            "SEIKO EPSON CORP." => return use_decoder!(erf::ErfDecoder, rawfile, tiff, self),
            "Sinar AG" => return use_decoder!(sti::StiDecoder, rawfile, tiff, self),
            "EASTMAN KODAK COMPANY" => return use_decoder!(kdc::KdcDecoder, rawfile, tiff, self),
            "Eastman Kodak Company" => return use_decoder!(kdc::KdcDecoder, rawfile, tiff, self),
            "KODAK" => return use_decoder!(dcs::DcsDecoder, rawfile, tiff, self),
            "Kodak" => return use_decoder!(dcr::DcrDecoder, rawfile, tiff, self),
            "Panasonic" => return use_decoder!(rw2::Rw2Decoder, rawfile, tiff, self),
            "LEICA" => return use_decoder!(rw2::Rw2Decoder, rawfile, tiff, self),
            "LEICA CAMERA AG" => return use_decoder!(rw2::Rw2Decoder, rawfile, tiff, self),
            //"FUJIFILM" => return use_decoder!(raf::RafDecoder, rawfile, tiff, self),
            "NIKON" => return use_decoder!(nrw::NrwDecoder, rawfile, tiff, self),
            "Nikon" => return use_decoder!(nef::NefDecoder, rawfile, tiff, self),
            "NIKON CORPORATION" => return use_decoder!(nef::NefDecoder, rawfile, tiff, self),
            x => {
              return Err(RawlerError::Unsupported {
                what: format!("Couldn't find a decoder for make \"{}\"", x),
                make: make.to_string(),
                model: tiff
                  .get_entry(TiffCommonTag::Model)
                  .and_then(|entry| entry.as_string().cloned())
                  .unwrap_or_default(),
                mode: String::new(),
                reason: None,
              });
            }
          }
        }

        if tiff.has_entry(TiffCommonTag::Software) {
          // Last ditch effort to identify Leaf cameras without Make and Model
          if fetch_tiff_tag!(tiff, TiffCommonTag::Software).as_string() == Some(&"Camera Library".to_string()) {
            return use_decoder!(mos::MosDecoder, rawfile, tiff, self);
          }
        }
      }
      Err(e) => {
        debug!("File is not a tiff file: {:?}", e);
      }
    }

    // If all else fails see if we match by filesize to one of those CHDK style files
    let data = rawfile.as_vec()?;
    if let Some(cam) = self.naked.get(&data.len()) {
      return Ok(Box::new(nkd::NakedDecoder::new(cam.clone(), self)?));
    }

    Err(RawlerError::Unsupported {
      what: String::from("No decoder found"),
      model: "".to_string(),
      make: "".to_string(),
      mode: "".to_string(),
      reason: None,
    })
  }

  /// Camera of the database, supported or marked as unsupported
  fn known_camera_with_everything(&self, make: &str, model: &str, mode: &str) -> Option<&Camera> {
    self.cameras.get(&(make.to_string(), model.to_string(), mode.to_string()))
  }

  /// Camera of the database for the make and model of `ifd0`, supported or marked as unsupported
  fn known_camera_with_mode(&self, ifd0: &IFD, mode: &str) -> Result<Option<&Camera>> {
    let make = fetch_tiff_tag!(ifd0, TiffCommonTag::Make).get_string()?.trim();
    let model = fetch_tiff_tag!(ifd0, TiffCommonTag::Model).get_string()?.trim();
    Ok(self.known_camera_with_everything(make, model, mode))
  }

  /// Check support
  fn check_supported_with_everything<'a>(&'a self, make: &str, model: &str, mode: &str) -> Result<Camera> {
    match self.known_camera_with_everything(make, model, mode) {
      Some(cam) => match cam.unsupported {
        Some(reason) => Err(RawlerError::unsupported_camera(cam, reason)),
        None => Ok(cam.clone()),
      },
      None => Err(RawlerError::Unsupported {
        what: String::from("Unknown camera"),
        model: model.to_string(),
        make: make.to_string(),
        mode: mode.to_string(),
        reason: None,
      }),
    }
  }

  fn check_supported_with_mode(&self, ifd0: &IFD, mode: &str) -> Result<Camera> {
    let make = fetch_tiff_tag!(ifd0, TiffCommonTag::Make).get_string()?.trim();
    let model = fetch_tiff_tag!(ifd0, TiffCommonTag::Model).get_string()?.trim();
    self.check_supported_with_everything(make, model, mode)
  }

  #[allow(dead_code)]
  fn check_supported(&self, ifd0: &IFD) -> Result<Camera> {
    self.check_supported_with_mode(ifd0, "")
  }

  /// Look up a camera, unknown cameras get a generic definition that only
  /// serves metadata.
  fn lookup_camera_with_everything(&self, make: &str, model: &str, mode: &str) -> CameraLookup {
    if let Some(camera) = self.known_camera_with_everything(make, model, mode) {
      return match camera.unsupported {
        Some(reason) => CameraLookup::new_unsupported(camera.clone(), reason),
        None => CameraLookup::new_supported(camera.clone()),
      };
    }
    // If only the mode is unknown, the base camera still provides clean names
    let mut camera = self.known_camera_with_everything(make, model, "").cloned().unwrap_or_else(|| {
      let mut camera = Camera::new();
      camera.make = make.to_string();
      camera.model = model.to_string();
      camera.clean_make = make.to_string();
      camera.clean_model = model.to_string();
      camera
    });
    camera.mode = mode.to_string();
    // The reason of an unsupported base camera applies to all of its modes
    match camera.unsupported {
      Some(reason) => CameraLookup::new_unsupported(camera, reason),
      None => CameraLookup::new_unknown(camera),
    }
  }

  fn lookup_camera_with_mode(&self, ifd0: &IFD, mode: &str) -> Result<CameraLookup> {
    let make = fetch_tiff_tag!(ifd0, TiffCommonTag::Make).get_string()?.trim();
    let model = fetch_tiff_tag!(ifd0, TiffCommonTag::Model).get_string()?.trim();
    Ok(self.lookup_camera_with_everything(make, model, mode))
  }

  fn lookup_camera(&self, ifd0: &IFD) -> Result<CameraLookup> {
    self.lookup_camera_with_mode(ifd0, "")
  }

  fn decode_unsafe(&self, rawfile: &RawSource, params: &RawDecodeParams, dummy: bool) -> Result<RawImage> {
    let decoder = self.get_decoder(rawfile)?;
    validate_image_index(decoder.as_ref(), params)?;
    decoder.raw_image(rawfile, params, dummy)
  }

  /// Decodes an input into a RawImage
  pub fn decode(&self, rawfile: &RawSource, params: &RawDecodeParams, dummy: bool) -> Result<RawImage> {
    //let buffer = Buffer::new(reader)?;

    match panic::catch_unwind(AssertUnwindSafe(|| self.decode_unsafe(rawfile, params, dummy))) {
      Ok(val) => val,
      Err(_) => Err(decoder_error!("Caught a panic while decoding.{}", BUG)),
    }
  }

  /// Decodes a file into a RawImage
  pub fn decode_file(&self, path: &Path) -> Result<RawImage> {
    let rawfile = RawSource::new(path)?;
    self.decode(&rawfile, &RawDecodeParams::default(), false)
  }

  /// Decodes a file into a RawImage
  pub fn raw_image_count_file(&self, path: &Path) -> Result<usize> {
    let rawfile = RawSource::new(path).map_err(|err| RawlerError::with_io_error("raw_image_count_file()", path, err))?;
    let decoder = self.get_decoder(&rawfile)?;
    decoder.raw_image_count()
  }

  // Decodes an unwrapped input (just the image data with minimal metadata) into a RawImage
  // This is only useful for fuzzing really
  #[doc(hidden)]
  pub fn decode_unwrapped(&self, rawfile: &RawSource) -> Result<RawImageData> {
    match panic::catch_unwind(AssertUnwindSafe(|| unwrapped::decode_unwrapped(rawfile))) {
      Ok(val) => val,
      Err(_) => Err(decoder_error!("Caught a panic while decoding.{}", BUG)),
    }
  }
}

#[cfg(test)]
mod tests {
  use std::io::Cursor;

  use super::*;
  use crate::CFA;
  use crate::RawImage;
  use crate::dng::DNG_VERSION_V1_4;
  use crate::dng::writer::DngWriter;
  use crate::dng::{CompressionParams, CropMode, DngCompression, DngPhotometricConversion};
  use crate::formats::tiff::writer::{DirectoryWriter, TiffWriter};
  use crate::pixarray::PixU16;
  use crate::rawimage::{BlackLevel, CFAConfig, RawPhotometricInterpretation, WhiteLevel};
  use crate::rawsource::RawSource;

  #[test]
  fn image_bytes_of_valid_and_invalid_sizes() {
    assert_eq!(image_bytes("T", 3, 2, 12).ok(), Some(9));
    assert_eq!(image_bytes("T", 3, 1, 12).ok(), Some(5));
    assert!(image_bytes("T", 0, 2, 16).is_err());
    assert!(image_bytes("T", 2, 0, 16).is_err());
    assert!(image_bytes("T", u32::MAX as usize, u32::MAX as usize, 64).is_err());
    let err = image_bytes("XYZ", 0, 2, 16).err().map(|err| err.to_string());
    assert_eq!(err.as_deref(), Some("XYZ: invalid image size 0x2"));
  }

  #[test]
  fn orientation_from_tiff_value() {
    for value in 1..=8 {
      assert_eq!(Orientation::from_u16(value).map(|orientation| orientation.to_u16()), Some(value));
    }
    assert_eq!(Orientation::from_u16(0), None);
    assert_eq!(Orientation::from_u16(9), None);
  }

  #[test]
  fn orientation_from_degrees() {
    assert_eq!(Orientation::from_degrees(0), Some(Orientation::Normal));
    assert_eq!(Orientation::from_degrees(90), Some(Orientation::Rotate90));
    assert_eq!(Orientation::from_degrees(180), Some(Orientation::Rotate180));
    assert_eq!(Orientation::from_degrees(270), Some(Orientation::Rotate270));
    assert_eq!(Orientation::from_degrees(-90), Some(Orientation::Rotate270));
    assert_eq!(Orientation::from_degrees(450), Some(Orientation::Rotate90));
    assert_eq!(Orientation::from_degrees(45), None);
  }

  /// Builds a minimal single-image DNG in memory, so these tests need no
  /// sample files and run without the `rawdb` feature.
  fn single_image_dng() -> std::result::Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut camera = Camera::new();
    camera.cfa = CFA::new("RGGB");
    camera.clean_make = "DNGLab".into();
    camera.clean_model = "Synthetic".into();

    let pixels: Vec<u16> = (0..16 * 16).map(|i| (i % 4096) as u16).collect();
    let image = PixU16::new_with(pixels, 16, 16);
    let photometric = RawPhotometricInterpretation::Cfa(CFAConfig::new_from_camera(&camera));
    let rawimage = RawImage::new(
      camera,
      image,
      1,
      [1.0, 1.0, 1.0, f32::NAN],
      photometric,
      Some(BlackLevel::new(&[0_u32, 0, 0, 0], 2, 2, 1)),
      Some(WhiteLevel::new_bits(12, 1)),
      false,
    );

    let mut buf = Cursor::new(Vec::new());
    let mut dng = DngWriter::new(&mut buf, DNG_VERSION_V1_4)?;
    dng.load_base_tags(&rawimage)?;
    let mut frame = dng.subframe(0);
    frame.raw_image(
      &rawimage,
      CropMode::None,
      DngCompression::Uncompressed,
      DngPhotometricConversion::Original,
      &CompressionParams::default(),
    )?;
    frame.finalize()?;
    dng.close()?;
    Ok(buf.into_inner())
  }

  #[test]
  fn validate_image_index_accepts_zero() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let source = RawSource::new_from_slice(&single_image_dng()?);
    let decoder = crate::get_decoder(&source)?;

    assert_eq!(decoder.raw_image_count()?, 1);
    validate_image_index(
      decoder.as_ref(),
      &RawDecodeParams {
        image_index: 0,
        ..Default::default()
      },
    )?;
    Ok(())
  }

  #[test]
  fn validate_image_index_rejects_out_of_range() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let source = RawSource::new_from_slice(&single_image_dng()?);
    let decoder = crate::get_decoder(&source)?;

    for index in [1, 5, usize::MAX] {
      let err = validate_image_index(
        decoder.as_ref(),
        &RawDecodeParams {
          image_index: index,
          ..Default::default()
        },
      )
      .expect_err("an out-of-range index must be rejected");
      assert!(err.to_string().contains("out of range"), "unexpected error for index {}: {}", index, err);
    }
    Ok(())
  }

  /// The guard has to hold through the public entry point, which is what
  /// `dnglab convert --image-index` and the C API both go through. Before it
  /// existed, asking a single-image file for image 5 quietly returned image 0,
  /// because every decoder except CR3 ignores `image_index` outright.
  #[test]
  fn decode_rejects_out_of_range_index() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let source = RawSource::new_from_slice(&single_image_dng()?);

    let image = crate::decode(
      &source,
      &RawDecodeParams {
        image_index: 0,
        ..Default::default()
      },
    )?;
    assert_eq!((image.width, image.height), (16, 16));

    let err = crate::decode(
      &source,
      &RawDecodeParams {
        image_index: 1,
        ..Default::default()
      },
    )
    .expect_err("image index 1 must be rejected");
    assert!(err.to_string().contains("out of range"), "unexpected error: {}", err);
    Ok(())
  }

  fn assert_unsupported<T: std::fmt::Debug>(result: Result<T>, make: &str, model: &str, mode: &str) {
    match result {
      Err(RawlerError::Unsupported {
        make: err_make,
        model: err_model,
        mode: err_mode,
        ..
      }) => assert_eq!((err_make.as_str(), err_model.as_str(), err_mode.as_str()), (make, model, mode)),
      other => panic!("expected RawlerError::Unsupported, got {:?}", other),
    }
  }

  #[test]
  fn lookup_known_camera_is_supported() -> Result<()> {
    let camera = crate::global_loader().lookup_camera_with_everything("NIKON CORPORATION", "NIKON 1 AW1", "12bit");
    assert_eq!(camera.supported()?.clean_model, "1 AW1");
    Ok(())
  }

  #[test]
  fn lookup_unknown_mode_keeps_clean_names() {
    let camera = crate::global_loader().lookup_camera_with_everything("NIKON CORPORATION", "NIKON 1 AW1", "99bit");
    assert_unsupported(camera.supported(), "NIKON CORPORATION", "NIKON 1 AW1", "99bit");
    assert_eq!(
      (camera.metadata().clean_make.as_str(), camera.metadata().clean_model.as_str()),
      ("Nikon", "1 AW1")
    );
  }

  #[test]
  fn lookup_unknown_camera_uses_file_names() {
    let camera = crate::global_loader().lookup_camera_with_everything("NIKON CORPORATION", "NIKON Z 99", "14bit");
    assert_unsupported(camera.supported(), "NIKON CORPORATION", "NIKON Z 99", "14bit");
    assert_eq!(
      (camera.metadata().clean_make.as_str(), camera.metadata().clean_model.as_str()),
      ("NIKON CORPORATION", "NIKON Z 99")
    );
  }

  /// Builds a 16x16 pixel RGB TIFF file with makernotes in memory. `edit` changes
  /// the tags of IFD0, `extra` is the number of bytes appended to the file.
  fn rgb_tiff(make: &str, model: &str, extra: usize, edit: impl FnOnce(&mut DirectoryWriter)) -> std::result::Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut buf = Cursor::new(Vec::new());
    let mut tiff = TiffWriter::new(&mut buf)?;
    let pixels = [0x80_u8; 16 * 16 * 3];
    let offset = tiff.write_data(&pixels)?;

    // A makernote IFD with a single entry, some decoders need one
    let makernote: Vec<u8> = [1_u16, 1, 3, 1, 0, 0, 0, 0, 0].into_iter().flat_map(u16::to_ne_bytes).collect();
    let mut exif = tiff.new_directory();
    exif.add_tag_undefined(ExifTag::MakerNotes, makernote);
    let exif = exif.build(&mut tiff)?;

    let mut root = tiff.new_directory();
    root.add_tag(TiffCommonTag::ImageWidth, 16_u32);
    root.add_tag(TiffCommonTag::ImageLength, 16_u32);
    root.add_tag(TiffCommonTag::BitsPerSample, [8_u16; 3]);
    root.add_tag(TiffCommonTag::Compression, CompressionMethod::None);
    root.add_tag(TiffCommonTag::PhotometricInt, PhotometricInterpretation::RGB);
    root.add_tag(TiffCommonTag::Make, make);
    root.add_tag(TiffCommonTag::Model, model);
    root.add_tag(TiffCommonTag::StripOffsets, offset);
    root.add_tag(TiffCommonTag::SamplesPerPixel, 3_u16);
    root.add_tag(TiffCommonTag::RowsPerStrip, 16_u32);
    root.add_tag(TiffCommonTag::StripByteCounts, pixels.len() as u32);
    root.add_tag(TiffCommonTag::ExifIFDPointer, exif);
    edit(&mut root);
    tiff.build(root)?;

    let mut file = buf.into_inner();
    file.resize(file.len() + extra, 0);
    Ok(file)
  }

  #[test]
  fn rendered_tiff_of_a_camera_has_no_decoder() -> std::result::Result<(), Box<dyn std::error::Error>> {
    for (make, model) in [
      ("Canon", "Canon EOS 6D"),
      ("Hasselblad", "X2D 100C"),
      ("NIKON CORPORATION", "NIKON Z 9"),
      ("OLYMPUS CORPORATION", "E-M1MarkII"),
      ("PENTAX", "PENTAX K-1"),
      ("SONY", "ILCE-7M4"),
    ] {
      let source = RawSource::new_from_slice(&rgb_tiff(make, model, 0, |_| ())?);
      assert_unsupported(crate::get_decoder(&source).map(|_| ()), make, model, "");
      let source = RawSource::new_from_slice(&rgb_tiff(make, model, 0, |root| {
        root.add_tag(TiffCommonTag::NewSubFileType, 0_u32);
        root.add_tag(TiffCommonTag::PhotometricInt, PhotometricInterpretation::YCbCr);
      })?);
      assert_unsupported(crate::get_decoder(&source).map(|_| ()), make, model, "");
    }
    Ok(())
  }

  /// Raw files with an RGB preview in IFD0 still get the decoder of the camera
  #[test]
  fn raw_file_with_rgb_preview_has_a_decoder() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let assert_decoder = |extra: usize, edit: fn(&mut DirectoryWriter)| -> std::result::Result<(), Box<dyn std::error::Error>> {
      let source = RawSource::new_from_slice(&rgb_tiff("Hasselblad", "X2D 100C", extra, edit)?);
      assert_eq!(crate::get_decoder(&source)?.format_hint(), FormatHint::TFR);
      Ok(())
    };
    // Marked as reduced image
    assert_decoder(0, |root| root.add_tag(TiffCommonTag::NewSubFileType, 1_u32))?;
    // Preview of a CR2
    assert_decoder(0, |root| root.add_tag(TiffCommonTag::Compression, CompressionMethod::OldJPEG))?;
    // CFA data
    assert_decoder(0, |root| root.add_tag(TiffCommonTag::CFAPattern, [0_u8, 1, 1, 2]))?;
    // Most of the file is not described by the IFDs
    assert_decoder(16 * 16 * 3 * 4, |_| ())
  }

  /// Builds a minimal MEF file in memory for a Mamiya camera that is not
  /// in the camera database.
  fn unknown_camera_mef() -> std::result::Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut buf = Cursor::new(Vec::new());
    let tiff = crate::formats::tiff::writer::TiffWriter::new(&mut buf)?;
    let mut root = tiff.new_directory();
    root.add_tag(TiffCommonTag::Make, "Mamiya-OP Co.,Ltd.");
    root.add_tag(TiffCommonTag::Model, "MAMIYA ZD2");
    tiff.build(root)?;
    Ok(buf.into_inner())
  }

  #[test]
  fn unknown_camera_provides_metadata_only() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let source = RawSource::new_from_slice(&unknown_camera_mef()?);
    let decoder = crate::get_decoder(&source)?;

    let metadata = decoder.raw_metadata(&source, &RawDecodeParams::default())?;
    assert_eq!((metadata.make.as_str(), metadata.model.as_str()), ("Mamiya-OP Co.,Ltd.", "MAMIYA ZD2"));

    assert_unsupported(decoder.check_supported(), "Mamiya-OP Co.,Ltd.", "MAMIYA ZD2", "");
    assert_unsupported(
      decoder.raw_image(&source, &RawDecodeParams::default(), false),
      "Mamiya-OP Co.,Ltd.",
      "MAMIYA ZD2",
      "",
    );
    assert_unsupported(crate::decode(&source, &RawDecodeParams::default()), "Mamiya-OP Co.,Ltd.", "MAMIYA ZD2", "");
    Ok(())
  }

  #[test]
  fn capture_time_with_time_zones() -> Result<()> {
    let metadata = |offset: Option<&str>, timezone: Option<Vec<i16>>| RawMetadata {
      exif: Exif {
        date_time_original: Some("2024:02:29 19:08:33".into()),
        offset_time_original: offset.map(String::from),
        timezone_offset: timezone,
        ..Default::default()
      },
      ..Default::default()
    };
    let time = |rfc3339: &str| Some(SystemTime::from(chrono::DateTime::parse_from_rfc3339(rfc3339).expect("time")));
    assert_eq!(metadata(Some("+02:00"), None).capture_time()?, time("2024-02-29T19:08:33+02:00"));
    // The first TimeZoneOffset belongs to DateTimeOriginal
    assert_eq!(metadata(None, Some(vec![-5, 3])).capture_time()?, time("2024-02-29T19:08:33-05:00"));
    // Without a time zone, the local time zone applies
    let date = NaiveDateTime::parse_from_str("2024:02:29 19:08:33", "%Y:%m:%d %H:%M:%S").expect("date");
    let local = chrono::Local.from_local_datetime(&date).earliest().map(SystemTime::from);
    assert_eq!(metadata(None, None).capture_time()?, local);
    assert_eq!(RawMetadata::default().capture_time()?, None);
    Ok(())
  }
}
