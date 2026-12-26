// SPDX-License-Identifier: LGPL-2.1-only
// Copyright 2025 Daniel Vogelbacher <daniel@chaospixel.com>

//! JPEG-XL decompressor for DNG strips and tiles.

use jxl::api::{
  Endianness, Event, JxlBitDepth, JxlDataFormat, JxlDecoder, JxlDecoderOptions, JxlOutputBuffer, JxlParallelRunner, JxlParallelRunnerFun, JxlPixelFormat,
};
use rayon::prelude::*;

use crate::decompressors::{Decompressor, LineIteratorMut};
use crate::pixarray::SubPixel;
use zerocopy::{FromBytes, IntoBytes};

/// Decompressor for JPEG-XL compressed DNG image data.
///
/// Supports integer codestreams with 8 to 16 bits per sample, decoded to
/// `u16`, and floating point codestreams, decoded to `f32`. Samples are
/// returned in the range of the codestream, they are not scaled.
pub struct JpegXLDecompressor {
  /// Bits per sample as declared in the TIFF IFD (not the JXL stream).
  bps: u32,
}

impl JpegXLDecompressor {
  /// Creates a new `JpegXLDecompressor` for the given TIFF bits-per-sample.
  pub fn new(bps: u32) -> Self {
    Self { bps }
  }
}

struct Rayon;

impl JxlParallelRunner for Rayon {
  fn run(&mut self, num: usize, fun: &JxlParallelRunnerFun<'_>) -> jxl::error::Result<()> {
    (0..num).into_par_iter().try_for_each(fun)
  }

  fn num_threads(&self) -> usize {
    rayon::current_num_threads()
  }
}

/// Decodes frame 0 of `src` to samples of the format `format` picks for its bit depth
fn decode<T: SubPixel + FromBytes + IntoBytes>(
  src: &[u8],
  format: impl FnOnce(&JxlBitDepth) -> std::result::Result<JxlDataFormat, String>,
) -> std::result::Result<Vec<T>, String> {
  let mut options = JxlDecoderOptions::default();
  // libjxl declares 16-bit modular buffers sufficient for every lossy image without
  // looking at the data, but decodes with 32-bit buffers itself. 16-bit buffers wrap
  // the LF coefficients of float data far above 1.0, e.g. on the scale of the WhiteLevel.
  options.invalid_file_workarounds.disable_16bit_modular_buffers = true;
  let mut decoder = JxlDecoder::new(options);
  let mut input = src;
  let error = |err: jxl::error::Error| format!("Failed to decode JPEG-XL image: {}", err);
  decoder.process(&mut input, None, None).map_err(error)?;
  let (Some(info), Some(pixel_format)) = (decoder.basic_info(), decoder.current_pixel_format()) else {
    return Err("JPEG-XL image is truncated".into());
  };
  let ((width, height), extra_channels, color_type) = (info.size, info.extra_channels.len(), pixel_format.color_type);
  let format = format(&info.bit_depth)?;
  decoder
    .set_pixel_format(JxlPixelFormat {
      color_type,
      color_data_format: Some(format),
      extra_channel_format: vec![None; extra_channels],
    })
    .map_err(error)?;
  let row_samples = width * color_type.samples_per_pixel();
  let mut samples = vec![T::default(); row_samples * height];
  loop {
    let buffer = JxlOutputBuffer::new(samples.as_mut_bytes(), height, row_samples * size_of::<T>());
    let event = decoder.process(&mut input, Some(&mut [buffer]), Some(&mut Rayon)).map_err(error)?;
    match event {
      Event::FrameHeader => {}
      Event::FrameComplete { .. } => return Ok(samples),
      _ => return Err("JPEG-XL image is truncated".into()),
    }
  }
}

fn copy_rows<'a, T: SubPixel + 'a>(samples: &[T], skip_rows: usize, lines: impl LineIteratorMut<'a, T>, line_width: usize) -> std::result::Result<(), String> {
  let mut rows = samples.chunks_exact(line_width.max(1)).skip(skip_rows);
  for line in lines {
    let row = rows.next().unwrap_or_default();
    if row.len() != line_width || line.len() != line_width {
      return Err(format!(
        "JPEG-XL image returned {} of {} samples for a line of {} samples",
        row.len(),
        line_width,
        line.len()
      ));
    }
    line.copy_from_slice(row);
  }
  Ok(())
}

