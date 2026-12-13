// SPDX-License-Identifier: LGPL-2.1-only
// Copyright 2026 Tomas Drimal
//
// A port of rawspeed's VC5Decompressor (src/librawspeed/decompressors/
// VC5Decompressor.cpp, LGPL-2.1-or-later), Copyright (C) 2018 Stefan
// Löffler and (C) 2018-2019 Roman Lebedev. Codebook 17 is GoPro's, from
// https://github.com/gopro/gpr (source/lib/vc5_common/table17.inc),
// (C) 2018 GoPro Inc, licensed under Apache-2.0 or MIT.

//! VC-5 (SMPTE ST 2073) decompressor for GoPro RAW (GPR) files.
//!
//! A GPR file is a DNG whose raw image has `Compression` 9 and holds one
//! VC-5 bitstream for the whole mosaic. The mosaic is split into four
//! channels of half the width and height: a green sum and the red, blue
//! and green differences to it. Each channel is a three level wavelet
//! pyramid: the smallest level's low pass band is stored as plain bits,
//! the high pass bands as run lengths of a fixed prefix code. The
//! reconstructed channels are combined back into the 2x2 pattern and
//! mapped through an inverse log curve to the bit depth of the image's
//! white level.
//!
//! The output is the same as rawspeed's, which matches Adobe's DNG
//! Converter bit for bit.

use std::collections::HashMap;

use rayon::prelude::*;

use crate::bits::Endian;
use crate::formats::tiff::{IFD, Value};
use crate::pixarray::Pix2D;
use crate::pumps::{BitPump, BitPumpMSB, ByteStream};
use crate::rawsource::RawSource;
use crate::tags::TiffCommonTag;
use crate::{RawlerError, Result};

/// Number of channels: the four planes of the 2x2 Bayer pattern.
const NUM_CHANNELS: usize = 4;
/// Wavelet levels a channel is decomposed into.
const NUM_LEVELS: usize = 3;
/// One low pass band and three high pass bands for each level.
const NUM_SUBBANDS: u16 = 1 + 3 * NUM_LEVELS as u16;
/// Bits of the values the inverse log curve is indexed by.
const LOG_TABLE_BITS: u32 = 12;
/// The only image format GPR uses: a Bayer pattern.
const IMAGE_FORMAT_RAW: u16 = 4;
const PRECISION_MIN: u16 = 8;
const PRECISION_MAX: u16 = 16;
/// Value of the run length code that ends a high pass band.
const MARKER_BAND_END: i16 = 1;
/// Smallest width or height of a band at the smallest level, the edge
/// filters read three samples.
const MIN_BAND_DIM: usize = 3;
/// The most pixels an image may have: far above any GoPro sensor (the
/// HERO9 Black's is 23 MP), it keeps a file's declared size from asking
/// for gigabytes before its data is read.
const MAX_PIXELS: usize = 100_000_000;

mod tag {
  pub const CHANNEL_COUNT: i16 = 0x000c;
  pub const SUBBAND_COUNT: i16 = 0x000e;
  pub const IMAGE_WIDTH: i16 = 0x0014;
  pub const IMAGE_HEIGHT: i16 = 0x0015;
  pub const LOWPASS_PRECISION: i16 = 0x0023;
  pub const SUBBAND_NUMBER: i16 = 0x0030;
  pub const QUANTIZATION: i16 = 0x0035;
  pub const CHANNEL_NUMBER: i16 = 0x003e;
  pub const IMAGE_FORMAT: i16 = 0x0054;
  pub const MAX_BITS_PER_COMPONENT: i16 = 0x0066;
  pub const PATTERN_WIDTH: i16 = 0x006a;
  pub const PATTERN_HEIGHT: i16 = 0x006b;
  pub const COMPONENTS_PER_SAMPLE: i16 = 0x006c;
  pub const PRESCALE_SHIFT: i16 = 0x006d;
  pub const LARGE_CHUNK: i16 = 0x2000;
  pub const SMALL_CHUNK: i16 = 0x4000;
  pub const LARGE_CODEBLOCK: i16 = 0x6000;
}

/// Which 2x2 pattern the mosaic starts with. VC-5 codes RGGB; GBRG is
/// the same data a row further down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Vc5Phase {
  Rggb,
  Gbrg,
}

impl Vc5Phase {
  /// The phase of a 2x2 pattern of colors, row by row, 0 red, 1 green,
  /// 2 blue. `None` for a pattern VC-5 does not code.
  fn from_colors(colors: [u32; 4]) -> Option<Self> {
    match colors {
      [0, 1, 1, 2] => Some(Self::Rggb),
      [1, 2, 0, 1] => Some(Self::Gbrg),
      _ => None,
    }
  }
}

/// Decompressor for a VC-5 bitstream that holds a whole Bayer image.
struct Vc5Decompressor {
  phase: Vc5Phase,
  /// Inverse log curve: from the 12-bit reconstructed values to the
  /// output bit depth.
  log_table: Vec<u16>,
  codes: PrefixCode,
}

impl Vc5Decompressor {
  /// A decompressor for an image of `phase` whose samples go up to
  /// `white_level`, the DNG WhiteLevel, which sets the output bit depth.
  fn new(white_level: u32, phase: Vc5Phase) -> std::result::Result<Self, String> {
    if white_level == 0 || white_level > u32::from(u16::MAX) {
      return Err(format!("VC-5: white level {} is invalid", white_level));
    }
    let output_bits = u32::BITS - white_level.leading_zeros();
    Ok(Self {
      phase,
      log_table: log_table(output_bits),
      codes: PrefixCode::new(),
    })
  }

  /// Decodes the bitstream `src` into a `width` x `height` image.
  fn decode(&self, src: &[u8], width: usize, height: usize) -> std::result::Result<Vec<Plane>, String> {
    let dims = check_size(width, height)?;
    let stream = parse(src, width, height, &dims)?;

    // All bands are independent: decode them in parallel.
    let decoded: Vec<Plane> = stream
      .bands
      .par_iter()
      .map(|band| {
        let (w, h) = dims[band.level];
        match band.kind {
          BandKind::Lowpass { precision } => decode_lowpass(band.data, w, h, precision),
          BandKind::Highpass { quant } => decode_highpass(&self.codes, band.data, w, h, quant),
        }
      })
      .collect::<std::result::Result<_, _>>()?;

    // Index of each band's plane, by channel, level and band.
    let mut index = [[[usize::MAX; 4]; NUM_LEVELS + 1]; NUM_CHANNELS];
    for (i, band) in stream.bands.iter().enumerate() {
      index[band.channel][band.level][band.band] = i;
    }

    // Reconstruct each channel from the smallest level up.
    (0..NUM_CHANNELS)
      .into_par_iter()
      .map(|ch| {
        let idx = &index[ch];
        let mut low: Option<Plane> = None;
        for level in (1..=NUM_LEVELS).rev() {
          let b0 = match &low {
            Some(plane) => plane,
            None => &decoded[idx[level][0]],
          };
          let b1 = &decoded[idx[level][1]];
          let b2 = &decoded[idx[level][2]];
          let b3 = &decoded[idx[level][3]];
          let lowpass = reconstruct_pass(b2, b0);
          let highpass = reconstruct_pass(b3, b1);
          let descale = if stream.prescale[ch][level] == 2 { 2 } else { 0 };
          low = Some(combine_low_high(&lowpass, &highpass, descale, level == 1));
        }
        low.ok_or_else(|| "VC-5: no wavelet levels".to_string())
      })
      .collect()
  }

