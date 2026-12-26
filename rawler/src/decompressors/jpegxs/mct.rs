// SPDX-License-Identifier: LGPL-2.1
// Copyright 2026
//
// `inverse_star_tetrix` and its helpers are adapted from ticoraw's
// `crates/ticoraw/src/mct.rs`:
//
//   Copyright (c) Luka Jovanovic
//
//   Permission is hereby granted, free of charge, to any person obtaining a copy
//   of this software and associated documentation files (the "Software"), to deal
//   in the Software without restriction, including without limitation the rights
//   to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//   copies of the Software, and to permit persons to whom the Software is
//   furnished to do so, subject to the following conditions:
//
//   The above copyright notice and this permission notice shall be included in all
//   copies or substantial portions of the Software.
//
//   THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//   IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//   FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//   AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//   LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//   OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//   SOFTWARE.

//! Output stage of the Nikon "High Efficiency" NEF decoder: inverse colour
//! transform, transfer curve, and CFA mosaic assembly.
//!
//! The four decoded planes are a star-tetrix decorrelation of the Bayer
//! channels in `(Y, Cr, Δ, Cb)` order, even though the header declares
//! `Cpih = 0` and omits `CTS`/`CRG`. The lifting steps follow ISO/IEC 21122-1
//! Annex F with `e1 = e2 = 0`, no chroma gains, and Nikon's quad layout:
//! `Cr` on red, `Y` on red-row green, `Δ` on blue-row green, and `Cb` on blue
//! (Table F.10 swaps `Y` and `Δ`).
//!
//! Samples are companded via two quadratics meeting at a knee, with parameters
//! stored in the `PIH` vendor payload ([`Curve`]) instead of an `NLT` marker.
//! Below the knee the quadratic is negated so values below black are preserved.
//!
//! Geometry, boundary reflection, and curve arithmetic follow ticoraw
//! (`docs/FORMAT.md`, MIT OR Apache-2.0) and LibRaw (`src/decoders/nikonhe.cpp`,
//! LGPL-2.1 OR CDDL-1.0).

use super::header::Curve;
use super::header::Header;
use crate::Result;
use rayon::prelude::*;

/// Component plane with edge-clamped indexing (symmetric mosaic reflection
/// maps out-of-bounds neighbours to the nearest same-component sample).
#[derive(Clone, Copy)]
struct Plane<'a> {
  data: &'a [i32],
  w: usize,
  h: usize,
}

impl Plane<'_> {
  #[inline]
  fn at(&self, y: isize, x: isize) -> i32 {
    let y = y.clamp(0, self.h as isize - 1) as usize;
    let x = x.clamp(0, self.w as isize - 1) as usize;
    self.data[y * self.w + x]
  }
}

/// Adds `f(y, x)` to every sample of `target` in parallel using wrapping arithmetic.
fn lift(target: &mut [i32], w: usize, f: impl Fn(isize, isize) -> i32 + Sync) {
  target.par_chunks_exact_mut(w).enumerate().for_each(|(y, row)| {
    for (x, v) in row.iter_mut().enumerate() {
      *v = v.wrapping_add(f(y as isize, x as isize));
    }
  });
}

#[inline]
fn sum4(a: i32, b: i32, c: i32, d: i32) -> i32 {
  a.wrapping_add(b).wrapping_add(c).wrapping_add(d)
}