impl<'a> Decompressor<'a, u16> for JpegXLDecompressor {
  /// Decodes a JPEG-XL buffer into `u16` pixel lines.
  ///
  /// Renders frame 0 of the JXL image (alpha channel excluded) and writes
  /// samples row by row into `lines`, skipping the first `skip_rows` rows.
  ///
  /// # Errors
  /// Returns `Err` if the JXL image cannot be read or rendered, if it holds
  /// floating point samples, if `bps` is not in the range 8 to 16 or if the
  /// image is smaller than `lines`.
  fn decompress(&self, src: &[u8], skip_rows: usize, lines: impl LineIteratorMut<'a, u16>, line_width: usize) -> std::result::Result<(), String> {
    if !(8..=16).contains(&self.bps) {
      return Err(format!("JPEG-XL data with {} bits per sample is not supported", self.bps));
    }
    let samples: Vec<u16> = decode(src, |bit_depth| match bit_depth {
      JxlBitDepth::Int { bits_per_sample } if (8..=16).contains(bits_per_sample) => Ok(JxlDataFormat::U16 {
        endianness: Endianness::native(),
        bit_depth: *bits_per_sample as u8,
      }),
      bit_depth => Err(format!("JPEG-XL bit depth {:?} is not supported", bit_depth)),
    })?;
    copy_rows(&samples, skip_rows, lines, line_width)
  }

  fn can_skip_rows(&self) -> bool {
    false
  }
}

impl<'a> Decompressor<'a, f32> for JpegXLDecompressor {
  /// Decodes a floating point JPEG-XL buffer into `f32` pixel lines.
  ///
  /// Renders frame 0 of the JXL image (alpha channel excluded) and writes
  /// samples row by row into `lines`, skipping the first `skip_rows` rows.
  /// Samples keep their stored values, e.g. on the scale of the DNG WhiteLevel.
  ///
  /// DNG requires 16-bit floats, but the codestream header may declare another
  /// float format (DNG SDK samples declare 32-bit), so any float format is accepted.
  ///
  /// # Errors
  /// Returns `Err` if the JXL image cannot be read or rendered, if it holds
  /// integer samples, if `bps` is not 16 or if the image is smaller than `lines`.
  fn decompress(&self, src: &[u8], skip_rows: usize, lines: impl LineIteratorMut<'a, f32>, line_width: usize) -> std::result::Result<(), String> {
    if self.bps != 16 {
      return Err(format!("JPEG-XL floating point data with {} bits per sample is not supported", self.bps));
    }
    let samples: Vec<f32> = decode(src, |bit_depth| match bit_depth {
      JxlBitDepth::Float { .. } => Ok(JxlDataFormat::f32()),
      bit_depth => Err(format!("JPEG-XL bit depth {:?} is not a floating point format", bit_depth)),
    })?;
    copy_rows(&samples, skip_rows, lines, line_width)
  }

  fn can_skip_rows(&self) -> bool {
    false
  }
}

#[cfg(test)]
// The tests pass lines as &mut [T], like the decoders
#[allow(clippy::chunks_exact_to_as_chunks)]
mod tests {
  use super::*;

  /// Lossless 8x4 gray codestream with 12 bits per sample, encoded by cjxl from [`samples_12bit`]
  const JXL_12BIT: &[u8] = &[
    0xff, 0x0a, 0x18, 0x70, 0x18, 0x14, 0x37, 0x02, 0x08, 0x04, 0x01, 0x00, 0xdc, 0x00, 0x4b, 0x38, 0x6a, 0x18, 0xd2, 0xd3, 0xbf, 0x2a, 0x28, 0x48, 0x8a, 0x2d,
    0x82, 0x1b, 0xb0, 0xfe, 0x76, 0x62, 0x86, 0x22, 0x8a, 0x28, 0x56, 0x17, 0x45, 0x14, 0xab, 0x2b, 0x15, 0x14, 0xab, 0x3b, 0xa9, 0x54, 0x77, 0x52, 0xf9, 0xea,
    0xa4, 0x52, 0xdd, 0x49, 0x05, 0xc5, 0xea, 0x4a, 0x05, 0xc5, 0xea, 0x4a, 0x05, 0xc5, 0xea, 0x4e, 0xc7,
  ];

