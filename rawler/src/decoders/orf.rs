use std::cmp;
use std::io::Read;
use std::io::Seek;

use image::DynamicImage;

use crate::RawImage;
use crate::RawLoader;
use crate::RawlerError;
use crate::Result;
use crate::alloc_image_ok;
use crate::analyze::FormatDump;
use crate::bits::Endian;
use crate::buffer::PaddedBuf;
use crate::decompressors::packed::*;
use crate::exif::Exif;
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
use crate::pumps::BitPump;
use crate::pumps::BitPumpMSB;
use crate::rawimage::CFAConfig;
use crate::rawimage::RawPhotometricInterpretation;
use crate::rawsource::RawSource;
use crate::safeint::SafeInt;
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
use super::WellKnownIFD;
use super::image_bytes;
use super::makernotes;
use super::tiff_ifd;
use std::sync::Arc;

const MFT_MOUNT: &str = "MFT-mount";

#[derive(Debug, Clone)]
pub struct OrfDecoder<'a> {
  #[allow(unused)]
  rawloader: &'a RawLoader,
  tiff: GenericTiffReader,
  camera: CameraLookup,
  makernote: IFD,
  camera_settings: Option<IFD>,
}

pub fn parse_makernote<R: Read + Seek>(reader: &mut R, exif_ifd: &IFD) -> Result<Option<IFD>> {
  if let Some(exif) = exif_ifd.get_entry(ExifTag::MakerNotes) {
    let offset = exif.offset().ok_or_else(|| RawlerError::decoder_failed("MakerNote entry has no offset"))? as u32;
    log::debug!("Makernote offset: {}", offset);
    match &exif.value {
      Value::Undefined(data) => {
        let mut off: u32 = 0;
        // Olympus starts the makernote with their own name, sometimes truncated
        if data.starts_with(b"OLYMP") {
          off += 8;
          if data.starts_with(b"OLYMPUS") {
            off += 4;
          }
        }
        // OM Digital Solutions put their name in front of the TIFF structure, too
        if data.starts_with(b"OM SYSTEM") {
          off += 16;
          if data.get(12..14) != Some(&b"II"[..]) {
            return Err(decoder_error!("ORF: OM SYSTEM makernote is not little-endian"));
          }
        }
        let endian = exif_ifd.endian;
        //assert!(data[off..off + 2] == b"II"[..] || data[off..off + 2] == b"MM"[..], "ORF: must contain endian marker in makernote IFD");
        //let endian = if data[off..off + 2] == b"II"[..] { Endian::Little } else { Endian::Big };
        //off += 4;

        let start = offset
          .checked_add(off)
          .ok_or_else(|| decoder_error!("ORF: makernote offset {} is out of range", offset))?;
        let mut mainifd = IFD::new(reader, start, exif_ifd.base, exif_ifd.corr, endian, &[0x3000])?;

        // Parse the Olympus Equipment section if it exists
        if let Some(entry) = mainifd.get_entry_raw_with_len(OrfMakernotes::EquipmentIFD, reader, 4)? {
          // The entry is of type UNDEFINED and count = 1. This tag contains a single 32 bit
          // offset to the IFD.
          let ioff = entry.get_force_u32(0);
          log::debug!("Found EquipmentIFD at offset: {}", ioff);
          // The IFD start at offset+ioff, but all offsets inside the IFD a relative to the main makernote IFD offset.
          // So we use the main IFD as base offset, but start parsing IFD at ioff.
          let ifd = IFD::new(reader, ioff, offset, 0, endian, &[])?;
          mainifd.sub.insert(OrfMakernotes::EquipmentIFD.into(), vec![ifd]);
        }

        // For Olympus or OM-System models
        if off == 12 || off == 16 {
          // Parse the Olympus ImgProc section if it exists
          let ioff = if let Some(entry) = mainifd.get_entry_raw_with_len(OrfMakernotes::ImageProcessingIFD, reader, 4)? {
            // The entry is of type UNDEFINED and count = 1. This tag contains a single 32 bit
            // offset to the IFD.
            entry.get_force_u32(0)
          } else {
            0
          };
          if ioff != 0 {
            log::debug!("Found ImageIFD at offset: {}", ioff);
            // The IFD start at offset+ioff, but all offsets inside the IFD a relative to the main makernote IFD offset.
            // So we use the main IFD as base offset, but start parsing IFD at ioff.
            let iprocifd = IFD::new(reader, ioff, offset, 0, endian, &[])?;
            mainifd.sub.insert(OrfMakernotes::ImageProcessingIFD.into(), vec![iprocifd]);
          } else {
            log::debug!("ORF ImageIFD not found");
          }

          // Parse the Olympus CameraSettings section if it exists, it holds the preview JPEG.
          // It is optional: a broken one must not fail the decode.
          if let Some(csifd) = parse_camera_settings(reader, &mainifd, offset, endian) {
            mainifd.sub.insert(OrfMakernotes::CameraSettingsIFD.into(), vec![csifd]);
          }

          // The thumbnail JPEG is stored outside the main IFD, relative to the makernote offset, too.
          // The main IFD reads it relative to the TIFF base, so read it again from the right place.
          // If that fails, the entry is dropped rather than failing the decode.
          let reread = mainifd
            .get_entry(OrfMakernotes::ThumbnailImage)
            .map(|entry| reread_thumbnail(reader, entry, offset));
          if let Some(reread) = reread {
            match reread {
              Ok(entry) => {
                mainifd.entries.insert(entry.tag, entry);
              }
              Err(err) => {
                log::warn!("ORF: dropping unreadable makernote thumbnail: {}", err);
                mainifd.entries.remove(&u16::from(OrfMakernotes::ThumbnailImage));
              }
            }
          }
        }
        Ok(Some(mainifd))
      }
      _ => Err(RawlerError::decoder_failed("EXIF makernote has unknown type".to_string())),
    }
  } else {
    Ok(None)
  }
}