/// Inverse star-tetrix transform in place on codestream-order planes
/// `(Y, Cr, Δ, Cb)`, producing `(G1, R, G2, B)`.
fn inverse_star_tetrix(planes: &mut [Vec<i32>; 4], w: usize, h: usize) {
  let [yp, rp, dp, bp] = planes;
  // Average step: Y -= avg(diagonal Δ) / 2.
  {
    let d = Plane { data: dp, w, h };
    lift(yp, w, |y, x| -(sum4(d.at(y - 1, x), d.at(y - 1, x + 1), d.at(y, x), d.at(y, x + 1)) >> 3));
  }
  // Delta step: Δ += avg(diagonal Y).
  {
    let g = Plane { data: yp, w, h };
    lift(dp, w, |y, x| sum4(g.at(y, x - 1), g.at(y, x), g.at(y + 1, x - 1), g.at(y + 1, x)) >> 2);
  }
  // Y step: greens -= avg(orthogonal chroma) / 2.
  {
    let r = Plane { data: rp, w, h };
    let b = Plane { data: bp, w, h };
    lift(yp, w, |y, x| -(sum4(r.at(y, x), r.at(y, x + 1), b.at(y - 1, x), b.at(y, x)) >> 3));
    lift(dp, w, |y, x| -(sum4(b.at(y, x - 1), b.at(y, x), r.at(y, x), r.at(y + 1, x)) >> 3));
  }
  // Chroma step: R and B += avg(orthogonal greens).
  {
    let g = Plane { data: yp, w, h };
    let d = Plane { data: dp, w, h };
    lift(rp, w, |y, x| sum4(g.at(y, x - 1), g.at(y, x), d.at(y - 1, x), d.at(y, x)) >> 2);
    lift(bp, w, |y, x| sum4(d.at(y, x), d.at(y, x + 1), g.at(y, x), g.at(y + 1, x)) >> 2);
  }
}

/// Applies the transfer curve to one zero-centred coded sample (carrying its
/// `Fq` fractional bits) and returns a 14-bit raw value.
///
/// Re-centres `v` into `[0, 65535]`. Above the knee, scales by `gain` (Q16)
/// and squares; below, negates the square. Combines the `>> 16` and `>> 2`
/// half-up roundings into a single `>> 18` shift.
#[inline]
fn decompand(v: i32, curve: &Curve) -> u16 {
  let d = (v as i64 + 32768).clamp(0, 65535) - curve.knee;
  let q = if d < 0 {
    -(d * d)
  } else {
    let s = (d * curve.gain + 32768) >> 16;
    s * s
  };
  ((q + (curve.offset << 16) + 32768 + 131072) >> 18).clamp(0, 16383) as u16
}

/// Builds a 64K lookup table mapping re-centred 16-bit coded samples to 14-bit raw values.
fn curve_table(curve: &Curve) -> Vec<u16> {
  (i32::from(i16::MIN)..=i32::from(i16::MAX)).map(|v| decompand(v, curve)).collect()
}

/// Runs inverse star-tetrix, applies the transfer curve, and writes the
/// `2w` x `2h` RGGB mosaic.
pub fn assemble(planes: Vec<Vec<i32>>, header: &Header, mosaic: &mut [u16]) -> Result<()> {
  let (w, h) = (header.plane_width(), header.plane_height());
  let mut planes: [Vec<i32>; 4] = planes
    .try_into()
    .map_err(|p: Vec<Vec<i32>>| decoder_error!("JPEG XS: the star-tetrix inverse needs 4 planes, got {}", p.len()))?;

  // Coded width is Bw - 2 (two guard bits) and must match the 16->14 bit curve.
  let depths: Vec<u8> = header.components.iter().map(|c| c.bit_depth).collect();
  if depths != [Curve::RAW_DEPTH; 4] || header.bw != Curve::CODED_DEPTH + 2 {
    return Err(decoder_error!(
      "JPEG XS: output stage requires 4x14-bit components with Bw = 18, got {:?} with Bw = {}",
      depths,
      header.bw
    ));
  }
  if w == 0 || h == 0 || planes.iter().any(|p| p.len() != w * h) || mosaic.len() != 4 * w * h {
    return Err(decoder_error!("JPEG XS: planes do not match the {}x{} component grid", w, h));
  }

  inverse_star_tetrix(&mut planes, w, h);

  let [g1, r, g2, b] = planes;
  interleave(&[r, g1, g2, b], w, &curve_table(&header.curve), mosaic);
  Ok(())
}