  /// Samples of [`JXL_12BIT`], including the highest 12 bit value
  fn samples_12bit() -> Vec<u16> {
    let mut samples: Vec<u16> = (0..32).map(|i| (i * 1301 % 4096) as u16).collect();
    samples[31] = 4095;
    samples
  }

  /// Lossless 8x4 RGB codestream with linear 32-bit float samples (Rec. 2100 primaries),
  /// encoded by cjxl from [`samples_float`]. cjxl puts it into a container, as 32-bit
  /// floats require codestream level 10.
  const JXL_FLOAT_LOSSLESS: &[u8] = &[
    0x00, 0x00, 0x00, 0x0c, 0x4a, 0x58, 0x4c, 0x20, 0x0d, 0x0a, 0x87, 0x0a, 0x00, 0x00, 0x00, 0x14, 0x66, 0x74, 0x79, 0x70, 0x6a, 0x78, 0x6c, 0x20, 0x00, 0x00,
    0x00, 0x00, 0x6a, 0x78, 0x6c, 0x20, 0x00, 0x00, 0x00, 0x09, 0x6a, 0x78, 0x6c, 0x6c, 0x0a, 0x00, 0x00, 0x00, 0xa3, 0x6a, 0x78, 0x6c, 0x63, 0xff, 0x0a, 0x18,
    0x70, 0x72, 0x00, 0x79, 0xb4, 0x08, 0x08, 0x04, 0x01, 0x00, 0x30, 0x02, 0x4b, 0x18, 0x93, 0x8e, 0x83, 0x83, 0x99, 0x04, 0xc5, 0xc6, 0x3f, 0x74, 0x02, 0x9e,
    0x7c, 0x94, 0xc1, 0x81, 0x6b, 0x38, 0x3c, 0x04, 0x39, 0x36, 0x0f, 0x00, 0x40, 0x16, 0x07, 0x00, 0xc0, 0x05, 0x00, 0x30, 0x00, 0x00, 0x03, 0x00, 0x30, 0x00,
    0x00, 0x03, 0x00, 0x30, 0x00, 0x00, 0x03, 0x00, 0x30, 0x00, 0x80, 0x00, 0x00, 0x04, 0x00, 0x10, 0x00, 0x40, 0x00, 0x00, 0x01, 0x00, 0x04, 0x00, 0x30, 0x00,
    0x00, 0x01, 0x00, 0x04, 0x00, 0x10, 0x00, 0x40, 0x00, 0x00, 0x01, 0x00, 0x04, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0x02, 0x00, 0x10, 0x00, 0x40, 0x00, 0x00,
    0x01, 0x00, 0x04, 0x00, 0x10, 0x00, 0xc0, 0x01, 0x00, 0x1c, 0x00, 0x00, 0xf2, 0x04, 0x00, 0x30, 0x00, 0x80, 0x01, 0x00, 0x0c, 0x00, 0x60, 0x00, 0x00, 0x03,
    0x00, 0x18, 0x00, 0x40, 0x00, 0x00, 0x80, 0x01, 0x00, 0x84, 0x11, 0xa0, 0xff, 0x7f, 0x80, 0xfe, 0xff, 0x01, 0xfa, 0xff, 0x07, 0x00,
  ];

  /// Samples of [`JXL_FLOAT_LOSSLESS`] and [`JXL_FLOAT_LOSSY`], far above the nominal range of 0.0 .. 1.0
  fn samples_float() -> Vec<f32> {
    (0..4)
      .flat_map(|y| (0..8).flat_map(move |x| [100 + 20 * x + 10 * y, 400 + 15 * x, 900 - 30 * y]))
      .map(|v| v as f32)
      .collect()
  }