/// The CameraSettings sub IFD, its offsets relative to the makernote at `offset`.
/// `None` (with a warning) when it is missing or unreadable.
fn parse_camera_settings<R: Read + Seek>(reader: &mut R, mainifd: &IFD, offset: u32, endian: Endian) -> Option<IFD> {
  let entry = match mainifd.get_entry_raw_with_len(OrfMakernotes::CameraSettingsIFD, reader, 4) {
    Ok(Some(entry)) => entry,
    Ok(None) => return None,
    Err(err) => {
      log::warn!("ORF: unreadable CameraSettingsIFD entry: {}", err);
      return None;
    }
  };
  let ioff = entry.get_force_u32(0);
  log::debug!("Found CameraSettingsIFD at offset: {}", ioff);
  if offset.checked_add(ioff).is_none() {
    log::warn!("ORF: CameraSettingsIFD offset {} is out of range", ioff);
    return None;
  }
  // Same as the other sections, offsets inside are relative to the main makernote IFD offset.
  match IFD::new(reader, ioff, offset, 0, endian, &[]) {
    Ok(ifd) => Some(ifd),
    Err(err) => {
      log::warn!("ORF: unreadable CameraSettingsIFD: {}", err);
      None
    }
  }
}

/// The makernote thumbnail entry, its data read again relative to the makernote at `offset`.
fn reread_thumbnail<R: Read + Seek>(reader: &mut R, entry: &Entry, offset: u32) -> std::io::Result<Entry> {
  let (Value::Undefined(data), Some(toff)) = (&entry.value, entry.offset()) else {
    return Err(std::io::Error::other("not an UNDEFINED entry with an offset"));
  };
  // Data of up to 4 bytes is stored inline in the entry, there is nothing to re-read.
  if data.len() <= 4 {
    return Err(std::io::Error::other("inline data is no thumbnail"));
  }
  let mut thumb = vec![0; data.len()];
  reader.seek(std::io::SeekFrom::Start(offset as u64 + toff as u64))?;
  reader.read_exact(&mut thumb)?;
  Ok(Entry {
    tag: entry.tag,
    value: Value::Undefined(thumb),
    embedded: entry.embedded,
  })
}