/// Interleaves the four Bayer quad planes `(R, G1, G2, B)` into `mosaic`,
/// mapping each sample through the 64K `table` (clamped to `i16::MIN..=i16::MAX`).
fn interleave(planes: &[Vec<i32>; 4], w: usize, table: &[u16], mosaic: &mut [u16]) {
  debug_assert_eq!(table.len(), 1 << 16);
  let lookup = |v: i32| table[(v.clamp(i16::MIN.into(), i16::MAX.into()) - i32::from(i16::MIN)) as usize];
  mosaic.par_chunks_exact_mut(4 * w).enumerate().for_each(|(y, rows)| {
    let (top, bottom) = rows.split_at_mut(2 * w);
    let row = y * w..(y + 1) * w;
    let [p0, p1, p2, p3] = planes.each_ref().map(|plane| &plane[row.clone()]);
    for x in 0..w {
      top[2 * x] = lookup(p0[x]);
      top[2 * x + 1] = lookup(p1[x]);
      bottom[2 * x] = lookup(p2[x]);
      bottom[2 * x + 1] = lookup(p3[x]);
    }
  });
}

#[cfg(test)]
mod tests {
  use super::super::header::parse;
  use super::super::header::testdata::SAMPLE;
  use super::super::reference;
  use super::*;

  /// A header for synthetic four-component tests of the given plane size.
  fn nikon_header(w: u16, h: u16) -> Header {
    let mut header = parse(&SAMPLE).expect("header parses");
    header.grid_width = 2 * w;
    header.grid_height = 2 * h;
    header
  }

  const CURVE: Curve = Curve {
    offset: 4032,
    gain: 84429,
    knee: 16255,
  };

  #[test]
  fn decompands_known_values() {
    // Reference vectors from ticoraw.
    let vectors = [
      (-32768, 0),
      (-20000, 962),
      (-16513, 1008),
      (-16000, 1010),
      (-10000, 1277),
      (0, 2734),
      (10000, 5458),
      (20000, 9449),
      (26000, 12451),
      (30000, 14705),
      (32767, 16383),
    ];
    for (v, raw) in vectors {
      assert_eq!(decompand(v, &CURVE), raw, "v = {}", v);
    }
    // Inputs outside the 16-bit coded range saturate.
    assert_eq!(decompand(-200_000, &CURVE), 0);
    assert_eq!(decompand(200_000, &CURVE), 16383);
  }

  #[test]
  fn curve_is_monotonic_across_full_range() {
    let mut last = decompand(-32768, &CURVE);
    assert_eq!(last, 0);
    for v in -32767..=32767 {
      let x = decompand(v, &CURVE);
      assert!(x >= last, "falls at v = {}", v);
      assert!(x - last <= 1, "jumps at v = {}", v);
      last = x;
    }
    assert_eq!(last, 16383);
    // Knee maps to black level (1008), and negative-branch values continue below it.
    assert_eq!(decompand((CURVE.knee - 32768) as i32, &CURVE), 1008);
    assert!(decompand((CURVE.knee - 32768) as i32 - 4000, &CURVE) < 1008);
  }

  #[test]
  fn curve_table_matches_decompand_and_saturates() {
    let table = curve_table(&CURVE);
    assert_eq!(table.len(), 1 << 16);
    let planes: [Vec<i32>; 4] = [vec![-200_000, -32768], vec![-32767, 0], vec![1, 32767], vec![32768, 200_000]];
    let mut mosaic = vec![0; 8];
    interleave(&planes, 2, &table, &mut mosaic);
    let d = |v| decompand(v, &CURVE);
    #[rustfmt::skip]
    assert_eq!(mosaic, [
      d(-200_000), d(-32767), d(-32768), d(0),
      d(1),        d(32768),  d(32767),  d(200_000),
    ]);
  }

  /// The samples of one Bayer site, `(row, column)` within the quad.
  fn site(mosaic: &[u16], w: usize, (row, column): (usize, usize)) -> Vec<u16> {
    mosaic
      .chunks_exact(2 * w)
      .skip(row)
      .step_by(2)
      .flat_map(|line| line.iter().skip(column).step_by(2).copied())
      .collect()
  }