  /// Lossy 8x4 RGB codestream with linear 32-bit float samples (Rec. 2100 primaries),
  /// encoded by cjxl with distance 0.5 from [`samples_float`]
  const JXL_FLOAT_LOSSY: &[u8] = &[
    0xff, 0x0a, 0x18, 0x70, 0x72, 0x09, 0x79, 0xb4, 0x08, 0x00, 0x13, 0x08, 0x00, 0x40, 0x01, 0x77, 0x3f, 0xc8, 0x01, 0x00, 0x50, 0xa1, 0x32, 0xca, 0xb8, 0xc1,
    0xcb, 0xb9, 0x9e, 0x2f, 0x3f, 0x74, 0x58, 0x4c, 0xdb, 0xb8, 0xce, 0xd0, 0x56, 0xdb, 0x16, 0x96, 0x30, 0x36, 0xdb, 0x0b, 0x83, 0x84, 0x24, 0xb1, 0x38, 0x38,
    0xe4, 0xc2, 0x43, 0x40, 0x81, 0xb7, 0x35, 0xaf, 0x39, 0x3a, 0xd9, 0x13, 0x65, 0x32, 0x4e, 0x0a, 0x2a, 0x49, 0x24, 0x47, 0xf0, 0xb6, 0xff, 0xee, 0x44, 0x94,
    0x00, 0x68, 0xe6, 0x9f, 0xd6, 0xc1, 0x09, 0x80, 0x9a, 0xdb, 0x23, 0x62, 0x17, 0x59, 0x4f, 0xac, 0x04,
  ];

  /// Lossy 8x4 gray codestream with linear 32-bit float samples, encoded by cjxl
  /// with distance 0.5 from [`samples_float_gray`]
  const JXL_FLOAT_LOSSY_GRAY: &[u8] = &[
    0xff, 0x0a, 0x18, 0x70, 0x72, 0x49, 0xd1, 0x22, 0x00, 0x13, 0x08, 0x00, 0x34, 0x01, 0x77, 0x3f, 0xc8, 0x01, 0x00, 0x50, 0xa1, 0x32, 0xca, 0xb8, 0xc1, 0xcb,
    0xb9, 0x9e, 0x2f, 0x3f, 0x74, 0x58, 0x4c, 0xdb, 0xb8, 0xce, 0xd0, 0x56, 0xdb, 0x16, 0x96, 0x30, 0x36, 0xdb, 0x0b, 0x83, 0x84, 0x84, 0x04, 0x09, 0x08, 0x6c,
    0xa6, 0x51, 0x30, 0x08, 0xa1, 0x92, 0xc4, 0x42, 0x50, 0x3b, 0xef, 0x25, 0x49, 0x86, 0x68, 0x03, 0x33, 0x00, 0xeb, 0x4f, 0x7f, 0xec, 0x1b, 0xdd, 0x24, 0x57,
    0xde, 0xbc, 0xe7, 0x6e, 0x80, 0x4c, 0xd3, 0x92, 0x00, 0x09, 0x00, 0x02, 0x00,
  ];

  /// Samples of [`JXL_FLOAT_LOSSY_GRAY`], far above the nominal range of 0.0 .. 1.0
  fn samples_float_gray() -> Vec<f32> {
    (0..4).flat_map(|y| (0..8).map(move |x| (100 + 100 * x + 10 * y) as f32)).collect()
  }

  /// Lossy 8x4 RGB codestream with linear 32-bit float samples (Rec. 2100 primaries),
  /// encoded by cjxl 0.11.2 with distance 0.5 from [`samples_float_large_lf`]. The
  /// header signals `modular_16bit_buffers`, but the quantized LF coefficients don't
  /// fit in 16 bits.
  const JXL_FLOAT_LOSSY_LARGE_LF: &[u8] = &[
    0xff, 0x0a, 0x18, 0x70, 0x72, 0x09, 0x79, 0xb4, 0x08, 0x00, 0x1b, 0x08, 0x00, 0x78, 0x01, 0x77, 0x3f, 0xc8, 0x01, 0x00, 0x50, 0xa1, 0x32, 0xca, 0xb8, 0xc1,
    0xcb, 0xb9, 0x9e, 0x2f, 0x3f, 0x74, 0x58, 0x4c, 0xdb, 0xb8, 0xce, 0xd0, 0x56, 0xdb, 0x16, 0x96, 0x30, 0x36, 0xdb, 0x0b, 0x83, 0x84, 0x84, 0x14, 0xb0, 0x71,
    0xf1, 0x86, 0x87, 0x9b, 0x63, 0x04, 0x14, 0x80, 0xed, 0x7d, 0x48, 0x47, 0x1a, 0x95, 0x24, 0x96, 0x20, 0xf0, 0x62, 0xb7, 0xcd, 0xf3, 0xfb, 0xa2, 0x28, 0x0f,
    0x02, 0xad, 0xbb, 0x7f, 0xbe, 0xe2, 0x28, 0xde, 0x07, 0x80, 0x06, 0x00, 0xa2, 0x77, 0xf7, 0x6b, 0x3c, 0x77, 0x18, 0x00, 0x00, 0xc4, 0xfc, 0x54, 0x99, 0x1b,
    0x67, 0x02, 0x00, 0x20, 0x13,
  ];