impl<'a> OrfDecoder<'a> {
  pub fn new(file: &RawSource, tiff: GenericTiffReader, rawloader: &'a RawLoader) -> Result<OrfDecoder<'a>> {
    let camera = rawloader.lookup_camera(tiff.root_ifd())?;

    let mut makernote = if let Some(exif) = tiff.find_first_ifd_with_tag(ExifTag::MakerNotes) {
      parse_makernote(&mut file.reader(), exif)?
    } else {
      log::warn!("ORF makernote not found");
      None
    }
    .ok_or_else(|| RawlerError::decoder_failed("File has not makernotes"))?;

    //makernote.dump::<ExifTag>(0).iter().for_each(|line| eprintln!("DUMP: {}", line));

    // CameraSettings reuses tag numbers of ImageProcessing (0x0100, 0x0600), so it must
    // not be among the sub IFDs that find_ifds_with_tag() searches for those.
    let camera_settings = makernote.sub.remove(&OrfMakernotes::CameraSettingsIFD.into()).and_then(|mut ifds| ifds.pop());

    Ok(OrfDecoder {
      tiff,
      rawloader,
      camera,
      makernote,
      camera_settings,
    })
  }

  /// The makernote with the CameraSettings IFD, as stored in the file
  fn full_makernote(&self) -> IFD {
    let mut makernote = self.makernote.clone();
    if let Some(camera_settings) = &self.camera_settings {
      makernote.sub.insert(OrfMakernotes::CameraSettingsIFD.into(), vec![camera_settings.clone()]);
    }
    makernote
  }
}

impl<'a> Decoder for OrfDecoder<'a> {
  fn raw_image(&self, file: &RawSource, _params: &RawDecodeParams, dummy: bool) -> Result<RawImage> {
    let base_camera = self.camera.supported()?;
    let raw = self.get_raw_ifd()?;
    let width = fetch_tiff_tag!(raw, TiffCommonTag::ImageWidth).force_usize(0);
    let height = fetch_tiff_tag!(raw, TiffCommonTag::ImageLength).force_usize(0);
    let offset = fetch_tiff_tag!(raw, TiffCommonTag::StripOffsets).force_usize(0);
    let counts = fetch_tiff_tag!(raw, TiffCommonTag::StripByteCounts);
    let bps = match self.get_bits_per_pixel()? {
      Some(bps) if [10, 12, 14].contains(&bps) => bps,
      Some(bps) => {
        log::warn!("Unsupported bps: {}", bps);
        bps
      }
      None => {
        log::debug!("No bps found, fallback to 12");
        12
      }
    } as usize;

    // The decoders below store 16 bits per pixel
    image_bytes("ORF", width, height, 16)?;
    let mut size: usize = 0;
    for i in 0..counts.count() {
      size = size.saturating_add(counts.force_u32(i as usize) as usize);
    }

    let camera = if width >= base_camera.highres_width {
      self.rawloader.check_supported_with_mode(self.tiff.root_ifd(), "highres")?
    } else {
      base_camera.clone()
    };

    log::debug!(
      "ORF raw image size: {}, dim: {}x{}, total mp: {}, strip counts: {}",
      size,
      width,
      height,
      width * height,
      counts.count()
    );

    // These conditions are sorted in descending order.
    // All ORF files comes with no hints about the used compression.
    // But we need to differentiate between 12be-interlaced and
    // 12be-msb32 because they are in the same size range.
    let image = if size >= width * height * 2 {
      let src = file.subview(offset as u64, size as u64)?;
      if self.tiff.little_endian() {
        log::debug!("ORF: decompress_12le_unpacked_left_aligned");
        decompress_12le_unpacked_left_aligned(src, width, height, dummy).map_err(RawlerError::decoder_failed)?
      } else {
        log::debug!("ORF: decompress_12be_unpacked_left_aligned");
        decompress_12be_unpacked_left_aligned(src, width, height, dummy).map_err(RawlerError::decoder_failed)?
      }
    } else if size >= width * height / 10 * 16 {
      log::debug!("ORF: decompress_12le_wcontrol");
      let src = file.subview(offset as u64, size as u64)?;
      decompress_12le_wcontrol(src, width, height, dummy).map_err(RawlerError::decoder_failed)?
    } else if size >= width * height * 12 / 8 {
      if base_camera.find_hint("interlaced") {
        log::debug!("ORF: decompress_12be_interlaced");
        // If interlaced, there is a gap between the strips.
        // To prevent reassembly of strips, we calculate the gap
        // and increase the src buffer.
        let gap = {
          let half = (height + 1) >> 1;
          // Second field is 2048 byte aligned
          let second_field_offset = (((half * width * 3 / 2) >> 11) + 1) << 11;
          let second_field_offset_unaligned = half * width * 3 / 2;
          second_field_offset - second_field_offset_unaligned
        };
        let src = file.subview(offset as u64, (size + gap) as u64)?;
        decompress_12be_interlaced(src, width, height, dummy).map_err(RawlerError::decoder_failed)?
      } else {
        log::debug!("ORF: decompress_12be_msb32");
        let src = file.subview(offset as u64, size as u64)?;
        decompress_12be_msb32(src, width, height, dummy).map_err(RawlerError::decoder_failed)?
      }
    } else {
      log::debug!("ORF: fallback to decode_compressed");
      let src = file.subview_padded(offset as u64, size as u64)?;
      OrfDecoder::decode_compressed(&src, width, height, bps, dummy)?
    };

    let cpp = 1;
    let blacklevel = self.get_blacklevel(base_camera, bps)?;
    let whitelevel = None;
    let photometric = RawPhotometricInterpretation::Cfa(CFAConfig::new_from_camera(&camera));
    let mut img = RawImage::new(camera, image, cpp, normalize_wb(self.get_wb()?), photometric, blacklevel, whitelevel, dummy);
    img.orientation = Orientation::from_tiff(self.tiff.root_ifd());
    if let Some(crop) = self.get_crop()? {
      img.crop_area = Some(crop);
    }
    if bps == 14 {
      // Blacklevel is already corrected, only required for whitelevel.
      // Encoded for 12 bps, whitelevel must be multiplied by 4.
      img.whitelevel.0.iter_mut().for_each(|level| *level <<= 2);
    }

    Ok(img)
  }

