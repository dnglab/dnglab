use image::DynamicImage;
use log::warn;
use std::cmp;

use crate::RawImage;
use crate::RawLoader;
use crate::RawlerError;
use crate::Result;
use crate::alloc_image_ok;
use crate::analyze::FormatDump;
use crate::bits::LEu32;
use crate::bits::clampbits;
use crate::cfa::{CFA_COLOR_B, CFA_COLOR_R};
use crate::decompressors::packed::decompress_12be;
use crate::decompressors::packed::decompress_12le;
use crate::decompressors::packed::decompress_12le_unpacked;
use crate::decompressors::packed::decompress_14le_unpacked;
use crate::exif::Exif;
use crate::formats::tiff::GenericTiffReader;
use crate::formats::tiff::IFD;
use crate::formats::tiff::ifd::OffsetMode;
use crate::formats::tiff::reader::TiffReader;
use crate::lens::LensDescription;
use crate::lens::LensResolver;
use crate::pixarray::PixU16;
use crate::pumps::BitPump;
use crate::pumps::BitPumpError;
use crate::pumps::BitPumpMSB;
use crate::pumps::BitPumpMSB32;
use crate::rawsource::RawSource;
use crate::safeint::SafeInt;
use crate::tags::ExifTag;
use crate::tags::TiffCommonTag;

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
use super::ok_cfa_image_with_blacklevels;
use super::tiff_ifd;
use std::sync::Arc;

const NX_MOUNT: &str = "NX-mount";

#[derive(Debug, Clone)]
pub struct SrwDecoder<'a> {
  #[allow(unused)]
  rawloader: &'a RawLoader,
  tiff: GenericTiffReader,
  makernote: Arc<IFD>,
  camera: CameraLookup,
}

impl<'a> SrwDecoder<'a> {
  pub fn new(file: &RawSource, tiff: GenericTiffReader, rawloader: &'a RawLoader) -> Result<SrwDecoder<'a>> {
    // Some models have other levels for files with a lower bit depth
    let bits = tiff
      .find_first_ifd_with_tag(TiffCommonTag::StripOffsets)
      .and_then(|raw| raw.get_entry(TiffCommonTag::BitsPerSample))
      .map_or(0, |bits| bits.force_u32(0));
    let camera = match rawloader.lookup_camera_with_mode(tiff.root_ifd(), &format!("{}bit", bits))? {
      camera if camera.supported().is_ok() => camera,
      _ => rawloader.lookup_camera(tiff.root_ifd())?,
    };

    let makernote = if let Some(exif) = tiff.find_first_ifd_with_tag(ExifTag::MakerNotes) {
      exif.parse_makernote(&mut file.reader(), OffsetMode::RelativeToIFD, &[])?
    } else {
      warn!("SRW makernote not found");
      None
    }
    .ok_or_else(|| RawlerError::decoder_failed("File has not makernotes"))?;

    Ok(SrwDecoder {
      tiff,
      rawloader,
      camera,
      makernote: Arc::new(makernote),
    })
  }
}

impl<'a> Decoder for SrwDecoder<'a> {
  fn raw_image(&self, file: &RawSource, _params: &RawDecodeParams, dummy: bool) -> Result<RawImage> {
    let camera = self.camera.supported()?;
    let raw = self.get_raw_ifd()?;
    let width = fetch_tiff_tag!(raw, TiffCommonTag::ImageWidth).force_usize(0);
    let height = fetch_tiff_tag!(raw, TiffCommonTag::ImageLength).force_usize(0);
    let offset = fetch_tiff_tag!(raw, TiffCommonTag::StripOffsets).force_usize(0);
    let compression = fetch_tiff_tag!(raw, TiffCommonTag::Compression).force_u32(0);
    let bits = fetch_tiff_tag!(raw, TiffCommonTag::BitsPerSample).force_u32(0);
    // The decoders below store 16 bits per pixel
    image_bytes("SRW", width, height, 16)?;
    let src = file.subview_until_eof_padded(offset as u64)?;

    let image = match compression {
      32769 => match bits {
        12 => decompress_12le_unpacked(&src, width, height, dummy).map_err(RawlerError::decoder_failed)?,
        14 => decompress_14le_unpacked(&src, width, height, dummy).map_err(RawlerError::decoder_failed)?,
        x => return Err(RawlerError::unsupported(camera, format!("SRW: Don't know how to handle bps {}", x))),
      },
      32770 => match raw.get_entry(TiffCommonTag::SrwSensorAreas) {
        None => match bits {
          12 => {
            if camera.find_hint("little_endian") {
              decompress_12le(&src, width, height, dummy).map_err(RawlerError::decoder_failed)?
            } else {
              decompress_12be(&src, width, height, dummy).map_err(RawlerError::decoder_failed)?
            }
          }
          14 => decompress_14le_unpacked(&src, width, height, dummy).map_err(RawlerError::decoder_failed)?,
          x => return Err(RawlerError::unsupported(camera, format!("SRW: Don't know how to handle bps {}", x))),
        },
        Some(x) => {
          let coffset = x.force_usize(0);
          if coffset == 0 {
            return Err(RawlerError::decoder_failed("SRW1: line offset table can't be at the start of the file"));
          }
          let loffsets = file.subview_until_eof(coffset as u64)?;
          SrwDecoder::decode_srw1(&src, loffsets, width, height, dummy)?
        }
      },
      32772 => SrwDecoder::decode_srw2(&src, width, height, dummy)?,
      32773 => SrwDecoder::decode_srw3(&src, width, height, dummy)?,
      x => {
        return Err(RawlerError::unsupported(camera, format!("SRW: Don't know how to handle compression {}", x)));
      }
    };
    let cpp = 1;
    let mut img = ok_cfa_image_with_blacklevels(camera.clone(), cpp, self.get_wb()?, self.get_blacklevel(camera)?, image, dummy)?;
    img.orientation = Orientation::from_tiff(self.tiff.root_ifd());
    Ok(img)
  }