  /// Samples of [`JXL_FLOAT_LOSSY_LARGE_LF`], 900 to 3700 like the raw data of Lightroom HDR DNG files
  fn samples_float_large_lf() -> Vec<f32> {
    (0..4)
      .flat_map(|y| (0..8).flat_map(move |x| [2000 + 200 * x + 100 * y, 2200 + 150 * x, 1800 - 300 * y]))
      .map(|v| v as f32)
      .collect()
  }

  /// Lossy 8x4 RGB codestream with 16-bit integer samples and an intensity target of 1000 nits, encoded by cjxl 0.12
  const JXL_INTENSITY_TARGET_1000: &[u8] = &[
    0xff, 0x0a, 0x18, 0x70, 0x01, 0x3f, 0x09, 0x79, 0xb4, 0x40, 0x8f, 0x01, 0x00, 0x00, 0x00, 0x20, 0x00, 0x13, 0x08, 0x00, 0x60, 0x01, 0x77, 0x3f, 0xc8, 0x01,
    0x00, 0x50, 0xa1, 0x32, 0xca, 0xb8, 0xc1, 0xcb, 0xb9, 0x9e, 0x2f, 0x3f, 0x74, 0x58, 0x4c, 0xdb, 0xb8, 0xce, 0xd0, 0x56, 0xdb, 0x16, 0x96, 0x30, 0x36, 0xdb,
    0x0b, 0x83, 0x84, 0x84, 0x53, 0xd8, 0xb8, 0xf0, 0x0e, 0x6e, 0x0e, 0x2f, 0xe2, 0xa4, 0x0d, 0xab, 0xa9, 0x04, 0x95, 0x24, 0x96, 0x20, 0xf0, 0x62, 0xb7, 0xf6,
    0xb3, 0x50, 0xfa, 0x17, 0x7a, 0x00, 0xb5, 0x3f, 0xdc, 0x0d, 0xbe, 0xcc, 0x01, 0x3c, 0x05, 0x00, 0xf2, 0x7a, 0x6b, 0xf7, 0xac, 0xba, 0xc8, 0x0c, 0x88, 0xe8,
    0x2d, 0xab, 0x71, 0x2e, 0xc7, 0x01,
  ];

  /// Samples of [`JXL_INTENSITY_TARGET_1000`] as decoded by djxl 0.12
  const INTENSITY_TARGET_1000_LIBJXL: [u16; 96] = [
    1443, 2886, 56770, 8620, 10315, 60363, 16870, 16858, 60210, 24999, 23979, 59605, 32571, 31116, 59495, 40790, 38174, 59657, 48896, 44842, 59858, 56624,
    51891, 59580, 3037, 2971, 46834, 10684, 10222, 49424, 18854, 16835, 49087, 26924, 23995, 48469, 34579, 31083, 48332, 42843, 38120, 48449, 50870, 44839,
    48623, 58553, 51930, 48214, 5139, 2984, 34712, 13344, 10030, 36019, 21309, 16792, 35488, 29280, 24014, 34853, 37084, 31017, 34655, 45426, 38013, 34713,
    53354, 44794, 34868, 60998, 51927, 34297, 6629, 2938, 26648, 15104, 9908, 27126, 22758, 16862, 26578, 30644, 24130, 25993, 38618, 31030, 25787, 47017,
    37985, 25897, 54877, 44800, 26129, 62541, 51929, 25477,
  ];

  #[test]
  fn codestream_with_less_than_16_bits_keeps_stored_values() -> std::result::Result<(), String> {
    let mut out = vec![0_u16; 8 * 4];
    JpegXLDecompressor::new(12).decompress(JXL_12BIT, 0, out.chunks_exact_mut(8), 8)?;
    assert_eq!(out, samples_12bit());
    Ok(())
  }