  /// Combines the four channels into the Bayer pattern of `lines`.
  fn combine<'a>(&self, channels: &[Plane], lines: Vec<&'a mut [u16]>, width: usize) {
    const MID: i32 = 2048;
    let table = &self.log_table;
    let curve = |v: i32| table[v.clamp(0, (1 << LOG_TABLE_BITS) - 1) as usize];
    let mut pairs: Vec<(&'a mut [u16], &'a mut [u16])> = Vec::with_capacity(lines.len() / 2);
    let mut iter = lines.into_iter();
    while let (Some(a), Some(b)) = (iter.next(), iter.next()) {
      pairs.push((a, b));
    }
    pairs.into_par_iter().enumerate().for_each(|(row, (top, bottom))| {
      for col in 0..width / 2 {
        let gs = i32::from(channels[0].at(row, col));
        let rg = i32::from(channels[1].at(row, col)) - MID;
        let bg = i32::from(channels[2].at(row, col)) - MID;
        let gd = i32::from(channels[3].at(row, col)) - MID;
        let r = curve(gs + 2 * rg);
        let b = curve(gs + 2 * bg);
        let g1 = curve(gs + gd);
        let g2 = curve(gs - gd);
        // RGGB as coded; GBRG keeps the greens in their order.
        let ([p00, p01], [p10, p11]) = match self.phase {
          Vc5Phase::Rggb => ([r, g1], [g2, b]),
          Vc5Phase::Gbrg => ([g1, b], [r, g2]),
        };
        top[2 * col] = p00;
        top[2 * col + 1] = p01;
        bottom[2 * col] = p10;
        bottom[2 * col + 1] = p11;
      }
    });
  }
}

impl Vc5Decompressor {
  /// Decodes the bitstream `src` into `out`, a `width` x `height` image.
  fn decompress(&self, src: &[u8], out: &mut [u16], width: usize, height: usize) -> std::result::Result<(), String> {
    if width == 0 || out.len() != width * height {
      return Err(format!("VC-5: {} samples are no {}x{} image", out.len(), width, height));
    }
    let channels = self.decode(src, width, height)?;
    self.combine(&channels, out.chunks_exact_mut(width).collect(), width);
    Ok(())
  }
}

/// Decodes the raw image of a GPR file: the IFD's one tile is a VC-5
/// bitstream of the whole image. The output depth follows the
/// WhiteLevel, the pattern the CFAPattern at the top left of the stored
/// image.
pub fn decompress_vc5(rawsource: &RawSource, ifd: &IFD, bits: u32, dummy: bool) -> Result<Pix2D<u16>> {
  let tag = |tag: TiffCommonTag| -> Result<&Value> {
    ifd
      .get_entry(tag)
      .map(|entry| &entry.value)
      .ok_or_else(|| decoder_error!("VC-5: couldn't find tag {:?}", tag))
  };
  let width = tag(TiffCommonTag::ImageWidth)?.force_usize(0);
  let height = tag(TiffCommonTag::ImageLength)?.force_usize(0);
  let twidth = tag(TiffCommonTag::TileWidth)?.force_usize(0);
  let tlength = tag(TiffCommonTag::TileLength)?.force_usize(0);
  // The size and the data's length are checked before the image is
  // allocated, so a small file cannot ask for gigabytes.
  let dims = check_size(width, height).map_err(RawlerError::decoder_failed)?;
  if (twidth, tlength) != (width, height) {
    return Err(decoder_error!(
      "VC-5: tiles of {}x{} in an image of {}x{} are not supported",
      twidth,
      tlength,
      width,
      height
    ));
  }
  let cpp = ifd.get_entry(TiffCommonTag::SamplesPerPixel).map(|entry| entry.force_usize(0)).unwrap_or(1);
  if cpp != 1 {
    return Err(decoder_error!("VC-5: {} samples per pixel are not supported", cpp));
  }
  let tiles = ifd.tile_data(rawsource)?;
  let [src] = tiles.as_slice() else {
    return Err(decoder_error!("VC-5: {} tiles, expected one", tiles.len()));
  };
  if src.len() < min_stream_len(&dims) {
    return Err(decoder_error!("VC-5: {} bytes are too few for an image of {}x{}", src.len(), width, height));
  }

  let white_level = match ifd.get_entry(TiffCommonTag::WhiteLevel) {
    Some(entry) => entry.force_u32(0),
    None => (1u32 << bits.min(16)) - 1,
  };
  let pattern = tag(TiffCommonTag::CFAPattern)?;
  let dim = ifd
    .get_entry(TiffCommonTag::CFARepeatPatternDim)
    .map(|dim| (dim.force_usize(0), dim.force_usize(1)))
    .unwrap_or((2, 2));
  if dim != (2, 2) || pattern.count() != 4 {
    return Err(decoder_error!("VC-5: a CFA pattern of {}x{} is not supported", dim.0, dim.1));
  }
  // The DNG CFAPattern starts at the ActiveArea's top left corner.
  let (top, left) = ifd
    .get_entry(TiffCommonTag::ActiveArea)
    .map(|area| (area.force_usize(0) % 2, area.force_usize(1) % 2))
    .unwrap_or((0, 0));
  let color = |row: usize, col: usize| pattern.force_u32(((row + top) % 2) * 2 + (col + left) % 2);
  let colors = [color(0, 0), color(0, 1), color(1, 0), color(1, 1)];
  let phase = Vc5Phase::from_colors(colors).ok_or_else(|| decoder_error!("VC-5: CFA pattern {:?} is not supported", colors))?;
  let dc = Vc5Decompressor::new(white_level, phase).map_err(RawlerError::decoder_failed)?;

  if dummy {
    return Ok(Pix2D::new_uninit(width, height));
  }
  let mut out = Pix2D::new(width, height);
  dc.decompress(src, &mut out.data, width, height).map_err(RawlerError::decoder_failed)?;
  Ok(out)
}

/// The inverse log curve for `output_bits`: 4096 values from 0 to the
/// largest value of that many bits.
fn log_table(output_bits: u32) -> Vec<u16> {
  let size = 1usize << LOG_TABLE_BITS;
  (0..size)
    .map(|i| {
      let x = i as f64 / (size - 1) as f64;
      let y = (113f64.powf(x) - 1.0) / 112.0;
      let y = (f64::from(u16::MAX) * y) as u32;
      (y >> (16 - output_bits)) as u16
    })
    .collect()
}

/// The sizes of the bands of each level of a `width` x `height` image, if
/// VC-5 can code it and it is no larger than [`MAX_PIXELS`].
fn check_size(width: usize, height: usize) -> std::result::Result<[(usize, usize); NUM_LEVELS + 1], String> {
  if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) || width > usize::from(u16::MAX) || height > usize::from(u16::MAX) {
    return Err(format!("VC-5: image size {}x{} is invalid", width, height));
  }
  if width * height > MAX_PIXELS {
    return Err(format!("VC-5: an image of {}x{} is too large", width, height));
  }
  let dims = level_dims(width, height);
  if dims[NUM_LEVELS].0 < MIN_BAND_DIM || dims[NUM_LEVELS].1 < MIN_BAND_DIM {
    return Err(format!("VC-5: image size {}x{} is too small", width, height));
  }
  Ok(dims)
}

/// The fewest bytes a bitstream of bands of `dims` can take: each
/// channel's low pass band at the lowest precision and its nine high pass
/// bands coded as densely as the codebook allows, without the tags.
fn min_stream_len(dims: &[(usize, usize); NUM_LEVELS + 1]) -> usize {
  let (w, h) = dims[NUM_LEVELS];
  let highpass: usize = dims[1..].iter().map(|&(w, h)| 3 * highpass_min_len(w, h)).sum();
  NUM_CHANNELS * (lowpass_len(w, h, PRECISION_MIN) + highpass)
}