  fn check_supported(&self) -> Result<()> {
    self.camera.supported().map(|_| ())
  }

  /// The small JPEG thumbnail in the SubIFD of the second IFD
  fn thumbnail_image(&self, file: &RawSource, params: &RawDecodeParams) -> Result<Option<DynamicImage>> {
    if params.image_index != 0 {
      return Ok(None);
    }
    let streams = self.jpeg_streams();
    match streams.first() {
      Some(&(offset, len)) if streams.len() > 1 => decode_jpeg(file, offset, len),
      _ => Ok(None),
    }
  }

  /// The full size JPEG preview in the first SubIFD of the root IFD
  fn preview_image(&self, file: &RawSource, params: &RawDecodeParams) -> Result<Option<DynamicImage>> {
    if params.image_index != 0 {
      return Ok(None);
    }
    match self.jpeg_streams().last() {
      Some(&(offset, len)) => decode_jpeg(file, offset, len),
      None => Ok(None),
    }
  }

  fn format_dump(&self) -> FormatDump {
    todo!()
  }

  fn raw_metadata(&self, _file: &RawSource, _params: &RawDecodeParams) -> Result<RawMetadata> {
    let exif = Exif::new(self.tiff.root_ifd())?;
    let mdata = RawMetadata::new_with_lens(self.camera.metadata(), exif, self.get_lens_description()?.cloned());
    Ok(mdata)
  }

  fn ifd(&self, _file: &RawSource, _params: &RawDecodeParams, wk_ifd: WellKnownIFD) -> Result<Option<Arc<IFD>>> {
    Ok(match wk_ifd {
      WellKnownIFD::Root | WellKnownIFD::Exif | WellKnownIFD::ExifGps => tiff_ifd(self.tiff.root_ifd(), wk_ifd),
      WellKnownIFD::Raw => Some(Arc::new(self.get_raw_ifd()?.clone())),
      WellKnownIFD::Makernote => Some(self.makernote.clone()),
      WellKnownIFD::VirtualMakernotes => makernotes::from_exif(
        self.format_hint(),
        self.tiff.find_first_ifd_with_tag(ExifTag::MakerNotes),
        Some(&self.makernote),
      )
      .map(Arc::new),
      _ => None,
    })
  }