  fn check_supported(&self) -> Result<()> {
    self.camera.supported().map(|_| ())
  }

  fn format_dump(&self) -> FormatDump {
    todo!()
  }

  fn raw_metadata(&self, _file: &RawSource, __params: &RawDecodeParams) -> Result<RawMetadata> {
    let exif = Exif::new(self.tiff.root_ifd())?;
    let mdata = RawMetadata::new_with_lens(self.camera.metadata(), exif, self.get_lens_description()?.cloned());
    Ok(mdata)
  }

  fn thumbnail_image(&self, _file: &RawSource, params: &RawDecodeParams) -> Result<Option<DynamicImage>> {
    if params.image_index != 0 {
      return Ok(None);
    }
    match self.makernote.get_entry(OrfMakernotes::ThumbnailImage).map(|entry| &entry.value) {
      Some(Value::Undefined(jpeg_buf)) => {
        let img = image::load_from_memory_with_format(jpeg_buf, image::ImageFormat::Jpeg).map_err(|err| decoder_error!("Failed to read JPEG: {:?}", err))?;
        Ok(Some(img))
      }
      _ => Ok(None),
    }
  }

  fn preview_image(&self, file: &RawSource, params: &RawDecodeParams) -> Result<Option<DynamicImage>> {
    if params.image_index != 0 {
      return Ok(None);
    }
    match self.read_preview_jpeg(file)? {
      Some(jpeg_buf) => {
        let img = image::load_from_memory_with_format(jpeg_buf, image::ImageFormat::Jpeg).map_err(|err| decoder_error!("Failed to read JPEG: {:?}", err))?;
        Ok(Some(img))
      }
      None => Ok(None),
    }
  }