/// (width, height) of the bands of each level; level 0 is the channel.
fn level_dims(width: usize, height: usize) -> [(usize, usize); NUM_LEVELS + 1] {
  let mut dims = [(0, 0); NUM_LEVELS + 1];
  let (mut w, mut h) = (width, height);
  for dim in dims.iter_mut() {
    w = w.div_ceil(2);
    h = h.div_ceil(2);
    *dim = (w, h);
  }
  dims
}

/// A plane of 16-bit samples, row by row.
#[derive(Debug, Clone)]
struct Plane {
  width: usize,
  height: usize,
  data: Vec<i16>,
}

impl Plane {
  fn new(width: usize, height: usize) -> Self {
    Self {
      width,
      height,
      data: vec![0; width * height],
    }
  }

  #[inline(always)]
  fn at(&self, row: usize, col: usize) -> i16 {
    self.data[row * self.width + col]
  }
}

// Coefficients of the inverse 2/6 wavelet: the high pass sample, then three
// low pass samples starting `shift` samples from the current one; an even
// and an odd output sample for each input sample.
struct Filter {
  even: [i32; 4],
  odd: [i32; 4],
  shift: isize,
}

const FIRST: Filter = Filter {
  even: [1, 11, -4, 1],
  odd: [-1, 5, 4, -1],
  shift: 0,
};
const MIDDLE: Filter = Filter {
  even: [1, 1, 8, -1],
  odd: [-1, -1, 8, 1],
  shift: -1,
};
const LAST: Filter = Filter {
  even: [1, -1, 4, 5],
  odd: [-1, 1, -4, 11],
  shift: -2,
};

#[inline(always)]
fn convolute(muls: &[i32; 4], high: i32, lows: [i32; 3], descale: u32) -> i32 {
  let lows = (muls[1] * lows[0] + muls[2] * lows[1] + muls[3] * lows[2] + 4) >> 3;
  let total = (muls[0] * high + lows) * (1 << descale);
  total >> 1
}

/// Vertical reconstruction: `high` and the rows of `low` into twice as
/// many rows of `high`'s width.
fn reconstruct_pass(high: &Plane, low: &Plane) -> Plane {
  let mut out = Plane::new(high.width, 2 * high.height);
  let rows = high.height;
  out.data.par_chunks_mut(2 * high.width).enumerate().for_each(|(row, dst)| {
    let filter = if row == 0 {
      &FIRST
    } else if row + 1 < rows {
      &MIDDLE
    } else {
      &LAST
    };
    let base = (row as isize + filter.shift) as usize;
    let (even_row, odd_row) = dst.split_at_mut(high.width);
    for col in 0..high.width {
      let h = i32::from(high.at(row, col));
      let lows = [i32::from(low.at(base, col)), i32::from(low.at(base + 1, col)), i32::from(low.at(base + 2, col))];
      even_row[col] = convolute(&filter.even, h, lows, 0) as i16;
      odd_row[col] = convolute(&filter.odd, h, lows, 0) as i16;
    }
  });
  out
}

/// Horizontal reconstruction: `low` and `high` into a plane twice as wide
/// as `high`. The last level clamps to 14 bits.
fn combine_low_high(low: &Plane, high: &Plane, descale: u32, clamp: bool) -> Plane {
  let mut out = Plane::new(2 * high.width, high.height);
  let cols = high.width;
  out.data.par_chunks_mut(2 * high.width).enumerate().for_each(|(row, dst)| {
    for col in 0..cols {
      let filter = if col == 0 {
        &FIRST
      } else if col + 1 < cols {
        &MIDDLE
      } else {
        &LAST
      };
      let base = (col as isize + filter.shift) as usize;
      let h = i32::from(high.at(row, col));
      let lows = [i32::from(low.at(row, base)), i32::from(low.at(row, base + 1)), i32::from(low.at(row, base + 2))];
      let mut even = convolute(&filter.even, h, lows, descale);
      let mut odd = convolute(&filter.odd, h, lows, descale);
      if clamp {
        even = even.clamp(0, (1 << 14) - 1);
        odd = odd.clamp(0, (1 << 14) - 1);
      }
      dst[2 * col] = even as i16;
      dst[2 * col + 1] = odd as i16;
    }
  });
  out
}

/// What a band holds and how it is coded.
#[derive(Debug, Clone, Copy)]
enum BandKind {
  Lowpass { precision: u16 },
  Highpass { quant: i16 },
}

/// A band's place and its coded bytes.
#[derive(Debug)]
struct BandSource<'a> {
  channel: usize,
  /// Wavelet level, 1 to 3; 3 is the smallest.
  level: usize,
  /// 0 the low pass band, 1 to 3 the high pass bands.
  band: usize,
  kind: BandKind,
  data: &'a [u8],
}

/// The parsed bitstream: every band of every channel.
#[derive(Debug)]
struct Stream<'a> {
  bands: Vec<BandSource<'a>>,
  /// The prescale of each channel's levels; index 0 unused.
  prescale: [[u16; NUM_LEVELS + 1]; NUM_CHANNELS],
}

/// Maps a subband number to its (level, band).
fn subband_place(subband: u16) -> (usize, usize) {
  match subband {
    0 => (3, 0),
    1..=3 => (3, usize::from(subband)),
    4..=6 => (2, usize::from(subband - 3)),
    _ => (1, usize::from(subband - 6)),
  }
}