  fn format_hint(&self) -> FormatHint {
    FormatHint::SRW
  }
}

impl<'a> SrwDecoder<'a> {
  /// The IFD with the raw image data
  fn get_raw_ifd(&self) -> Result<&IFD> {
    self
      .tiff
      .find_first_ifd_with_tag(TiffCommonTag::StripOffsets)
      .ok_or_else(|| decoder_error!("Failed to find a IFD with StripOffsets tag"))
  }

  pub fn decode_srw1(buf: &[u8], loffsets: &[u8], width: usize, height: usize, dummy: bool) -> Result<PixU16> {
    let mut out = alloc_image_ok!(width, height, dummy);

    for row in 0..height {
      let mut len: [u32; 4] = [if row < 2 { 7 } else { 4 }; 4];
      let loffset = loffsets
        .get(row * 4..row * 4 + 4)
        .map(|bytes| LEu32(bytes, 0) as usize)
        .ok_or_else(|| decoder_error!("SRW1: line offset table has no offset for row {}", row))?;
      let mut pump = BitPumpMSB32::new(
        buf
          .get(loffset..)
          .ok_or_else(|| decoder_error!("SRW1: offset {} of row {} is behind the end of the data", loffset, row))?,
      );

      let img = width * row;
      let img_up = width * (cmp::max(1, row) - 1);
      let img_up2 = width * (cmp::max(2, row) - 2);

      // Image is arranged in groups of 16 pixels horizontally
      for col in (0..width).step_by(16) {
        let dir = pump.get_bits(1)? == 1;

        let ops = [pump.get_bits(2)?, pump.get_bits(2)?, pump.get_bits(2)?, pump.get_bits(2)?];
        for (i, op) in ops.iter().enumerate() {
          match *op {
            3 => len[i] = pump.get_bits(4)?,
            // Wraps for 0, which fails with ExcessiveBits in the pump
            2 => len[i] = len[i].wrapping_sub(1),
            1 => len[i] += 1,
            _ => {}
          }
        }

        // First decode even pixels. The bits of pixels outside the image
        // are read, but there is no point in decoding them. The differences
        // of crafted data overflow, they wrap around in release builds.
        for c in (0..16).step_by(2) {
          let l = len[c >> 3];
          let adj = pump.get_ibits_sextended(l)?;
          if col + c < width {
            let predictor = if dir {
              // Upward prediction
              out[img_up + col + c]
            } else if col == 0 {
              128
            } else {
              // Left to right prediction
              out[img + col - 2]
            };
            out[img + col + c] = (SafeInt::new(predictor as i32) + adj).cast::<u16>().get();
          }
        }
        // Now decode odd pixels
        for c in (1..16).step_by(2) {
          let l = len[2 | (c >> 3)];
          let adj = pump.get_ibits_sextended(l)?;
          if col + c < width {
            let predictor = if dir {
              // Upward prediction
              out[img_up2 + col + c]
            } else if col == 0 {
              128
            } else {
              // Left to right prediction
              out[img + col - 1]
            };
            out[img + col + c] = (SafeInt::new(predictor as i32) + adj).cast::<u16>().get();
          }
        }
      }
    }

    // SRW1 apparently has red and blue swapped, just changing the CFA pattern to
    // match causes color fringing in high contrast areas because the actual pixel
    // locations would not match the CFA pattern
    // An odd last row or column has no pixel to swap with
    for row in (0..height.saturating_sub(1)).step_by(2) {
      for col in (0..width.saturating_sub(1)).step_by(2) {
        out.pixels_mut().swap(row * width + col + 1, (row + 1) * width + col);
      }
    }

    Ok(out)
  }