  fn ifd(&self, _file: &RawSource, _params: &RawDecodeParams, wk_ifd: WellKnownIFD) -> Result<Option<Arc<IFD>>> {
    Ok(match wk_ifd {
      WellKnownIFD::Root | WellKnownIFD::Exif | WellKnownIFD::ExifGps => tiff_ifd(self.tiff.root_ifd(), wk_ifd),
      WellKnownIFD::Raw => Some(Arc::new(self.get_raw_ifd()?.clone())),
      WellKnownIFD::Makernote => Some(Arc::new(self.full_makernote())),
      WellKnownIFD::VirtualMakernotes => makernotes::from_exif(
        self.format_hint(),
        self.tiff.find_first_ifd_with_tag(ExifTag::MakerNotes),
        Some(&self.full_makernote()),
      )
      .map(Arc::new),
      _ => None,
    })
  }

  fn format_hint(&self) -> FormatHint {
    FormatHint::ORF
  }
}

impl<'a> OrfDecoder<'a> {
  /// The IFD with the raw image data
  fn get_raw_ifd(&self) -> Result<&IFD> {
    self
      .tiff
      .find_first_ifd_with_tag(TiffCommonTag::StripOffsets)
      .ok_or_else(|| decoder_error!("Failed to find a IFD with StripOffsets tag"))
  }

  /* This is probably the slowest decoder of them all.
   * I cannot see any way to effectively speed up the prediction
   * phase, which is by far the slowest part of this algorithm.
   * Also there is no way to multithread this code, since prediction
   * is based on the output of all previous pixel (bar the first four)
   */

  pub fn decode_compressed(buf: &PaddedBuf, width: usize, height: usize, bps: usize, dummy: bool) -> Result<PixU16> {
    let mut out = alloc_image_ok!(width, height, dummy);

    /* Build a table to quickly look up "high" value */
    let mut bittable: [u8; 4096] = [0; 4096];
    for i in 0..4096 {
      let mut b = 12;
      for high in 0..12 {
        if ((i >> (11 - high)) & 1) != 0 {
          b = high;
          break;
        }
      }
      bittable[i] = b;
    }

    let mut left = [SafeInt::new(0_i32); 2];
    let mut nw = [SafeInt::new(0_i32); 2];
    let skip = if bps == 14 { 8 } else { 7 };
    let mut pump = BitPumpMSB::new(&buf[skip..]);

    for row in 0..height {
      let mut acarry: [[i32; 3]; 2] = [[0; 3]; 2];

      for c in 0..width / 2 {
        let col: usize = c * 2;
        for s in 0..2 {
          // Run twice for odd and even pixels
          let i = if acarry[s][2] < 3 { 2 } else { 0 };
          let mut nbits = 2 + i;
          while ((acarry[s][0] >> (nbits + i)) & 0xffff) > 0 {
            nbits += 1
          }
          nbits = cmp::min(nbits, 16);
          let b = pump.peek_ibits(15)?;

          let sign: i32 = -(b >> 14);
          let low: i32 = (b >> 12) & 3;
          let mut high: i32 = bittable[(b & 4095) as usize] as i32;

          // Skip bytes used above or read bits
          if high == 12 {
            pump.consume_bits(15);
            high = pump.get_ibits(16 - nbits)? >> 1;
          } else {
            pump.consume_bits((high + 4) as u32);
          }

          acarry[s][0] = ((high << nbits) | pump.get_ibits(nbits)?) as i32;
          // Crafted data overflows the differences and predictions, they wrap
          // around like the int of dcraw in release builds, only the low 16
          // bits are stored
          let diff = SafeInt::new(acarry[s][0] ^ sign) + acarry[s][1];
          acarry[s][1] = ((diff * 3 + acarry[s][1]) >> 5).get();
          acarry[s][2] = if acarry[s][0] > 16 { 0 } else { acarry[s][2] + 1 };

          if row < 2 || col < 2 {
            // We're in a border, special care is needed
            let pred = if row < 2 && col < 2 {
              // We're in the top left corner
              SafeInt::new(0)
            } else if row < 2 {
              // We're going along the top border
              left[s]
            } else {
              // col < 2, we're at the start of a line
              nw[s] = SafeInt::new(out[(row - 2) * width + (col + s)] as i32);
              nw[s]
            };
            left[s] = pred + ((diff << 2) | low);
          } else {
            let up = SafeInt::new(out[(row - 2) * width + (col + s)] as i32);
            let pred = predict(left[s], up, nw[s]);
            left[s] = pred + ((diff << 2) | low);
            nw[s] = up;
          }
          // dcraw reports pixels with more bits than the samples as data error
          out[row * width + (col + s)] = left[s].cast::<u16>().assert_bits(bps as u32).get();
        }
      }
    }
    Ok(out)
  }