/// Reads the tags of a VC-5 bitstream and finds its bands.
fn parse<'a>(src: &'a [u8], width: usize, height: usize, dims: &[(usize, usize); NUM_LEVELS + 1]) -> std::result::Result<Stream<'a>, String> {
  const ENDS_EARLY: &str = "VC-5: the bitstream ends early";
  let mut rd = ByteStream::new(src, Endian::Big);
  // The next `len` bytes of the bitstream.
  let take = move |rd: &mut ByteStream, len: usize| -> std::result::Result<&'a [u8], String> {
    let start = rd.get_pos();
    rd.consume_bytes(len).map_err(|_| ENDS_EARLY)?;
    Ok(&src[start..start + len])
  };
  let magic = take(&mut rd, 4)?;
  if magic != b"VC-5" {
    return Err("VC-5: not a VC-5 bitstream".to_string());
  }

  let mut stream = Stream {
    bands: Vec::with_capacity(NUM_CHANNELS * usize::from(NUM_SUBBANDS)),
    prescale: [[0; NUM_LEVELS + 1]; NUM_CHANNELS],
  };
  let mut channel = 0usize;
  let mut subband: Option<u16> = None;
  let mut precision: Option<u16> = None;
  let mut quant: Option<i16> = None;
  // Bit `band` of `valid[channel][level]` is set once that band is known.
  let mut valid = [[0u8; NUM_LEVELS + 1]; NUM_CHANNELS];

  let done = |valid: &[[u8; NUM_LEVELS + 1]; NUM_CHANNELS]| valid.iter().all(|ch| ch[1] == 0b1111);
  while !done(&valid) {
    let mut tag = rd.get_u16().map_err(|_| ENDS_EARLY)? as i16;
    let val = rd.get_u16().map_err(|_| ENDS_EARLY)?;
    let mut optional = tag < 0;
    if optional {
      tag = tag.wrapping_neg();
    }
    match tag {
      tag::CHANNEL_COUNT if val as usize != NUM_CHANNELS => return Err(format!("VC-5: {} channels, expected {}", val, NUM_CHANNELS)),
      tag::IMAGE_WIDTH if val as usize != width => return Err(format!("VC-5: width {} differs from the image's {}", val, width)),
      tag::IMAGE_HEIGHT if val as usize != height => return Err(format!("VC-5: height {} differs from the image's {}", val, height)),
      tag::IMAGE_FORMAT if val != IMAGE_FORMAT_RAW => return Err(format!("VC-5: image format {} is not RAW", val)),
      tag::SUBBAND_COUNT if val != NUM_SUBBANDS => return Err(format!("VC-5: {} subbands, expected {}", val, NUM_SUBBANDS)),
      tag::MAX_BITS_PER_COMPONENT if u32::from(val) != LOG_TABLE_BITS => return Err(format!("VC-5: {} bits per component", val)),
      tag::PATTERN_WIDTH | tag::PATTERN_HEIGHT if val != 2 => return Err(format!("VC-5: pattern size {} is not 2", val)),
      tag::COMPONENTS_PER_SAMPLE if val != 1 => return Err(format!("VC-5: {} components per sample", val)),
      tag::CHANNEL_COUNT
      | tag::IMAGE_WIDTH
      | tag::IMAGE_HEIGHT
      | tag::IMAGE_FORMAT
      | tag::SUBBAND_COUNT
      | tag::MAX_BITS_PER_COMPONENT
      | tag::PATTERN_WIDTH
      | tag::PATTERN_HEIGHT
      | tag::COMPONENTS_PER_SAMPLE => {}
      tag::LOWPASS_PRECISION => {
        if !(PRECISION_MIN..=PRECISION_MAX).contains(&val) {
          return Err(format!("VC-5: low pass precision {} is invalid", val));
        }
        precision = Some(val);
      }
      tag::CHANNEL_NUMBER => {
        if val as usize >= NUM_CHANNELS {
          return Err(format!("VC-5: channel number {} is invalid", val));
        }
        channel = usize::from(val);
      }
      tag::SUBBAND_NUMBER => {
        if val >= NUM_SUBBANDS {
          return Err(format!("VC-5: subband number {} is invalid", val));
        }
        subband = Some(val);
      }
      tag::QUANTIZATION => quant = Some(val as i16),
      tag::PRESCALE_SHIFT => {
        // Two bits a level, the largest level in the top bits of 14.
        for level in 1..=NUM_LEVELS {
          stream.prescale[channel][level] = (val >> (14 - 2 * (level - 1))) & 0x03;
        }
      }
      _ => {
        // A chunk, or an optional tag to pass over.
        let mut size = 0usize;
        if tag & tag::LARGE_CHUNK != 0 {
          size = ((tag as usize & 0xff) << 16) | usize::from(val);
        } else if tag & tag::SMALL_CHUNK != 0 {
          size = usize::from(val);
        }
        if tag & tag::LARGE_CODEBLOCK == tag::LARGE_CODEBLOCK {
          let data = take(&mut rd, size.saturating_mul(4))?;
          let sb = subband.take().ok_or("VC-5: a codeblock without a subband number")?;
          let (level, band) = subband_place(sb);
          if valid[channel][level] & (1 << band) != 0 {
            return Err(format!("VC-5: band {} of level {} of channel {} is coded twice", band, level, channel));
          }
          // Each band's length is checked here, so a short one is refused
          // before any band is allocated.
          let (w, h) = dims[level];
          let kind = if sb == 0 {
            let precision = precision.take().ok_or("VC-5: a low pass band without a precision")?;
            check_lowpass_len(data, w, h, precision)?;
            BandKind::Lowpass { precision }
          } else {
            check_highpass_len(data, w, h)?;
            BandKind::Highpass {
              quant: quant.take().ok_or("VC-5: a high pass band without a quantization")?,
            }
          };
          stream.bands.push(BandSource {
            channel,
            level,
            band,
            kind,
            data,
          });
          valid[channel][level] |= 1 << band;
          // A complete level is the low pass band of the next larger one.
          if valid[channel][level] == 0b1111 && level > 1 {
            valid[channel][level - 1] |= 1;
          }
          continue;
        }
        // The other large chunks are sections whose contents follow.
        if tag & tag::LARGE_CHUNK != 0 {
          optional = true;
          size = 0;
        }
        if !optional {
          return Err(format!("VC-5: unknown tag 0x{:04x}", tag as u16));
        }
        take(&mut rd, size.saturating_mul(4))?;
      }
    }
  }
  Ok(stream)
}

/// The bytes of a low pass band of `width` x `height` samples of
/// `precision` bits, padded to whole 64-bit words.
fn lowpass_len(width: usize, height: usize, precision: u16) -> usize {
  let bits = width.saturating_mul(height).saturating_mul(usize::from(precision));
  bits.div_ceil(64).saturating_mul(8)
}

/// Whether `data` holds a low pass band of `width` x `height` samples of
/// `precision` bits.
fn check_lowpass_len(data: &[u8], width: usize, height: usize, precision: u16) -> std::result::Result<(), String> {
  if lowpass_len(width, height, precision) > data.len() {
    return Err("VC-5: the low pass band is too short".to_string());
  }
  Ok(())
}

/// The low pass band: `precision` bits a sample, row by row.
fn decode_lowpass(data: &[u8], width: usize, height: usize, precision: u16) -> std::result::Result<Plane, String> {
  check_lowpass_len(data, width, height, precision)?;
  let mut plane = Plane::new(width, height);
  let mut rd = BitPumpMSB::new(data);
  for v in plane.data.iter_mut() {
    *v = rd.get_bits(u32::from(precision))? as i16;
  }
  Ok(plane)
}

/// The densest code of codebook 17: a run of 320 zeros in 13 bits, about
/// 197 samples a byte.
const DENSEST_RUN: usize = 320;
const DENSEST_RUN_BITS: usize = 13;
/// Bits of the end marker, the longest code.
const MARKER_BITS: usize = MAX_CODE_BITS as usize;

/// The fewest bytes a high pass band of `width` x `height` samples can
/// take: its samples coded as densely as the codebook allows, then the
/// end marker.
fn highpass_min_len(width: usize, height: usize) -> usize {
  let bits = width.saturating_mul(height).saturating_mul(DENSEST_RUN_BITS).div_ceil(DENSEST_RUN);
  bits.saturating_add(MARKER_BITS).div_ceil(8)
}

/// Whether `data` can hold a high pass band of `width` x `height`
/// samples.
fn check_highpass_len(data: &[u8], width: usize, height: usize) -> std::result::Result<(), String> {
  if highpass_min_len(width, height) > data.len() {
    return Err("VC-5: a high pass band is too short for its size".to_string());
  }
  Ok(())
}

/// A high pass band: runs of dequantized values, then the end marker.
fn decode_highpass(codes: &PrefixCode, data: &[u8], width: usize, height: usize, quant: i16) -> std::result::Result<Plane, String> {
  // The data bounds the band before anything is allocated.
  check_highpass_len(data, width, height)?;
  let mut plane = Plane::new(width, height);
  let mut rd = BitPumpMSB::new(data);
  let total = plane.data.len();
  let mut at = 0;
  while at < total {
    let (value, count) = codes.read_run(&mut rd)?;
    let value = value.checked_mul(quant).ok_or("VC-5: a value overflows its quantization")?;
    if count == 0 {
      return Err("VC-5: the end of a band inside it".to_string());
    }
    let end = at + count;
    if end > total {
      return Err("VC-5: a run past the end of its band".to_string());
    }
    plane.data[at..end].fill(value);
    at = end;
  }
  let (value, count) = codes.read_run(&mut rd)?;
  if value != MARKER_BAND_END || count != 0 {
    return Err("VC-5: no end marker after a band".to_string());
  }
  Ok(plane)
}

/// Inverse of the encoder's companding of the run values.
fn decompand(value: u16) -> i16 {
  let c = f64::from(value);
  let c = c + (c * c * c * 768.0) / (255.0 * 255.0 * 255.0);
  c.clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16
}

/// Bits of the codes the lookup table resolves at once.
const LUT_BITS: u32 = 12;
/// The longest code of codebook 17.
const MAX_CODE_BITS: u32 = 26;