  pub fn decode_srw2(buf: &[u8], width: usize, height: usize, dummy: bool) -> Result<PixU16> {
    let mut out = alloc_image_ok!(width, height, dummy);

    // This format has a variable length encoding of how many bits are needed
    // to encode the difference between pixels, we use a table to process it
    // that has two values, the first the number of bits that were used to
    // encode, the second the number of bits that come after with the difference
    // The table has 14 entries because the difference can have between 0 (no
    // difference) and 13 bits (differences between 12 bits numbers can need 13)
    let tab: [[u32; 2]; 14] = [
      [3, 4],
      [3, 7],
      [2, 6],
      [2, 5],
      [4, 3],
      [6, 0],
      [7, 9],
      [8, 10],
      [9, 11],
      [10, 12],
      [10, 13],
      [5, 1],
      [4, 8],
      [4, 2],
    ];

    // We generate a 1024 entry table (to be addressed by reading 10 bits) by
    // consecutively filling in 2^(10-N) positions where N is the variable number of
    // bits of the encoding. So for example 4 is encoded with 3 bits so the first
    // 2^(10-3)=128 positions are set with 3,4 so that any time we read 000 we
    // know the next 4 bits are the difference. We read 10 bits because that is
    // the maximum number of bits used in the variable encoding (for the 12 and
    // 13 cases)
    let mut tbl: [[u32; 2]; 1024] = [[0, 0]; 1024];
    let mut n: usize = 0;
    for i in 0..14 {
      let mut c = 0;
      while c < (1024 >> tab[i][0]) {
        tbl[n][0] = tab[i][0];
        tbl[n][1] = tab[i][1];
        n += 1;
        c += 1;
      }
    }

    let mut vpred = [[SafeInt::new(0_i32); 2]; 2];
    let mut hpred = [SafeInt::new(0_i32); 2];
    let mut pump = BitPumpMSB::new(buf);
    for row in 0..height {
      for col in 0..width {
        let diff = SrwDecoder::srw2_diff(&mut pump, &tbl)?;
        // The predictions of crafted data overflow, they wrap around in
        // release builds
        if col < 2 {
          vpred[row & 1][col] += diff;
          hpred[col] = vpred[row & 1][col];
        } else {
          hpred[col & 1] += diff;
        }
        out[row * width + col] = hpred[col & 1].cast::<u16>().get();
      }
    }

    Ok(out)
  }

  pub fn srw2_diff(pump: &mut BitPumpMSB, tbl: &[[u32; 2]; 1024]) -> std::result::Result<i32, BitPumpError> {
    // We read 10 bits to index into our table
    let c = pump.peek_bits(10)?;
    // Skip the bits that were used to encode this case
    pump.consume_bits(tbl[c as usize][0]);
    // Read the number of bits the table tells me
    let len = tbl[c as usize][1];
    let mut diff = pump.get_bits(len)? as i32;
    // If the first bit is 0 we need to turn this into a negative number
    if len != 0 && (diff & (1 << (len - 1))) == 0 {
      diff -= (1 << len) - 1;
    }
    Ok(diff)
  }