  /// The preview JPEG from the CameraSettings section, its start relative to the makernote
  fn read_preview_jpeg<'b>(&self, file: &'b RawSource) -> Result<Option<&'b [u8]>> {
    let Some(ifd) = &self.camera_settings else {
      return Ok(None);
    };
    let valid = ifd.get_entry(OrfCameraSettings::PreviewImageValid).map(|entry| entry.force_u32(0));
    let start = ifd.get_entry(OrfCameraSettings::PreviewImageStart).map(|entry| entry.force_u32(0));
    let len = ifd.get_entry(OrfCameraSettings::PreviewImageLength).map(|entry| entry.force_u32(0));
    match (valid, start, len) {
      (Some(1), Some(start), Some(len)) if start > 0 && len > 0 => {
        let jpeg_off = ifd.base as u64 + start as u64;
        log::debug!("ORF preview JPEG off: {}, len: {}", jpeg_off, len);
        match file.subview(jpeg_off, len as u64) {
          Ok(buf) => Ok(Some(buf)),
          Err(err) => {
            log::warn!("ORF: preview JPEG at {}, len {} is out of the file: {}", jpeg_off, len, err);
            Ok(None)
          }
        }
      }
      _ => Ok(None),
    }
  }

  fn get_blacklevel(&self, camera: &Camera, bps: usize) -> Result<Option<BlackLevel>> {
    let ifd = self.makernote.find_ifds_with_tag(OrfImageProcessing::OrfBlackLevels);
    let blacks = match ifd.first() {
      Some(ifd) => ifd.get_entry(OrfImageProcessing::OrfBlackLevels),
      None => self.makernote.get_entry(OrfMakernotes::OlympusBlackLevels),
    };
    let Some(blacks) = blacks else {
      log::info!("ORF: Couldn't find a black level tag, unable to read blacklevel");
      return Ok(None);
    };
    let mut levels = [blacks.force_u16(0), blacks.force_u16(1), blacks.force_u16(2), blacks.force_u16(3)];
    if bps == 14 || bps == 10 {
      // Blacklevel is encoded for 12 bits with 14 valid bits, and for 10 bits with
      // 10 valid bits in 12 bit values
      levels.iter_mut().for_each(|level| *level <<= 2);
    }
    Ok(Some(BlackLevel::new(&levels, camera.cfa.width, camera.cfa.height, 1)))
  }

  fn get_bits_per_pixel(&self) -> Result<Option<u16>> {
    let ifd = self.makernote.find_ifds_with_tag(OrfImageProcessing::ValidBits);
    let bits = match ifd.first() {
      Some(ifd) => ifd.get_entry(OrfImageProcessing::ValidBits),
      None => self.makernote.get_entry(OrfMakernotes::OlympusValidBits),
    };
    Ok(bits.map(|bits| bits.force_u16(0)))
  }

  fn get_crop(&self) -> Result<Option<Rect>> {
    let ifd = self.makernote.find_ifds_with_tag(OrfImageProcessing::CropLeft);
    if ifd.is_empty() {
      return Ok(None);
    }
    let crop_left = fetch_tiff_tag!(ifd[0], OrfImageProcessing::CropLeft).force_usize(0);
    let crop_top = fetch_tiff_tag!(ifd[0], OrfImageProcessing::CropTop).force_usize(0);
    let crop_width = fetch_tiff_tag!(ifd[0], OrfImageProcessing::CropWidth).force_usize(0);
    let crop_height = fetch_tiff_tag!(ifd[0], OrfImageProcessing::CropHeight).force_usize(0);
    Ok(Some(Rect::new(Point::new(crop_left, crop_top), Dim2::new(crop_width, crop_height))))
  }

  /// Get lens description by analyzing TIFF tags and makernotes
  fn get_lens_description(&self) -> Result<Option<&'static LensDescription>> {
    if let Some(ifd) = self.makernote.get_sub_ifd(OrfMakernotes::EquipmentIFD) {
      match ifd.get_entry(OrfEquipmentTags::LensType) {
        Some(Entry {
          value: Value::Byte(settings), ..
        }) if settings.len() >= 4 => {
          log::debug!("Lens type tag: {:?}", settings);
          let make_id = settings[0];
          let model_id = settings[2];
          let submodel_id = settings[3];
          let composite_id = format!("{:02X} {:02X} {:02X}", make_id, model_id, submodel_id);
          log::debug!("ORF lens composite ID: {}", composite_id);
          let resolver = LensResolver::new()
            .with_olympus_id(Some(composite_id))
            .with_camera(self.camera.metadata())
            .with_focal_len(self.get_focal_len()?)
            .with_mounts(&[MFT_MOUNT.into()]);
          return Ok(resolver.resolve());
        }
        _ => {
          log::warn!("Camera settings in makernote not found, no lens data available");
        }
      }
    }
    log::warn!("No lens data found");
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

  fn get_wb(&self) -> Result<[f32; 4]> {
    let redmul = self.makernote.get_entry(OrfMakernotes::OlympusRedMul);
    let bluemul = self.makernote.get_entry(OrfMakernotes::OlympusBlueMul);
    match (redmul, bluemul) {
      (Some(redmul), Some(bluemul)) => Ok([redmul.force_u32(0) as f32, 256.0, 256.0, bluemul.force_u32(0) as f32]),
      _ => {
        let ifd = self.makernote.find_ifds_with_tag(OrfImageProcessing::OrfBlackLevels);
        if ifd.is_empty() {
          return Err(RawlerError::decoder_failed("ORF: Couldn't find ImgProc IFD".to_string()));
        }
        let wbs = fetch_tiff_tag!(ifd[0], OrfImageProcessing::WB_RBLevels);
        Ok([wbs.force_f32(0), 256.0, 256.0, wbs.force_f32(1)])
      }
    }
  }
}