/// The prefix code of codebook 17, decoding to (value, run length).
struct PrefixCode {
  /// For each `LUT_BITS` prefix: the code size and the entry, plus one;
  /// zero for a longer code.
  lut: Vec<(u8, u16)>,
  /// The codes longer than `LUT_BITS`, by size.
  long: Vec<HashMap<u32, u16>>,
  /// (decompanded value, run length) of each entry.
  entries: Vec<(i16, u16)>,
}

impl PrefixCode {
  fn new() -> Self {
    let mut lut = vec![(0u8, 0u16); 1 << LUT_BITS];
    let mut long = vec![HashMap::new(); MAX_CODE_BITS as usize + 1];
    let mut entries = Vec::with_capacity(TABLE17.len());
    for (i, &(size, bits, count, value)) in TABLE17.iter().enumerate() {
      let size = u32::from(size);
      if size <= LUT_BITS {
        let shift = LUT_BITS - size;
        let first = (bits << shift) as usize;
        for slot in &mut lut[first..first + (1 << shift)] {
          *slot = (size as u8, i as u16 + 1);
        }
      } else {
        long[size as usize].insert(bits, i as u16);
      }
      entries.push((decompand(value), count));
    }
    Self { lut, long, entries }
  }

  /// Reads one run: its signed value and its length. A band ends in the
  /// end marker, the longest code, so a valid band always has a whole
  /// code to peek: running out of data is an error.
  #[inline(always)]
  fn read_run(&self, rd: &mut impl BitPump) -> std::result::Result<(i16, usize), String> {
    const PAST_END: &str = "VC-5: a high pass band reads past its end";
    let peek = rd.peek_bits(MAX_CODE_BITS).map_err(|_| PAST_END)?;
    let (size, entry) = self.lut[(peek >> (MAX_CODE_BITS - LUT_BITS)) as usize];
    let (size, entry) = if entry != 0 {
      (u32::from(size), usize::from(entry - 1))
    } else {
      (LUT_BITS + 1..=MAX_CODE_BITS)
        .find_map(|size| self.long[size as usize].get(&(peek >> (MAX_CODE_BITS - size))).map(|e| (size, usize::from(*e))))
        .ok_or("VC-5: an invalid code")?
    };
    rd.consume_bits(size);
    let (mut value, count) = self.entries[entry];
    // A sign bit follows each value but zero, and but the end marker (the
    // only run of length zero), which ends the band's bits.
    if value != 0 && count != 0 && rd.get_bits(1).map_err(|_| PAST_END)? != 0 {
      value = -value;
    }
    Ok((value, usize::from(count)))
  }
}