  #[test]
  fn a_flat_grey_frame_stays_flat() {
    // With zero chroma and delta, the delta step reconstructs G2 = Y and all
    // other lifting terms are zero.
    let (w, h) = (6, 4);
    let header = nikon_header(w as u16, h as u16);
    let grey = 123 << header.fq;
    let planes = vec![vec![grey; w * h], vec![0; w * h], vec![0; w * h], vec![0; w * h]];
    let mut mosaic = vec![0; 4 * w * h];
    assemble(planes, &header, &mut mosaic).expect("assembles");
    let expected = decompand(grey, &CURVE);
    assert!(mosaic.iter().all(|&v| v == expected), "the mosaic is not flat");
  }

  /// Forward star-tetrix on `(G1, R, G2, B)` planes (exact inverse of
  /// [`inverse_star_tetrix`]).
  fn forward_star_tetrix(planes: &mut [Vec<i32>; 4], w: usize, h: usize) {
    let [yp, rp, dp, bp] = planes;
    {
      let g = Plane { data: yp, w, h };
      let d = Plane { data: dp, w, h };
      lift(rp, w, |y, x| -(sum4(g.at(y, x - 1), g.at(y, x), d.at(y - 1, x), d.at(y, x)) >> 2));
      lift(bp, w, |y, x| -(sum4(d.at(y, x), d.at(y, x + 1), g.at(y, x), g.at(y + 1, x)) >> 2));
    }
    {
      let r = Plane { data: rp, w, h };
      let b = Plane { data: bp, w, h };
      lift(yp, w, |y, x| sum4(r.at(y, x), r.at(y, x + 1), b.at(y - 1, x), b.at(y, x)) >> 3);
      lift(dp, w, |y, x| sum4(b.at(y, x - 1), b.at(y, x), r.at(y, x), r.at(y + 1, x)) >> 3);
    }
    {
      let g = Plane { data: yp, w, h };
      lift(dp, w, |y, x| -(sum4(g.at(y, x - 1), g.at(y, x), g.at(y + 1, x - 1), g.at(y + 1, x)) >> 2));
    }
    {
      let d = Plane { data: dp, w, h };
      lift(yp, w, |y, x| sum4(d.at(y - 1, x), d.at(y - 1, x + 1), d.at(y, x), d.at(y, x + 1)) >> 3);
    }
  }

  #[test]
  fn matches_ticoraw_on_a_random_block() {
    // Reference output from ticoraw 0.2.0's `inverse_star_tetrix` on a 5x4 xorshift block.
    let (w, h) = (5, 4);
    #[rustfmt::skip]
    let mut planes: [Vec<i32>; 4] = [
      vec![19546, 15435, 13196, -14714, 12047, -16125, -4358, 4369, 268, -10383, 9661, 12433, -12296, -19234, -19620, 4658, -11505, -8143, 3522, -12995],
      vec![10770, 14639, -13701, 17145, 10703, -19303, -15602, 15246, -14773, 13096, -14398, 9103, 9132, 8195, -4723, -3348, 712, 2651, 6402, -9111],
      vec![4217, 10102, 16473, -377, 9983, 14994, -18955, 13854, -8271, -5451, -4072, -6976, 1674, 15514, -12684, -9942, 12800, -15315, -11744, -8259],
      vec![1822, -19095, -19092, 3964, -19602, -8960, 7769, 3110, 16530, -10096, -4919, -15318, 4992, 6652, -9345, -18404, -3945, 8834, -10001, 8226],
    ];
    #[rustfmt::skip]
    let want: [Vec<i32>; 4] = [
      vec![12336, 13449, 13515, -21587, 9281, -12163, -5581, 3599, -1569, -11077, 13935, 12399, -18320, -21203, -11475, 8927, -8539, -9768, 6427, -5341],
      vec![18989, 27313, 5139, 15048, 9509, -19733, -21372, 22737, -18692, 6319, -808, 11097, 8784, -5155, -22294, 3406, 3915, -9057, 3029, -15386],
      vec![4103, 12456, 24199, -157, 3765, 18506, -17791, 7749, -17546, -18224, 7986, -567, -3219, 3670, -19380, 1178, 12993, -25306, -13818, -6804],
      vec![6005, -7965, -8803, -923, -18169, -8339, 6963, -3020, 1894, -24846, 2651, -15300, -1918, -970, -23239, -10398, -11293, -5831, -11943, 2153],
    ];
    inverse_star_tetrix(&mut planes, w, h);
    assert_eq!(planes, want);
  }