  pub fn decode_srw3(buf: &[u8], width: usize, height: usize, dummy: bool) -> Result<PixU16> {
    // Decoder for third generation compressed SRW files (NX1)
    // Seriously Samsung just use lossless jpeg already, it compresses better too :)

    // Thanks to Michael Reichmann (Luminous Landscape) for putting me in contact
    // and Loring von Palleske (Samsung) for pointing to the open-source code of
    // Samsung's DNG converter at http://opensource.samsung.com/

    // Each line is decoded in blocks of 16 pixels
    if !width.is_multiple_of(16) {
      return Err(decoder_error!("SRW3: width {} is not a multiple of 16", width));
    }

    let mut out = alloc_image_ok!(width, height, dummy);
    let mut pump = BitPumpMSB32::new(buf);

    // Process the initial metadata bits, we only really use initVal, width and
    // height (the last two match the TIFF values anyway)
    pump.get_bits(16)?; // NLCVersion
    pump.get_bits(4)?; // ImgFormat
    let bit_depth = pump.get_bits(4)? + 1;
    pump.get_bits(4)?; // NumBlkInRCUnit
    pump.get_bits(4)?; // CompressionRatio
    pump.get_bits(16)?; // Width;
    pump.get_bits(16)?; // Height;
    pump.get_bits(16)?; // TileWidth
    pump.get_bits(4)?; // reserved

    // The format includes an optimization code that sets 3 flags to change the
    // decoding parameters
    let optflags = pump.get_bits(4)?;
    const OPT_SKIP: u32 = 1; // Skip checking if we need differences from previous line
    const OPT_MV: u32 = 2; // Simplify motion vector definition
    const OPT_QP: u32 = 4; // Don't scale the diff values

    pump.get_bits(8)?; // OverlapWidth
    pump.get_bits(8)?; // reserved
    pump.get_bits(8)?; // Inc
    pump.get_bits(2)?; // reserved
    let init_val = pump.get_bits(14)? as u16;

    // The format is relatively straightforward. Each line gets encoded as a set
    // of differences from pixels from another line. Pixels are grouped in blocks
    // of 16 (8 green, 8 red or blue). Each block is encoded in three sections.
    // First 1 or 4 bits to specify which reference pixels to use, then a section
    // that specifies for each pixel the number of bits in the difference, then
    // the actual difference bits
    let mut line_offset = 0;
    for row in 0..height {
      line_offset += pump.get_pos();
      // Align pump to 16byte boundary
      if (line_offset & 0x0f) != 0 {
        line_offset += 16 - (line_offset & 0xf);
      }
      pump = BitPumpMSB32::new(
        buf
          .get(line_offset..)
          .ok_or_else(|| decoder_error!("SRW3: offset {} of row {} is behind the end of the data", line_offset, row))?,
      );

      let img = width * row;
      let img_up = width * (cmp::max(1, row) - 1);
      let img_up2 = width * (cmp::max(2, row) - 2);

      // Initialize the motion and diff modes at the start of the line
      let mut motion: usize = 7;
      // By default we are not scaling values at all
      let mut scale = SafeInt::new(0_i32);
      let mut diff_bits_mode: [[u32; 2]; 3] = [[0; 2]; 3];
      for i in 0..3 {
        let init: u32 = if row < 2 { 7 } else { 4 };
        diff_bits_mode[i][0] = init;
        diff_bits_mode[i][1] = init;
      }

      for col in (0..width).step_by(16) {
        // Calculate how much scaling the final values will need
        scale = if (optflags & OPT_QP) == 0 && (col & 63) == 0 {
          let scalevals: [i32; 3] = [0, -2, 2];
          let i = pump.get_bits(2)? as usize;
          if i < 3 {
            scale + scalevals[i]
          } else {
            SafeInt::new(pump.get_bits(12)? as i32)
          }
        } else {
          scale // Keep value from previous iteration
        };

        // First we figure out which reference pixels mode we're in
        if (optflags & OPT_MV) != 0 {
          motion = if pump.get_bits(1)? != 0 { 3 } else { 7 };
        } else if pump.get_bits(1)? == 0 {
          motion = pump.get_bits(3)? as usize;
        }

        if row < 2 && motion != 7 {
          return Err(RawlerError::decoder_failed("SRW3: at start of image and motion isn't 7. File corrupted?"));
        }

        if motion == 7 {
          // The base case, just set all pixels to the previous ones on the same line
          // If we're at the left edge we just start at the initial value
          for i in 0..16 {
            out[img + col + i] = if col == 0 { init_val } else { out[img + col + i - 2] };
          }
        } else {
          // The complex case, we now need to actually lookup one or two lines above
          let motion_offset: [isize; 7] = [-4, -2, -2, 0, 0, 2, 4];
          let motion_average: [i32; 7] = [0, 0, 1, 0, 1, 0, 0];
          let slide_offset = motion_offset[motion];

          for i in 0..16 {
            let base: usize = if ((row + i) & 0x1) != 0 {
              // Red or blue pixels use same color two lines up
              img_up2 + col + i
            } else {
              // Green pixel N uses Green pixel N from row above (top left or top right)
              if (i % 2) != 0 { img_up + col + i - 1 } else { img_up + col + i + 1 }
            };
            let refpixel = base
              .checked_add_signed(slide_offset)
              .ok_or_else(|| RawlerError::decoder_failed("SRW3: reference pixel is left of the image. File corrupted?"))?;
            // In some cases we use as reference interpolation of this pixel and the next
            out[img + col + i] = if motion_average[motion] != 0 {
              ((out[refpixel] as u32 + out[refpixel + 2] as u32 + 1) >> 1) as u16
            } else {
              out[refpixel]
            }
          }
        }

        // Figure out how many difference bits we have to read for each pixel
        let mut diff_bits: [u32; 4] = [0; 4];
        if (optflags & OPT_SKIP) != 0 || pump.get_bits(1)? == 0 {
          let flags: [u32; 4] = [pump.get_bits(2)?, pump.get_bits(2)?, pump.get_bits(2)?, pump.get_bits(2)?];
          for i in 0..4 {
            // The color is 0-Green 1-Blue 2-Red
            let colornum: usize = if row % 2 != 0 { i >> 1 } else { ((i >> 1) + 2) % 3 };
            match flags[i] {
              0 => {
                diff_bits[i] = diff_bits_mode[colornum][0];
              }
              1 => {
                diff_bits[i] = diff_bits_mode[colornum][0] + 1;
              }
              2 => {
                // Wraps for 0, which fails the check below
                diff_bits[i] = diff_bits_mode[colornum][0].wrapping_sub(1);
              }
              3 => {
                diff_bits[i] = pump.get_bits(4)?;
              }
              _ => {}
            }
            diff_bits_mode[colornum][0] = diff_bits_mode[colornum][1];
            diff_bits_mode[colornum][1] = diff_bits[i];
            if diff_bits[i] > bit_depth + 1 {
              return Err(RawlerError::decoder_failed("SRW3: too many difference bits. File corrupted?"));
            }
          }
        }

        // Actually read the differences and write them to the pixels
        for i in 0..16 {
          let len = diff_bits[i >> 2];
          // The scale of crafted data grows over many columns, it wraps around
          // in release builds
          let diff = SafeInt::new(pump.get_ibits_sextended(len)?) * (scale * 2 + 1) + scale;

          // Apply the diff to pixels 0 2 4 6 8 10 12 14 1 3 5 7 9 11 13 15
          let pos = if row % 2 != 0 {
            ((i & 0x7) << 1) + 1 - (i >> 3)
          } else {
            ((i & 0x7) << 1) + (i >> 3)
          } + img
            + col;
          out[pos] = clampbits((out[pos] as i32 + diff).get(), bit_depth);
        }
      }
    }

    Ok(out)
  }