/// Codebook 17 of the GoPro VC-5 codec: (code size in bits, code bits
/// right justified, run length, unsigned run value).
#[rustfmt::skip]
const TABLE17: [(u8, u32, u16, u16); 264] = [
  (1, 0x00000000, 1, 0), (2, 0x00000002, 1, 1), (3, 0x00000007, 1, 2), (5, 0x00000019, 1, 3),
  (6, 0x00000030, 1, 4), (6, 0x00000036, 1, 5), (7, 0x0000006f, 1, 8), (7, 0x00000063, 1, 6),
  (7, 0x00000069, 12, 0), (7, 0x0000006b, 1, 7), (8, 0x000000d1, 20, 0), (8, 0x000000d4, 1, 9),
  (8, 0x000000dc, 1, 10), (9, 0x00000189, 1, 11), (9, 0x0000018a, 32, 0), (9, 0x000001a0, 1, 12),
  (9, 0x000001ab, 1, 13), (10, 0x00000377, 1, 18), (10, 0x00000310, 1, 14), (10, 0x00000316, 1, 15),
  (10, 0x00000343, 60, 0), (10, 0x00000354, 1, 16), (10, 0x00000375, 1, 17), (11, 0x00000623, 1, 19),
  (11, 0x00000684, 1, 20), (11, 0x00000685, 100, 0), (11, 0x000006ab, 1, 21), (11, 0x000006ec, 1, 22),
  (12, 0x00000ddb, 1, 29), (12, 0x00000c5c, 1, 24), (12, 0x00000c5e, 1, 25), (12, 0x00000c44, 1, 23),
  (12, 0x00000d55, 1, 26), (12, 0x00000dd1, 1, 27), (12, 0x00000dd3, 1, 28), (13, 0x00001bb5, 1, 35),
  (13, 0x0000188b, 1, 30), (13, 0x000018bb, 1, 31), (13, 0x000018bf, 180, 0), (13, 0x00001aa8, 1, 32),
  (13, 0x00001ba0, 1, 33), (13, 0x00001ba5, 320, 0), (13, 0x00001ba4, 1, 34), (14, 0x00003115, 1, 36),
  (14, 0x00003175, 1, 37), (14, 0x0000317d, 1, 38), (14, 0x00003553, 1, 39), (14, 0x00003768, 1, 40),
  (15, 0x00006e87, 1, 46), (15, 0x00006ed3, 1, 47), (15, 0x000062e8, 1, 42), (15, 0x000062f8, 1, 43),
  (15, 0x00006228, 1, 41), (15, 0x00006aa4, 1, 44), (15, 0x00006e85, 1, 45), (16, 0x0000c453, 1, 48),
  (16, 0x0000c5d3, 1, 49), (16, 0x0000c5f3, 1, 50), (16, 0x0000dda4, 1, 53), (16, 0x0000dd08, 1, 51),
  (16, 0x0000dd0c, 1, 52), (17, 0x0001bb4b, 1, 61), (17, 0x0001bb4a, 1, 60), (17, 0x00018ba5, 1, 55),
  (17, 0x00018be5, 1, 56), (17, 0x0001aa95, 1, 57), (17, 0x0001aa97, 1, 58), (17, 0x000188a4, 1, 54),
  (17, 0x0001ba13, 1, 59), (18, 0x00031748, 1, 62), (18, 0x000317c8, 1, 63), (18, 0x00035528, 1, 64),
  (18, 0x0003552c, 1, 65), (18, 0x00037424, 1, 66), (18, 0x00037434, 1, 67), (18, 0x00037436, 1, 68),
  (19, 0x00062294, 1, 69), (19, 0x00062e92, 1, 70), (19, 0x00062f92, 1, 71), (19, 0x0006aa52, 1, 72),
  (19, 0x0006aa5a, 1, 73), (19, 0x0006e86a, 1, 75), (19, 0x0006e86e, 1, 76), (19, 0x0006e84a, 1, 74),
  (20, 0x000c452a, 1, 77), (20, 0x000c5d27, 1, 78), (20, 0x000c5f26, 1, 79), (20, 0x000d54a6, 1, 80),
  (20, 0x000d54b6, 1, 81), (20, 0x000dd096, 1, 82), (20, 0x000dd0d6, 1, 83), (20, 0x000dd0de, 1, 84),
  (21, 0x00188a56, 1, 85), (21, 0x0018ba4d, 1, 86), (21, 0x0018be4e, 1, 87), (21, 0x0018be4f, 1, 88),
  (21, 0x001aa96e, 1, 89), (21, 0x001ba12e, 1, 90), (21, 0x001ba12f, 1, 91), (21, 0x001ba1af, 1, 92),
  (21, 0x001ba1bf, 1, 93), (22, 0x0037435d, 1, 99), (22, 0x0037437d, 1, 100), (22, 0x00317498, 1, 94),
  (22, 0x0035529c, 1, 95), (22, 0x0035529d, 1, 96), (22, 0x003552de, 1, 97), (22, 0x003552df, 1, 98),
  (23, 0x0062e933, 1, 102), (23, 0x0062295d, 1, 101), (23, 0x006aa53d, 1, 103), (23, 0x006aa53f, 1, 105),
  (23, 0x006aa53e, 1, 104), (23, 0x006e86b9, 1, 106), (23, 0x006e86f8, 1, 107), (24, 0x00d54a79, 1, 111),
  (24, 0x00c5d265, 1, 109), (24, 0x00c452b8, 1, 108), (24, 0x00dd0d71, 1, 113), (24, 0x00d54a78, 1, 110),
  (24, 0x00dd0d70, 1, 112), (24, 0x00dd0df2, 1, 114), (24, 0x00dd0df3, 1, 115), (25, 0x0188a5f6, 1, 225),
  (25, 0x0188a5f5, 1, 189), (25, 0x0188a5f4, 1, 188), (25, 0x0188a5f3, 1, 203), (25, 0x0188a5f2, 1, 202),
  (25, 0x0188a5f1, 1, 197), (25, 0x0188a5f0, 1, 207), (25, 0x0188a5ef, 1, 169), (25, 0x0188a5ee, 1, 223),
  (25, 0x0188a5ed, 1, 159), (25, 0x0188a5aa, 1, 235), (25, 0x0188a5e3, 1, 152), (25, 0x0188a5df, 1, 192),
  (25, 0x0188a589, 1, 179), (25, 0x0188a5dd, 1, 201), (25, 0x0188a578, 1, 172), (25, 0x0188a5e0, 1, 149),
  (25, 0x0188a588, 1, 178), (25, 0x0188a5d6, 1, 120), (25, 0x0188a5db, 1, 219), (25, 0x0188a5e1, 1, 150),
  (25, 0x0188a587, 1, 127), (25, 0x0188a59a, 1, 211), (25, 0x0188a5c4, 1, 125), (25, 0x0188a5ec, 1, 158),
  (25, 0x0188a586, 1, 247), (25, 0x0188a573, 1, 238), (25, 0x0188a59c, 1, 163), (25, 0x0188a5c8, 1, 228),
  (25, 0x0188a5fb, 1, 183), (25, 0x0188a5a1, 1, 217), (25, 0x0188a5eb, 1, 168), (25, 0x0188a5a8, 1, 122),
  (25, 0x0188a584, 1, 128), (25, 0x0188a5d2, 1, 249), (25, 0x0188a599, 1, 187), (25, 0x0188a598, 1, 186),
  (25, 0x0188a583, 1, 136), (25, 0x018ba4c9, 1, 181), (25, 0x0188a5d0, 1, 255), (25, 0x0188a594, 1, 230),
  (25, 0x0188a582, 1, 135), (25, 0x0188a5cb, 1, 233), (25, 0x0188a5d8, 1, 222), (25, 0x0188a5e7, 1, 145),
  (25, 0x0188a581, 1, 134), (25, 0x0188a5ea, 1, 167), (25, 0x0188a5a9, 1, 248), (25, 0x0188a5a6, 1, 209),
  (25, 0x0188a580, 1, 243), (25, 0x0188a5a0, 1, 216), (25, 0x0188a59d, 1, 164), (25, 0x0188a5c3, 1, 140),
  (25, 0x0188a57f, 1, 157), (25, 0x0188a5c0, 1, 239), (25, 0x0188a5de, 1, 191), (25, 0x0188a5d4, 1, 251),
  (25, 0x0188a57e, 1, 156), (25, 0x0188a5c2, 1, 139), (25, 0x0188a592, 1, 242), (25, 0x0188a5cd, 1, 133),
  (25, 0x0188a57d, 1, 162), (25, 0x0188a5a3, 1, 213), (25, 0x0188a5e8, 1, 165), (25, 0x0188a5a2, 1, 212),
  (25, 0x0188a57c, 1, 227), (25, 0x0188a58e, 1, 198), (25, 0x0188a5b3, 1, 236), (25, 0x0188a5b2, 1, 234),
  (25, 0x0188a5b1, 1, 117), (25, 0x0188a5b0, 1, 215), (25, 0x0188a5af, 1, 124), (25, 0x0188a5ae, 1, 123),
  (25, 0x0188a5ad, 1, 254), (25, 0x0188a5ac, 1, 253), (25, 0x0188a5ab, 1, 148), (25, 0x0188a5da, 1, 218),
  (25, 0x0188a5e4, 1, 146), (25, 0x0188a5e5, 1, 147), (25, 0x0188a5d9, 1, 224), (25, 0x0188a5b5, 1, 143),
  (25, 0x0188a5bc, 1, 184), (25, 0x0188a5bd, 1, 185), (25, 0x0188a5e9, 1, 166), (25, 0x0188a5cc, 1, 132),
  (25, 0x0188a585, 1, 129), (25, 0x0188a5d3, 1, 250), (25, 0x0188a5e2, 1, 151), (25, 0x0188a595, 1, 119),
  (25, 0x0188a596, 1, 193), (25, 0x0188a5b8, 1, 176), (25, 0x0188a590, 1, 245), (25, 0x0188a5c9, 1, 229),
  (25, 0x0188a5a4, 1, 206), (25, 0x0188a5e6, 1, 144), (25, 0x0188a5a5, 1, 208), (25, 0x0188a5ce, 1, 137),
  (25, 0x0188a5bf, 1, 241), (25, 0x0188a572, 1, 237), (25, 0x0188a59b, 1, 190), (25, 0x0188a5be, 1, 240),
  (25, 0x0188a5c7, 1, 131), (25, 0x0188a5ca, 1, 232), (25, 0x0188a5d5, 1, 252), (25, 0x0188a57b, 1, 171),
  (25, 0x0188a58d, 1, 205), (25, 0x0188a58c, 1, 204), (25, 0x0188a58b, 1, 118), (25, 0x0188a58a, 1, 214),
  (25, 0x018ba4c8, 1, 180), (25, 0x0188a5c5, 1, 126), (25, 0x0188a5fa, 1, 182), (25, 0x0188a5bb, 1, 175),
  (25, 0x0188a5c1, 1, 141), (25, 0x0188a5cf, 1, 138), (25, 0x0188a5b9, 1, 177), (25, 0x0188a5b6, 1, 153),
  (25, 0x0188a597, 1, 194), (25, 0x0188a5fe, 1, 160), (25, 0x0188a5d7, 1, 121), (25, 0x0188a5ba, 1, 174),
  (25, 0x0188a591, 1, 246), (25, 0x0188a5c6, 1, 130), (25, 0x0188a5dc, 1, 200), (25, 0x0188a57a, 1, 170),
  (25, 0x0188a59f, 1, 221), (25, 0x0188a5f9, 1, 196), (25, 0x0188a5b4, 1, 142), (25, 0x0188a5a7, 1, 210),
  (25, 0x0188a58f, 1, 199), (25, 0x0188a5fd, 1, 155), (25, 0x0188a5b7, 1, 154), (25, 0x0188a593, 1, 244),
  (25, 0x0188a59e, 1, 220), (25, 0x0188a5f8, 1, 195), (25, 0x0188a5ff, 1, 161), (25, 0x0188a5fc, 1, 231),
  (25, 0x0188a579, 1, 173), (25, 0x0188a5f7, 1, 226), (26, 0x03114ba2, 1, 116), (26, 0x03114ba3, 0, 1),
];

#[cfg(test)]
mod tests {
  use super::*;
  use crate::RawImageData;
  use crate::decoders::RawDecodeParams;
  use crate::formats::tiff::GenericTiffReader;
  use crate::formats::tiff::reader::TiffReader;
  use crate::rawsource::RawSource;

  // A 128x96 synthetic mosaic (a gradient with noise, a clipped block and a
  // dark band) encoded by GoPro's gpr_tools as a GPR file, and the VC-5
  // bitstream of its raw tile. The camera tags are gpr_tools' defaults.
  const SYNTH_GPR: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/data/testdata/vc5/synth.gpr"));
  const SYNTH_VC5: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/data/testdata/vc5/synth.vc5"));
  const SYNTH_WIDTH: usize = 128;
  const SYNTH_HEIGHT: usize = 96;
  // MD5 of the little endian samples gpr_tools decodes the file to.
  const SYNTH_MD5: &str = "274a969de8da63dac7e7de9f3d33ecd7";