  #[test]
  fn inverse_round_trips_forward_transform() {
    // Verifies that in-place lifting steps do not clobber inputs needed by later steps.
    let (w, h) = (7, 6);
    let mut seed = 0x2545_f491u32;
    let mut next = move || {
      seed ^= seed << 13;
      seed ^= seed >> 17;
      seed ^= seed << 5;
      (seed % 4000) as i32 - 2000
    };
    let mut planes: [Vec<i32>; 4] = std::array::from_fn(|_| (0..w * h).map(|_| next()).collect());
    for y in 2..5 {
      for x in 2..5 {
        planes[3][y * w + x] = 30000;
      }
    }
    let want = planes.clone();
    forward_star_tetrix(&mut planes, w, h);
    assert_ne!(planes, want);
    inverse_star_tetrix(&mut planes, w, h);
    assert_eq!(planes, want);
  }

  #[test]
  fn each_component_lands_on_its_own_site() {
    // A chroma impulse lands on its own Bayer site: Cr on red, Cb on blue.
    let (w, h) = (6, 6);
    let header = nikon_header(w as u16, h as u16);
    let at = 2 * w + 2;
    let flat = decompand(0, &CURVE);
    for (coded, own, other) in [(1usize, (0, 0), (1, 1)), (3, (1, 1), (0, 0))] {
      let mut planes = vec![vec![0; w * h]; 4];
      planes[coded][at] = 16000;
      let mut mosaic = vec![0; 4 * w * h];
      assemble(planes, &header, &mut mosaic).expect("assembles");
      assert!(site(&mosaic, w, own)[at] > flat + 2000, "coded plane {} did not reach site {:?}", coded, own);
      assert!(
        site(&mosaic, w, other).iter().all(|&v| v.abs_diff(flat) < 400),
        "coded plane {} leaked into site {:?}",
        coded,
        other
      );
    }
  }

  #[test]
  fn interleaves_the_quad_planes_rggb() {
    // A table that maps a sample to itself, re-centred.
    let table: Vec<u16> = (0..=u16::MAX).collect();
    let planes: [Vec<i32>; 4] = std::array::from_fn(|c| (0..6).map(|i| 100 * c as i32 + i - 32768).collect());
    let mut mosaic = vec![0; 24];
    interleave(&planes, 3, &table, &mut mosaic);
    #[rustfmt::skip]
    assert_eq!(mosaic, [
      0,   100, 1,   101, 2,   102,
      200, 300, 201, 301, 202, 302,
      3,   103, 4,   104, 5,   105,
      203, 303, 204, 304, 205, 305,
    ]);
  }

  #[test]
  fn rejects_wrong_component_counts_and_sizes() {
    let header = nikon_header(4, 4);
    let mut mosaic = vec![0; 64];
    assert!(assemble(vec![vec![0; 16]; 3], &header, &mut mosaic).is_err(), "3 planes must fail");
    assert!(assemble(vec![vec![0; 15]; 4], &header, &mut mosaic).is_err(), "short planes must fail");
    assert!(assemble(vec![vec![0; 16]; 4], &header, &mut mosaic[..60]).is_err(), "a short mosaic must fail");
    let mut header12 = nikon_header(4, 4);
    header12.components[2].bit_depth = 12;
    assert!(assemble(vec![vec![0; 16]; 4], &header12, &mut mosaic).is_err(), "mixed depths must fail");
    let mut header20 = nikon_header(4, 4);
    header20.bw = 20;
    assert!(assemble(vec![vec![0; 16]; 4], &header20, &mut mosaic).is_err(), "unsupported Bw must fail");
  }

  #[test]
  fn decodes_the_full_frame_to_a_mosaic() {
    let Some(dir) = reference::dir("decodes_the_full_frame_to_a_mosaic") else {
      return;
    };
    let stream = reference::read(&dir, "he_star.jxs");
    let image = super::super::decode(&stream, 6064, 4040, false).expect("stream decodes");
    assert_eq!((image.width, image.height), (6064, 4040));
  }
}