  /// Offset and length of the embedded JPEG streams, smallest first
  fn jpeg_streams(&self) -> Vec<(u32, u32)> {
    let mut streams: Vec<(u32, u32)> = self
      .tiff
      .find_ifds_with_filter(|ifd| ifd.has_entry(ExifTag::JPEGInterchangeFormat) && ifd.has_entry(ExifTag::JPEGInterchangeFormatLength))
      .iter()
      .filter_map(|ifd| {
        let offset = ifd.get_entry(ExifTag::JPEGInterchangeFormat)?.value.get_u32(0).ok()??;
        let len = ifd.get_entry(ExifTag::JPEGInterchangeFormatLength)?.value.get_u32(0).ok()??;
        (offset > 0 && len > 0).then_some((offset, len))
      })
      .collect();
    streams.sort_by_key(|&(_, len)| len);
    streams
  }

  /// Get lens description by analyzing TIFF tags and makernotes
  fn get_lens_description(&self) -> Result<Option<&'static LensDescription>> {
    if let Some(lens_id) = self.makernote.get_entry(SrwMakernote::LensModel) {
      let lens_id = lens_id.force_u16(0);
      let resolver = LensResolver::new()
        .with_lens_id((lens_id.into(), 0))
        .with_camera(self.camera.metadata())
        .with_mounts(&[NX_MOUNT.into()]);
      return Ok(resolver.resolve());
    }
    Ok(None)
  }

  fn get_wb(&self) -> Result<[f32; 4]> {
    let rggb_levels = fetch_tiff_tag!(self.makernote, SrwMakernote::SrwRGGBLevels);
    let rggb_blacks = fetch_tiff_tag!(self.makernote, SrwMakernote::SrwRGGBBlacks);

    if rggb_levels.count() != 4 || rggb_blacks.count() != 4 {
      Err(RawlerError::decoder_failed("SRW: RGGB Levels and Blacks don't have 4 elements".to_string()))
    } else {
      // The key of the encrypted values cancels out
      Ok([
        (rggb_levels.force_u32(0) as f32 - rggb_blacks.force_u32(0) as f32) / 4096.0,
        (rggb_levels.force_u32(1) as f32 - rggb_blacks.force_u32(1) as f32) / 4096.0,
        (rggb_levels.force_u32(3) as f32 - rggb_blacks.force_u32(3) as f32) / 4096.0,
        f32::NAN,
      ])
    }
  }