  fn decode_stream(src: &[u8], phase: Vc5Phase, width: usize, height: usize) -> std::result::Result<Vec<u16>, String> {
    let dc = Vc5Decompressor::new(16383, phase)?;
    let mut out = vec![0u16; width * height];
    dc.decompress(src, &mut out, width, height)?;
    Ok(out)
  }

  fn md5_of(samples: &[u16]) -> String {
    let bytes: Vec<u8> = samples.iter().flat_map(|v| v.to_le_bytes()).collect();
    hex::encode(md5::compute(bytes).0)
  }

  #[test]
  fn decodes_like_the_gopro_codec() {
    let out = decode_stream(SYNTH_VC5, Vc5Phase::Rggb, SYNTH_WIDTH, SYNTH_HEIGHT).unwrap();
    assert_eq!(md5_of(&out), SYNTH_MD5);
  }

  #[test]
  fn decodes_a_gpr_file() {
    let image = crate::decode(&RawSource::new_from_slice(SYNTH_GPR), &RawDecodeParams::default()).unwrap();
    assert_eq!((image.width, image.height, image.cpp), (SYNTH_WIDTH, SYNTH_HEIGHT, 1));
    assert_eq!(image.camera.cfa.name, "RGGB");
    match &image.data {
      RawImageData::Integer(samples) => assert_eq!(md5_of(samples), SYNTH_MD5),
      RawImageData::Float(_) => panic!("VC-5 decodes to integers"),
    }
  }

  #[test]
  fn gbrg_moves_the_pattern_down_a_row() {
    let rggb = decode_stream(SYNTH_VC5, Vc5Phase::Rggb, SYNTH_WIDTH, SYNTH_HEIGHT).unwrap();
    let gbrg = decode_stream(SYNTH_VC5, Vc5Phase::Gbrg, SYNTH_WIDTH, SYNTH_HEIGHT).unwrap();
    let at = |v: &[u16], row: usize, col: usize| v[row * SYNTH_WIDTH + col];
    for row in (0..SYNTH_HEIGHT).step_by(2) {
      for col in (0..SYNTH_WIDTH).step_by(2) {
        // R G1 / G2 B becomes G1 B / R G2.
        assert_eq!(at(&gbrg, row, col), at(&rggb, row, col + 1));
        assert_eq!(at(&gbrg, row, col + 1), at(&rggb, row + 1, col + 1));
        assert_eq!(at(&gbrg, row + 1, col), at(&rggb, row, col));
        assert_eq!(at(&gbrg, row + 1, col + 1), at(&rggb, row + 1, col));
      }
    }
  }

  #[test]
  fn a_wrong_size_is_an_error() {
    assert!(decode_stream(SYNTH_VC5, Vc5Phase::Rggb, SYNTH_WIDTH + 2, SYNTH_HEIGHT).is_err());
    assert!(decode_stream(SYNTH_VC5, Vc5Phase::Rggb, SYNTH_WIDTH, SYNTH_HEIGHT - 2).is_err());
    assert!(decode_stream(SYNTH_VC5, Vc5Phase::Rggb, 7, 8).is_err());
    assert!(decode_stream(SYNTH_VC5, Vc5Phase::Rggb, 32, 32).is_err(), "too small for three levels");
  }

  #[test]
  fn the_output_must_be_the_whole_image() {
    let dc = Vc5Decompressor::new(16383, Vc5Phase::Rggb).unwrap();
    let mut out = vec![0u16; SYNTH_WIDTH * (SYNTH_HEIGHT - 2)];
    assert!(dc.decompress(SYNTH_VC5, &mut out, SYNTH_WIDTH, SYNTH_HEIGHT).is_err());
  }

  #[test]
  fn a_damaged_stream_is_an_error_not_a_panic() {
    for len in [0, 3, 4, 100, SYNTH_VC5.len() / 2, SYNTH_VC5.len() - 1] {
      assert!(
        decode_stream(&SYNTH_VC5[..len], Vc5Phase::Rggb, SYNTH_WIDTH, SYNTH_HEIGHT).is_err(),
        "{} bytes",
        len
      );
    }
    // Flipped bits may decode to other pixels, but must not panic.
    for at in (0..SYNTH_VC5.len()).step_by(7) {
      for bit in [0, 3, 7] {
        let mut damaged = SYNTH_VC5.to_vec();
        damaged[at] ^= 1 << bit;
        let _ = decode_stream(&damaged, Vc5Phase::Rggb, SYNTH_WIDTH, SYNTH_HEIGHT);
      }
    }
  }

  #[test]
  fn white_level_is_checked() {
    assert!(Vc5Decompressor::new(0, Vc5Phase::Rggb).is_err());
    assert!(Vc5Decompressor::new(65536, Vc5Phase::Rggb).is_err());
    assert!(Vc5Decompressor::new(65535, Vc5Phase::Rggb).is_ok());
  }

  #[test]
  fn log_table_spans_the_output_bits() {
    for bits in [12, 14, 16] {
      let table = log_table(bits);
      assert_eq!(table.len(), 4096);
      assert_eq!(table[0], 0);
      assert_eq!(u32::from(table[4095]), (1 << bits) - 1);
      assert!(table.windows(2).all(|w| w[0] <= w[1]));
    }
  }

  #[test]
  fn decompand_inverts_the_encoder_curve() {
    assert_eq!(decompand(0), 0);
    assert_eq!(decompand(1), 1);
    assert_eq!(decompand(255), 1023);
    for v in 0..=255u16 {
      assert!(decompand(v + 1) > decompand(v));
    }
  }

  #[test]
  fn every_code_decodes_to_its_entry() {
    let codes = PrefixCode::new();
    for &(size, bits, count, value) in TABLE17.iter() {
      for sign in [0u32, 1] {
        // The code, then the sign bit, then ones.
        let signed = value != 0 && count != 0;
        let (word, len) = if signed {
          ((u64::from(bits) << 1) | u64::from(sign), u32::from(size) + 1)
        } else {
          (u64::from(bits), u32::from(size))
        };
        let word = (word << (64 - len)) | ((1u64 << (64 - len)) - 1);
        let bytes = word.to_be_bytes();
        let mut rd = BitPumpMSB::new(&bytes);
        let (got, run) = codes.read_run(&mut rd).unwrap();
        let expected = if signed && sign == 1 { -decompand(value) } else { decompand(value) };
        assert_eq!((got, run), (expected, usize::from(count)), "code {:x} of {} bits", bits, size);
        // Exactly the code and its sign were read: the ones are left.
        assert_eq!(rd.get_bits(32), Ok(u32::MAX));
        assert_eq!(rd.get_bits(32 - len), Ok((1 << (32 - len)) - 1));
        assert!(rd.get_bits(1).is_err());
      }
    }
  }

  #[test]
  fn no_code_is_denser_than_the_densest_run() {
    // A code's bits, with its sign bit, against the samples it stands for.
    for &(size, bits, count, value) in TABLE17.iter() {
      let size = usize::from(size) + usize::from(value != 0 && count != 0);
      assert!(usize::from(count) * DENSEST_RUN_BITS <= DENSEST_RUN * size, "code {:x}", bits);
    }
    assert!(TABLE17.contains(&(DENSEST_RUN_BITS as u8, 0x1ba5, DENSEST_RUN as u16, 0)));
    assert_eq!(TABLE17.iter().map(|e| e.0).max(), Some(MARKER_BITS as u8));
  }