/// Prediction of a pixel of compressed ORF data from the pixels left, up and
/// up left (`nw`) of it with the same color
fn predict(left: SafeInt<i32>, up: SafeInt<i32>, nw: SafeInt<i32>) -> SafeInt<i32> {
  let left_minus_nw = left - nw;
  let up_minus_nw = up - nw;
  // Check if sign is different, and one is not zero
  if left_minus_nw.cast::<i64>() * up_minus_nw.cast::<i64>() < 0 {
    if left_minus_nw.unsigned_abs() > 32 || up_minus_nw.unsigned_abs() > 32 {
      left + up_minus_nw
    } else {
      (left + up) >> 1
    }
  } else if left_minus_nw.unsigned_abs() > up_minus_nw.unsigned_abs() {
    left
  } else {
    up
  }
}

fn normalize_wb(raw_wb: [f32; 4]) -> [f32; 4] {
  log::debug!("ORF raw wb: {:?}", raw_wb);
  let div = raw_wb[1];
  let mut norm = raw_wb;
  norm.iter_mut().for_each(|v| {
    if v.is_normal() {
      *v /= div
    }
  });
  [norm[0], (norm[1] + norm[2]) / 2.0, norm[3], f32::NAN]
}

crate::tags::tiff_tag_enum!(OrfMakernotes);
crate::tags::tiff_tag_enum!(OrfImageProcessing);
crate::tags::tiff_tag_enum!(OrfEquipmentTags);
crate::tags::tiff_tag_enum!(OrfCameraSettings);