  /// Black levels of the CFA pattern. The makernote stores them in RGGB order,
  /// encrypted by adding the values of the key.
  fn get_blacklevel(&self, camera: &Camera) -> Result<[u32; 4]> {
    let rggb_blacks = fetch_tiff_tag!(self.makernote, SrwMakernote::SrwRGGBBlacks);
    if rggb_blacks.count() != 4 {
      return Err(RawlerError::decoder_failed("SRW: RGGB Blacks don't have 4 elements".to_string()));
    }
    let key = self.makernote.get_entry(SrwMakernote::SrwEncryptionKey);
    Ok(std::array::from_fn(|i| {
      let index = match camera.cfa.color_at(i / 2, i % 2) {
        CFA_COLOR_R => 0,
        CFA_COLOR_B => 3,
        _ => 1,
      };
      rggb_blacks.force_u32(index).saturating_sub(key.map_or(0, |key| key.force_u32(index)))
    }))
  }
}

/// The JPEG stream at `offset`, `None` if it is outside of the file
fn embedded_jpeg(file: &RawSource, offset: u32, len: u32) -> Option<&[u8]> {
  match file.subview(offset as u64, len as u64) {
    Ok(buf) => Some(buf),
    Err(err) => {
      warn!("SRW: JPEG at {}, len {} is out of the file: {}", offset, len, err);
      None
    }
  }
}

fn decode_jpeg(file: &RawSource, offset: u32, len: u32) -> Result<Option<DynamicImage>> {
  match embedded_jpeg(file, offset, len) {
    Some(buf) => {
      let img = image::load_from_memory_with_format(buf, image::ImageFormat::Jpeg).map_err(|err| decoder_error!("Failed to read JPEG: {:?}", err))?;
      Ok(Some(img))
    }
    None => Ok(None),
  }
}

crate::tags::tiff_tag_enum!(SrwMakernote);

#[allow(non_camel_case_types)]
#[derive(Debug, Copy, Clone, PartialEq, enumn::N)]
#[repr(u16)]
pub enum SrwMakernote {
  LensModel = 0xA003,
  SrwEncryptionKey = 0xA020,
  SrwRGGBLevels = 0xA021,
  SrwRGGBBlacks = 0xA028,
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn srw1_of_narrow_images_and_odd_heights() {
    // Upward prediction with the maximum difference lengths for an image
    // narrower than a group of 16 pixels. With SafeInt checks, the values
    // that don't fit into u16 panic.
    if !crate::safeint::CHECKS {
      let _ = SrwDecoder::decode_srw1(&[0xff; 256], &[0; 4], 8, 1, false);
    }
    // An odd height has no row to swap the last one with
    assert!(SrwDecoder::decode_srw1(&[0; 256], &[0; 12], 16, 3, false).is_ok());
  }

  #[test]
  fn srw2_and_srw3_of_empty_images() {
    let _ = SrwDecoder::decode_srw2(&[0; 64], 0, 2, false);
    let _ = SrwDecoder::decode_srw3(&[0; 64], 0, 2, false);
  }

  #[test]
  fn embedded_jpeg_stays_inside_the_file() {
    let file = RawSource::new_from_slice(&[0_u8; 100]);
    assert_eq!(embedded_jpeg(&file, 10, 90).map(<[u8]>::len), Some(90));
    assert!(embedded_jpeg(&file, 10, 91).is_none());
    assert!(embedded_jpeg(&file, 100, 1).is_none());
    assert!(embedded_jpeg(&file, u32::MAX, u32::MAX).is_none());
    assert!(matches!(decode_jpeg(&file, 101, 1), Ok(None)));
    assert!(decode_jpeg(&file, 0, 10).is_err());
  }
}