  #[test]
  fn codestream_must_fill_the_lines() {
    let mut out = [0_u16; 8 * 5];
    let lines = out.as_chunks_mut::<8>().0.iter_mut().map(|line| line.as_mut_slice());
    let err = JpegXLDecompressor::new(12).decompress(JXL_12BIT, 0, lines, 8).err();
    assert!(err.as_ref().is_some_and(|err| err.contains("returned 0 of 8 samples")), "{:?}", err);
  }

  #[test]
  fn skipped_rows_are_not_written() -> std::result::Result<(), String> {
    let mut out = [0_u16; 8 * 3];
    let lines = out.as_chunks_mut::<8>().0.iter_mut().map(|line| line.as_mut_slice());
    JpegXLDecompressor::new(12).decompress(JXL_12BIT, 1, lines, 8)?;
    assert_eq!(out, samples_12bit()[8..]);
    Ok(())
  }

  #[test]
  fn float_codestream_keeps_stored_values() -> std::result::Result<(), String> {
    let mut out = vec![0_f32; 8 * 4 * 3];
    JpegXLDecompressor::new(16).decompress(JXL_FLOAT_LOSSLESS, 0, out.chunks_exact_mut(8 * 3), 8 * 3)?;
    assert_eq!(out, samples_float());
    Ok(())
  }

  /// Lossy codestreams in linear Rec. 2100 or gray keep values above 1.0, as decoded by libjxl
  #[test]
  fn lossy_float_codestream_keeps_values_above_1() -> std::result::Result<(), String> {
    let mut out = vec![0_f32; 8 * 4 * 3];
    JpegXLDecompressor::new(16).decompress(JXL_FLOAT_LOSSY, 0, out.chunks_exact_mut(8 * 3), 8 * 3)?;
    // Lossy compression, libjxl decodes these codestreams with less than 3 % deviation
    for (decoded, expected) in out.iter().zip(samples_float()) {
      assert!((decoded - expected).abs() < expected * 0.05, "decoded {} for {}", decoded, expected);
    }
    let mut out = [0_f32; 8 * 4];
    JpegXLDecompressor::new(16).decompress(JXL_FLOAT_LOSSY_GRAY, 0, out.chunks_exact_mut(8), 8)?;
    for (decoded, expected) in out.iter().zip(samples_float_gray()) {
      assert!((decoded - expected).abs() < expected * 0.05, "decoded {} for {}", decoded, expected);
    }
    Ok(())
  }

  /// Lossy codestreams with LF coefficients above 16 bits are decoded with 32-bit buffers, as by libjxl
  #[test]
  fn lossy_float_codestream_with_large_lf_coefficients() -> std::result::Result<(), String> {
    let mut out = vec![0_f32; 8 * 4 * 3];
    JpegXLDecompressor::new(16).decompress(JXL_FLOAT_LOSSY_LARGE_LF, 0, out.chunks_exact_mut(8 * 3), 8 * 3)?;
    // Lossy compression, libjxl decodes this codestream with less than 2 % deviation
    for (decoded, expected) in out.iter().zip(samples_float_large_lf()) {
      assert!((decoded - expected).abs() < expected * 0.05, "decoded {} for {}", decoded, expected);
    }
    Ok(())
  }

  /// An intensity target above 255 nits doesn't tone map the samples, as with libjxl
  #[test]
  fn lossy_codestream_with_intensity_target_keeps_stored_values() -> std::result::Result<(), String> {
    let mut out = [0_u16; 8 * 4 * 3];
    JpegXLDecompressor::new(16).decompress(JXL_INTENSITY_TARGET_1000, 0, out.chunks_exact_mut(8 * 3), 8 * 3)?;
    for (decoded, expected) in out.iter().zip(INTENSITY_TARGET_1000_LIBJXL) {
      assert!(decoded.abs_diff(expected) <= 2, "decoded {} for {}", decoded, expected);
    }
    Ok(())
  }

  #[test]
  fn float_decoding_rejects_integer_codestream() {
    let mut out = [0_f32; 8 * 4];
    assert!(JpegXLDecompressor::new(16).decompress(JXL_12BIT, 0, out.chunks_exact_mut(8), 8).is_err());
  }
}