#[allow(non_camel_case_types)]
#[derive(Debug, Copy, Clone, PartialEq, enumn::N)]
#[repr(u16)]
pub enum OrfMakernotes {
  ImageProcessingIFD = 0x2040,
  RawInfo = 0x3000,
  OlympusBlackLevels = 0x1012,
  OlympusRedMul = 0x1017,
  OlympusBlueMul = 0x1018,
  OlympusValidBits = 0x102C,
  EquipmentIFD = 0x2010,
  CameraSettingsIFD = 0x2020,
  ThumbnailImage = 0x0100,
}

#[allow(non_camel_case_types)]
#[derive(Debug, Copy, Clone, PartialEq, enumn::N)]
#[repr(u16)]
pub enum OrfImageProcessing {
  ImageProcessingVersion = 0x0000,
  WB_RBLevels = 0x0100,
  OrfBlackLevels = 0x0600,
  ValidBits = 0x0611,
  CropLeft = 0x0612,
  CropTop = 0x0613,
  CropWidth = 0x0614,
  CropHeight = 0x0615,
}

#[allow(non_camel_case_types)]
#[derive(Debug, Copy, Clone, PartialEq, enumn::N)]
#[repr(u16)]
pub enum OrfEquipmentTags {
  LensType = 0x0201,
}

#[allow(non_camel_case_types)]
#[derive(Debug, Copy, Clone, PartialEq, enumn::N)]
#[repr(u16)]
pub enum OrfCameraSettings {
  PreviewImageValid = 0x0100,
  PreviewImageStart = 0x0101,
  PreviewImageLength = 0x0102,
}

#[cfg(test)]
mod tests {
  use std::io::Cursor;

  use super::*;
  use crate::formats::tiff::writer::TiffWriter;

  /// TIFF file with an EXIF IFD whose makernote has the given data, and
  /// the IFD parsed from it
  fn exif_with_makernote(data: &[u8]) -> std::result::Result<(Vec<u8>, IFD), Box<dyn std::error::Error>> {
    let mut file = Cursor::new(Vec::new());
    let tiff = TiffWriter::new(&mut file)?;
    let mut root = tiff.new_directory();
    root.add_tag_undefined(ExifTag::MakerNotes, data.to_vec());
    tiff.build(root)?;
    let file = file.into_inner();
    let ifd = GenericTiffReader::new(&mut Cursor::new(&file), 0, 0, None, &[])?.root_ifd().clone();
    Ok((file, ifd))
  }

  #[test]
  fn prediction_of_extreme_values() {
    let predict = |left, up, nw| predict(SafeInt::new(left), SafeInt::new(up), SafeInt::new(nw)).get();
    assert_eq!(predict(100, 120, 110), 110);
    assert_eq!(predict(100, 200, 110), 190);
    assert_eq!(predict(100, 90, 110), 90);
    assert_eq!(predict(100, 105, 110), 100);
    // Values of crafted data wrap around instead of overflowing, with
    // SafeInt checks they panic
    if !crate::safeint::CHECKS {
      for (left, up, nw) in [(i32::MAX, 0, -5), (i32::MIN, 100, 50), (i32::MIN, 0, 0), (i32::MAX, i32::MAX, i32::MIN)] {
        predict(left, up, nw);
      }
    }
  }

  #[test]
  fn makernote_with_short_or_big_endian_signature() -> std::result::Result<(), Box<dyn std::error::Error>> {
    // Shorter than the signatures, it is parsed as an IFD at its start
    let (file, ifd) = exif_with_makernote(b"OLY\0\0\0\0\0")?;
    let _ = parse_makernote(&mut Cursor::new(&file), &ifd);
    // An OM SYSTEM makernote in big-endian byte order
    let mut data = b"OM SYSTEM\0\0\0MM".to_vec();
    data.extend_from_slice(&[0; 16]);
    let (file, ifd) = exif_with_makernote(&data)?;
    assert!(parse_makernote(&mut Cursor::new(&file), &ifd).is_err());
    Ok(())
  }
}