  #[test]
  fn a_band_of_the_densest_runs_fits_the_bound() {
    // Ten runs of 320 zeros and the end marker: 156 bits, 20 bytes, the
    // fewest a 320x10 band can take.
    let mut bits: Vec<bool> = Vec::new();
    let mut push = |code: u32, len: usize| bits.extend((0..len).rev().map(|i| code >> i & 1 != 0));
    for _ in 0..10 {
      push(0x1ba5, DENSEST_RUN_BITS);
    }
    push(0x03114ba3, MARKER_BITS);
    let data: Vec<u8> = bits
      .chunks(8)
      .map(|byte| byte.iter().enumerate().fold(0, |b, (i, &bit)| b | u8::from(bit) << (7 - i)))
      .collect();
    assert_eq!(data.len(), 20);
    assert_eq!(highpass_min_len(320, 10), data.len());
    let plane = decode_highpass(&PrefixCode::new(), &data, 320, 10, 1).unwrap();
    assert!(plane.data.iter().all(|&v| v == 0));
    assert!(check_highpass_len(&data[1..], 320, 10).is_err());
  }

  #[test]
  fn a_large_image_is_refused_before_it_is_allocated() {
    // Within VC-5's 16-bit sizes, but over MAX_PIXELS.
    assert!(check_size(12000, 9000).unwrap_err().contains("too large"));
    assert!(check_size(65534, 65534).unwrap_err().contains("too large"));
    assert!(check_size(5568, 4176).is_ok());
  }

  #[test]
  fn a_stream_shorter_than_its_size_allows_is_refused() {
    let dims = check_size(SYNTH_WIDTH, SYNTH_HEIGHT).unwrap();
    assert!(min_stream_len(&dims) <= SYNTH_VC5.len());
    // 100 MP needs at least the low pass bands at eight bits: megabytes.
    let dims = check_size(10000, 10000).unwrap();
    assert!(min_stream_len(&dims) > 1_000_000, "{}", min_stream_len(&dims));
  }

  /// Sets `value` in the LONG or SHORT entry `tag` of the synthetic GPR's
  /// raw IFD, the SubIFD of IFD0.
  fn set_raw_tag(gpr: &mut [u8], tag: u16, value: u32) {
    let u16_at = |gpr: &[u8], at: usize| usize::from(u16::from_le_bytes([gpr[at], gpr[at + 1]]));
    let u32_at = |gpr: &[u8], at: usize| u32::from_le_bytes(gpr[at..at + 4].try_into().unwrap()) as usize;
    let entry = |gpr: &[u8], ifd: usize, tag: u16| {
      (0..u16_at(gpr, ifd))
        .map(|i| ifd + 2 + 12 * i)
        .find(|&at| u16_at(gpr, at) == usize::from(tag))
        .unwrap()
    };
    let ifd0 = u32_at(gpr, 4);
    let raw = u32_at(gpr, entry(gpr, ifd0, 330) + 8);
    let at = entry(gpr, raw, tag);
    match u16_at(gpr, at + 2) {
      3 => gpr[at + 8..at + 10].copy_from_slice(&(value as u16).to_le_bytes()),
      4 => gpr[at + 8..at + 12].copy_from_slice(&value.to_le_bytes()),
      t => panic!("tag {} is of type {}", tag, t),
    }
  }

  fn set_raw_size(gpr: &mut [u8], width: u32, height: u32) {
    for (tag, value) in [(256, width), (257, height), (322, width), (323, height)] {
      set_raw_tag(gpr, tag, value);
    }
  }

  #[test]
  fn more_than_one_sample_a_pixel_is_refused() {
    let mut gpr = SYNTH_GPR.to_vec();
    set_raw_tag(&mut gpr, 277, 3);
    // rawler's DNG decoder refuses it too, by its black levels: the
    // decompressor is asked directly.
    let tiff = GenericTiffReader::new_with_buffer(&gpr, 0, 0, None).unwrap();
    let ifd = tiff.find_ifds_with_tag(TiffCommonTag::TileOffsets)[0];
    let err = decompress_vc5(&RawSource::new_from_slice(&gpr), ifd, 14, false).err().unwrap();
    assert!(err.to_string().contains("samples per pixel"), "{}", err);
  }

  #[test]
  fn a_gpr_declaring_a_huge_tile_is_refused_before_it_is_allocated() {
    let mut gpr = SYNTH_GPR.to_vec();
    set_raw_size(&mut gpr, 65534, 65534);
    let err = crate::decode(&RawSource::new_from_slice(&gpr), &RawDecodeParams::default()).unwrap_err();
    assert!(err.to_string().contains("VC-5: an image of 65534x65534 is too large"), "{}", err);
    // Under the cap, but with far less data than such an image takes.
    set_raw_size(&mut gpr, 8000, 6000);
    let err = crate::decode(&RawSource::new_from_slice(&gpr), &RawDecodeParams::default()).unwrap_err();
    assert!(err.to_string().contains("VC-5: 3424 bytes are too few"), "{}", err);
  }

  #[test]
  fn a_short_high_pass_band_is_refused_before_it_is_allocated() {
    let codes = PrefixCode::new();
    // A few bytes claiming the largest band: refused by size, not by
    // running out of data after allocating it.
    let err = decode_highpass(&codes, &[0u8; 16], 32767, 32767, 1).unwrap_err();
    assert!(err.contains("too short"), "{}", err);
  }

  #[test]
  fn a_high_pass_band_stops_where_its_data_does() {
    let codes = PrefixCode::new();
    // 64 bytes pass the bound for 100x100, and zeros past them would
    // decode as runs of one: the reader running out ends the band.
    let err = decode_highpass(&codes, &[0u8; 64], 100, 100, 1).unwrap_err();
    assert!(err.contains("past its end"), "{}", err);
  }

  #[test]
  fn a_short_low_pass_band_is_refused_by_parse() {
    // Find the first codeblock, the low pass band of channel 0, and take
    // a word off its size.
    let mut stream = SYNTH_VC5.to_vec();
    let mut at = 4;
    loop {
      let tag = i16::from_be_bytes([stream[at], stream[at + 1]]).wrapping_abs();
      let val = usize::from(u16::from_be_bytes([stream[at + 2], stream[at + 3]]));
      if tag & tag::LARGE_CODEBLOCK == tag::LARGE_CODEBLOCK {
        let size = (val - 1) as u16;
        stream[at + 2..at + 4].copy_from_slice(&size.to_be_bytes());
        break;
      }
      at += 4;
      if tag & tag::LARGE_CHUNK == 0 && tag & tag::SMALL_CHUNK != 0 {
        at += val * 4;
      }
    }
    let dims = level_dims(SYNTH_WIDTH, SYNTH_HEIGHT);
    let err = parse(&stream, SYNTH_WIDTH, SYNTH_HEIGHT, &dims).unwrap_err();
    assert!(err.contains("low pass band is too short"), "{}", err);
  }

  #[test]
  fn subbands_map_to_levels_and_bands() {
    let places: Vec<(usize, usize)> = (0..NUM_SUBBANDS).map(subband_place).collect();
    assert_eq!(places, [(3, 0), (3, 1), (3, 2), (3, 3), (2, 1), (2, 2), (2, 3), (1, 1), (1, 2), (1, 3)]);
  }

  #[test]
  fn levels_halve_and_round_up() {
    assert_eq!(level_dims(5568, 4176), [(2784, 2088), (1392, 1044), (696, 522), (348, 261)]);
    assert_eq!(level_dims(100, 50), [(50, 25), (25, 13), (13, 7), (7, 4)]);
  }

  #[test]
  fn phases() {
    assert_eq!(Vc5Phase::from_colors([0, 1, 1, 2]), Some(Vc5Phase::Rggb));
    assert_eq!(Vc5Phase::from_colors([1, 2, 0, 1]), Some(Vc5Phase::Gbrg));
    assert_eq!(Vc5Phase::from_colors([2, 1, 1, 0]), None);
  }
}
