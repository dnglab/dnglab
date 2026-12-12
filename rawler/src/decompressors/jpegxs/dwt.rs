// SPDX-License-Identifier: LGPL-2.1
// Copyright 2026

//! Inverse discrete wavelet transform: reconstructs each component plane from
//! its decoded, dequantised bands, one precinct at a time.
//!
//! Nikon uses one vertical decomposition level and up to five horizontal
//! ones, all with the reversible 5/3 lifting filter. Bands `0..=NLx` are the
//! horizontal decomposition of the vertical low-pass and carry one line per
//! precinct; the last two bands are the horizontal split of the vertical
//! high-pass.
//!
//! The transform is split into two passes so slices can decode in parallel:
//! [`Idwt::horizontal`] writes each precinct's horizontally inverted vertical
//! low-pass (even row) and vertical high-pass (odd row) into its own two plane
//! lines; [`Idwt::vertical`] then runs the vertical lifting in place across
//! each plane.
//!
//! A component that skips the wavelet (Nikon's Δ plane) is copied straight
//! through: its single full-width band is plane content, two lines per
//! precinct. Which component that is comes from the component itself, never
//! from its index, because plain JPEG XS assumes it is the last one and
//! Nikon's is not.
//!
//! The `Fq` fractional bits are applied here, as a left shift on every
//! coefficient as it widens to 32 bits, so the lifting runs unshifted. The
//! reference decoder does the same. Planes come out in the `Bw` domain, still
//! scaled by `2^Fq` and centred on zero, and the output stage removes both.
//!
//! Inverse quantisation happens in the same widening step, which is where the
//! reference decoder puts it. `Qpih` picks the rule: 0 is the deadzone
//! quantiser, 1 the uniform one. Nikon uses 1.

use super::entropy::BandData;
use super::entropy::Precinct;
use super::entropy::SIGN_BIT;
use super::header::Header;
use super::pi::Topology;
use crate::Result;
use rayon::prelude::*;

/// Even output sample of the inverse 5/3 lifting step: `low - ((high_before + high_after + 2) >> 2)`.
#[inline]
fn even(low: i32, high_before: i32, high_after: i32) -> i32 {
  low.wrapping_sub(high_before.wrapping_add(high_after).wrapping_add(2) >> 2)
}

/// Odd output sample of the inverse 5/3 lifting step: `high + ((even_before + even_after) >> 1)`.
#[inline]
fn odd(high: i32, even_before: i32, even_after: i32) -> i32 {
  high.wrapping_add(even_before.wrapping_add(even_after) >> 1)
}

/// One level of inverse horizontal 5/3 lifting, interleaving the low-pass
/// (even samples) and high-pass (odd samples) halves of one line.
///
/// The edges use symmetric extension, as the reference decoder does: the
/// first even sample sees the first high-pass twice, and the tail depends on
/// whether the output length is odd or even. Inputs arrive already shifted,
/// and nothing is scaled here. Uses wrapping arithmetic so crafted streams
/// cannot panic on overflow.
fn idwt_horizontal(lf: &[i32], hf: &[i32], out: &mut [i32]) {
  let len = out.len();
  debug_assert!(len >= 2);
  debug_assert_eq!(lf.len(), len - len / 2);
  debug_assert_eq!(hf.len(), len / 2);

  out[0] = even(lf[0], hf[0], hf[0]);
  for k in 0..(len - 2) / 2 {
    out[2 * k + 2] = even(lf[k + 1], hf[k], hf[k + 1]);
    out[2 * k + 1] = odd(hf[k], out[2 * k], out[2 * k + 2]);
  }
  if len % 2 == 1 {
    let last = hf[hf.len() - 1];
    out[len - 1] = even(lf[lf.len() - 1], last, last);
    out[len - 2] = odd(last, out[len - 3], out[len - 1]);
  } else {
    out[len - 1] = hf[hf.len() - 1].wrapping_add(out[len - 2]);
  }
}

/// The inverse quantiser and the coefficient scaling, which every band line
/// is read through.
#[derive(Debug, Clone, Copy)]
struct Quant {
  /// Coefficients per code group (`Ng`), the granularity GCLIs apply at.
  ng: usize,
  /// `Qpih = 1`: uniform inverse quantisation rather than deadzone.
  uniform: bool,
  /// Fractional bits (`Fq`), applied as a left shift on every coefficient.
  fq: u8,
}

/// Dequantise one band line and widen it to 32 bits with the `Fq` shift
/// applied. [`Quant::uniform`] selects `Qpih = 1` (fold the magnitude down by
/// the coded width, `gcli - gtli + 1` bits at a time) over `Qpih = 0`
/// (deadzone: set bit `gtli - 1`); both only touch non-zero coefficients of
/// groups that coded at least one bit plane, and both are no-ops at
/// `gtli = 0`.
fn extract_line(data: &BandData, width: usize, line: usize, q: Quant, out: &mut [i32]) {
  let Quant { ng, uniform, fq } = q;
  let gtli = data.gtli;
  let coeff = &data.coeff[line * width..(line + 1) * width];
  let gclis = &data.gcli[line * width.div_ceil(ng)..];
  for (i, (o, &v)) in out.iter_mut().zip(coeff).enumerate() {
    let mut mag = (v & !SIGN_BIT) as u32;
    let gcli = gclis[i / ng];
    if gtli > 0 && gcli > gtli && mag != 0 {
      if uniform {
        let scale = gcli - gtli + 1;
        let mut val = mag;
        mag = 0;
        while val > 0 {
          mag += val;
          val >>= scale;
        }
      } else {
        mag |= 1 << (gtli - 1);
      }
    }
    let signed = if v & SIGN_BIT != 0 { -(mag as i32) } else { mag as i32 };
    *o = signed << fq;
  }
}

/// Per-component layout of the bands.
struct Component {
  /// Global id of this component's first band; its bands are contiguous.
  first_band: usize,
  /// Band widths in local band order (band 0 most decomposed).
  widths: Vec<usize>,
  suppressed: bool,
}

/// Line buffers for [`Idwt::horizontal`], one set per thread.
pub struct Scratch {
  /// Ping-pong pair for the horizontal cascade.
  lo: Vec<i32>,
  swap: Vec<i32>,
  /// High-pass band line of the current cascade stage.
  hi: Vec<i32>,
}

/// Two-pass inverse 5/3 wavelet transform for a frame.
pub struct Idwt {
  plane_width: usize,
  plane_height: usize,
  quant: Quant,
  comps: Vec<Component>,
}

impl Idwt {
  /// Plane lines per precinct (one vertical decomposition level).
  pub const PRECINCT_HEIGHT: usize = 2;

  /// Validates the geometry for the two-pass transform.
  ///
  /// Only layouts produced by [`super::pi::build`] are accepted, and plane
  /// height must be a multiple of [`Self::PRECINCT_HEIGHT`].
  pub fn new(header: &Header, topology: &Topology) -> Result<Self> {
    let w = header.plane_width();
    let h = header.plane_height();
    if header.qpih > 1 {
      return Err(decoder_error!("JPEG XS: unknown inverse quantiser Qpih = {}", header.qpih));
    }
    if header.group_size == 0 {
      return Err(decoder_error!("JPEG XS: zero code group size"));
    }
    if w < 2 || h < 2 {
      return Err(decoder_error!("JPEG XS: plane {}x{} is too small for the wavelet", w, h));
    }
    if header.precinct_height() != Self::PRECINCT_HEIGHT {
      return Err(decoder_error!(
        "JPEG XS: unsupported precinct height {}, expected {}",
        header.precinct_height(),
        Self::PRECINCT_HEIGHT
      ));
    }
    if h != header.precinct_count() * Self::PRECINCT_HEIGHT {
      return Err(decoder_error!(
        "JPEG XS: plane height {} is not a multiple of precinct height {}",
        h,
        Self::PRECINCT_HEIGHT
      ));
    }

    let mut comps = Vec::with_capacity(header.components.len());
    for (ci, comp) in header.components.iter().enumerate() {
      let range = topology.component_bands[ci].clone();
      let widths: Vec<usize> = topology.bands[range.clone()].iter().map(|b| b.width).collect();
      if comp.suppressed() {
        if widths != [w] {
          return Err(decoder_error!(
            "JPEG XS: suppressed component {} has band width {:?}, expected the plane width {}",
            ci,
            widths,
            w
          ));
        }
      } else {
        // Each stage of the cascade needs its low-pass half to be the
        // ceiling half of that stage's output, and the whole thing has to sum
        // to the plane width. That follows from how pi::build splits the
        // widths, but check it anyway so a corrupt header fails here instead
        // of panicking on a wrong-length slice mid-transform.
        let nlx = comp.nlx as usize;
        let ok = widths.len() == nlx + 3 && {
          let mut lo_len = widths[0];
          let mut ok = true;
          for &wb in &widths[1..=nlx] {
            let len = lo_len + wb;
            ok &= len >= 2 && lo_len == len - len / 2;
            lo_len = len;
          }
          ok && lo_len == w && widths[nlx + 1] == w - w / 2 && widths[nlx + 2] == w / 2
        };
        if !ok {
          return Err(decoder_error!(
            "JPEG XS: component {} band widths {:?} do not form a {}-level split of {}",
            ci,
            widths,
            comp.nlx,
            w
          ));
        }
      }
      comps.push(Component {
        first_band: range.start,
        widths,
        suppressed: comp.suppressed(),
      });
    }

    Ok(Self {
      plane_width: w,
      plane_height: h,
      quant: Quant {
        ng: header.group_size as usize,
        uniform: header.qpih == 1,
        fq: header.fq,
      },
      comps,
    })
  }

  /// One zeroed plane per component, `plane_width * plane_height`.
  pub fn planes(&self) -> Vec<Vec<i32>> {
    vec![vec![0; self.plane_width * self.plane_height]; self.comps.len()]
  }

  pub fn scratch(&self) -> Scratch {
    let w = self.plane_width;
    Scratch {
      lo: vec![0; w],
      swap: vec![0; w],
      hi: vec![0; w],
    }
  }

  /// Horizontal pass of one precinct. `rows` holds, per component, the two
  /// plane lines this precinct covers. A decomposed component gets its
  /// vertical low-pass line on the first and its vertical high-pass line on
  /// the second, for [`Self::vertical`] to finish; a suppressed component's
  /// lines are final.
  pub fn horizontal<'a>(&self, precinct: &Precinct, rows: impl IntoIterator<Item = &'a mut [i32]>, scratch: &mut Scratch) {
    let w = self.plane_width;
    let q = self.quant;
    for (comp, rows) in self.comps.iter().zip(rows) {
      let (first, second) = rows.split_at_mut(w);
      let bands = &precinct.bands[comp.first_band..];
      if comp.suppressed {
        // No wavelet: the band is plane content, one row per precinct line.
        extract_line(&bands[0], w, 0, q, first);
        extract_line(&bands[0], w, 1, q, second);
        continue;
      }

      // Cascade bands 0..=NLx up to the vertical low-pass line.
      let widths = &comp.widths;
      let nlx = widths.len() - 3;
      let mut lo_len = widths[0];
      if nlx == 0 {
        extract_line(&bands[0], lo_len, 0, q, first);
      } else {
        extract_line(&bands[0], lo_len, 0, q, &mut scratch.lo[..lo_len]);
      }
      for b in 1..=nlx {
        let wb = widths[b];
        extract_line(&bands[b], wb, 0, q, &mut scratch.hi[..wb]);
        if b == nlx {
          idwt_horizontal(&scratch.lo[..lo_len], &scratch.hi[..wb], first);
        } else {
          idwt_horizontal(&scratch.lo[..lo_len], &scratch.hi[..wb], &mut scratch.swap[..lo_len + wb]);
          std::mem::swap(&mut scratch.lo, &mut scratch.swap);
        }
        lo_len += wb;
      }
      // The last two bands are the vertical high-pass line.
      let (wl, wh) = (widths[nlx + 1], widths[nlx + 2]);
      extract_line(&bands[nlx + 1], wl, 0, q, &mut scratch.lo[..wl]);
      extract_line(&bands[nlx + 2], wh, 0, q, &mut scratch.hi[..wh]);
      idwt_horizontal(&scratch.lo[..wl], &scratch.hi[..wh], second);
    }
  }

  /// Vertical pass over whole planes, once [`Self::horizontal`] has run for
  /// every precinct.
  pub fn vertical(&self, planes: &mut [Vec<i32>]) {
    let w = self.plane_width;
    planes
      .par_iter_mut()
      .zip(&self.comps)
      .filter(|(_, comp)| !comp.suppressed)
      .for_each(|(plane, _)| idwt_vertical(plane, w));
  }
}

/// One level of inverse vertical 5/3 lifting in place on a plane whose even
/// rows hold the low-pass lines and odd rows the high-pass lines. The edges
/// extend symmetrically, as in [`idwt_horizontal`]; the height is even.
fn idwt_vertical(plane: &mut [i32], w: usize) {
  let (mut evens, mut odds): (Vec<&mut [i32]>, Vec<&mut [i32]>) = plane.chunks_exact_mut(2 * w).map(|pair| pair.split_at_mut(w)).unzip();
  // Even rows read the high-pass rows either side of them.
  evens.par_iter_mut().enumerate().for_each(|(p, row)| {
    let (before, after) = (&odds[p.saturating_sub(1)], &odds[p]);
    for (x, v) in row.iter_mut().enumerate() {
      *v = even(*v, before[x], after[x]);
    }
  });
  // Odd rows interpolate between adjacent finished even rows (bottom row extends symmetrically).
  odds.par_iter_mut().enumerate().for_each(|(p, row)| {
    let above = &evens[p];
    match evens.get(p + 1) {
      Some(below) => {
        for (x, v) in row.iter_mut().enumerate() {
          *v = odd(*v, above[x], below[x]);
        }
      }
      None => {
        for (x, v) in row.iter_mut().enumerate() {
          *v = v.wrapping_add(above[x]);
        }
      }
    }
  });
}

#[cfg(test)]
mod tests {
  use super::super::entropy::SIGN_BIT;
  use super::super::header::Component;
  use super::super::pi;
  use super::*;

  /// Forward 5/3 lifting with symmetric extension, the exact inverse of
  /// [`idwt_horizontal`]. Test-only: the decoder never needs it, but the
  /// transform is reversible, so round-tripping arbitrary data through it
  /// pins down every boundary case of the inverse.
  fn fwd53(x: &[i32]) -> (Vec<i32>, Vec<i32>) {
    let len = x.len();
    let mut hf = Vec::with_capacity(len / 2);
    for n in 0..len / 2 {
      let right = if 2 * n + 2 < len { x[2 * n + 2] } else { x[len - 2] };
      hf.push(x[2 * n + 1] - ((x[2 * n] + right) >> 1));
    }
    let mut lf = Vec::with_capacity(len - len / 2);
    for n in 0..len - len / 2 {
      let left = hf[n.saturating_sub(1)];
      let right = hf[n.min(hf.len() - 1)];
      lf.push(x[2 * n] + ((left + right + 2) >> 2));
    }
    (lf, hf)
  }

  /// Small deterministic pseudo-random values in a wavelet-plausible range.
  fn noise(n: usize, seed: u64) -> Vec<i32> {
    let mut state = seed | 1;
    (0..n)
      .map(|_| {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((state >> 33) as i32 & 0x3fff) - 0x2000
      })
      .collect()
  }

  #[test]
  fn horizontal_lifting_round_trips_every_parity() {
    for len in [2usize, 3, 4, 5, 6, 7, 95, 189, 190, 379, 758, 3032] {
      let x = noise(len, len as u64);
      let (lf, hf) = fwd53(&x);
      let mut out = vec![0; len];
      idwt_horizontal(&lf, &hf, &mut out);
      assert_eq!(out, x, "length {}", len);
    }
  }

  #[test]
  fn dequantises_while_widening() {
    // gtli = 2, one group with gcli = 5 (three coded planes, magnitudes are
    // multiples of 4) and one fully truncated group.
    let band = BandData {
      gtli: 2,
      gcli: vec![5, 2],
      coeff: vec![8, 0, SIGN_BIT | 16, 4, 0, 0, 0, 0],
    };
    // Uniform (Qpih = 1): fold the magnitude down by gcli - gtli + 1 = 4 bits
    // at a time, so 16 gains its own tail (16 >> 4 = 1) and smaller values
    // do not.
    let mut out = [0i32; 8];
    extract_line(&band, 8, 0, Quant { ng: 4, uniform: true, fq: 0 }, &mut out);
    assert_eq!(out, [8, 0, -17, 4, 0, 0, 0, 0]);
    // Deadzone (Qpih = 0): set bit gtli - 1 on the same coefficients.
    extract_line(&band, 8, 0, Quant { ng: 4, uniform: false, fq: 0 }, &mut out);
    assert_eq!(out, [10, 0, -18, 6, 0, 0, 0, 0]);
    // The Fq shift applies after reconstruction.
    extract_line(&band, 8, 0, Quant { ng: 4, uniform: true, fq: 4 }, &mut out);
    assert_eq!(out, [128, 0, -272, 64, 0, 0, 0, 0]);
  }

  #[test]
  fn a_constant_line_survives_the_lifting() {
    // Constant input decomposes to constant low-pass and zero high-pass.
    let mut out = vec![0; 7];
    idwt_horizontal(&[42; 4], &[0; 3], &mut out);
    assert_eq!(out, [42; 7]);
  }

  /// A Header/Topology pair for a synthetic single-component frame. `nlx = 0`
  /// makes the component suppressed (no wavelet).
  fn synthetic(grid: u16, nlx: u8) -> (Header, Topology) {
    let nly = if nlx == 0 { 0 } else { 1 };
    let mut header = Header {
      lcod: 0,
      grid_width: grid,
      grid_height: grid,
      precinct_width: 0,
      slice_height: 16,
      group_size: 4,
      sig_group_size: 8,
      bw: 18,
      fq: 0,
      br: 4,
      fslc: 0,
      ppoc: 1,
      cpih: 0,
      nlx: 5,
      nly: 1,
      qpih: 1,
      fs: 1,
      rm: 0,
      lh: 0,
      rl: 0,
      components: vec![Component {
        bit_depth: 14,
        sx: 1,
        sy: 1,
        nlx,
        nly,
      }],
      weights: Vec::new(),
      first_slice: 0,
      curve: super::super::header::Curve {
        offset: 4032,
        gain: 84429,
        knee: 16255,
      },
    };
    header.weights = vec![(0, 0); header.total_bands()];
    let topology = pi::build(&header).expect("topology builds");
    (header, topology)
  }

  /// Sign-magnitude encoding of a small signed coefficient.
  fn sm(v: i32) -> u16 {
    if v < 0 { SIGN_BIT | (-v) as u16 } else { v as u16 }
  }

  /// Forward-transform a plane into per-precinct [`Precinct`]s laid out the
  /// way the entropy decoder produces them: bands `0..=nlx` are the recursive
  /// horizontal split of the vertical low-pass, the last two bands the single
  /// horizontal split of the vertical high-pass, one line of each per
  /// precinct.
  fn forward_plane(plane: &[i32], w: usize, h: usize, topology: &Topology) -> Vec<Precinct> {
    // Vertical split on each column.
    let mut vlf = vec![0; w * (h - h / 2)];
    let mut vhf = vec![0; w * (h / 2)];
    for x in 0..w {
      let column: Vec<i32> = (0..h).map(|y| plane[y * w + x]).collect();
      let (lf, hf) = fwd53(&column);
      for (y, v) in lf.iter().enumerate() {
        vlf[y * w + x] = *v;
      }
      for (y, v) in hf.iter().enumerate() {
        vhf[y * w + x] = *v;
      }
    }

    let widths: Vec<usize> = topology.bands.iter().map(|b| b.width).collect();
    let nlx = widths.len() - 3;
    let precincts = h / 2;
    (0..precincts)
      .map(|p| {
        // Horizontal cascade on the vertical low-pass line.
        let mut rows: Vec<Vec<i32>> = Vec::new();
        let mut lo = vlf[p * w..(p + 1) * w].to_vec();
        for _ in 0..nlx {
          let (lf, hf) = fwd53(&lo);
          rows.push(hf);
          lo = lf;
        }
        rows.push(lo);
        rows.reverse(); // band 0 first
        // One horizontal split of the vertical high-pass line.
        let (lf, hf) = fwd53(&vhf[p * w..(p + 1) * w]);
        rows.push(lf);
        rows.push(hf);

        let bands = rows
          .iter()
          .zip(&widths)
          .map(|(row, &width)| {
            assert_eq!(row.len(), width);
            BandData {
              gtli: 0,
              gcli: vec![0; width.div_ceil(4)],
              coeff: row.iter().map(|&v| sm(v)).collect(),
            }
          })
          .collect();
        Precinct { bands }
      })
      .collect()
  }

  /// Both passes over a single-component frame's precincts.
  fn inverse(header: &Header, topology: &Topology, precincts: &[Precinct]) -> Vec<Vec<i32>> {
    let idwt = Idwt::new(header, topology).expect("Idwt builds");
    let mut planes = idwt.planes();
    let mut scratch = idwt.scratch();
    let rows = planes[0].chunks_exact_mut(Idwt::PRECINCT_HEIGHT * header.plane_width());
    assert_eq!(rows.len(), precincts.len());
    for (precinct, rows) in precincts.iter().zip(rows) {
      idwt.horizontal(precinct, [rows], &mut scratch);
    }
    idwt.vertical(&mut planes);
    planes
  }

  #[test]
  fn reconstructs_a_decomposed_plane_exactly() {
    // The 5/3 wavelet is reversible, so a forward transform of a random
    // plane must invert exactly, across several sizes so the first, middle
    // and last precincts and both horizontal parities are exercised.
    for (grid, nlx) in [(12u16, 2u8), (12, 1), (4, 1), (20, 3)] {
      let (header, topology) = synthetic(grid, nlx);
      let (w, h) = (header.plane_width(), header.plane_height());
      let plane = noise(w * h, grid as u64 * 31 + nlx as u64);
      let planes = inverse(&header, &topology, &forward_plane(&plane, w, h, &topology));
      assert_eq!(planes[0], plane, "grid {} nlx {}", grid, nlx);
    }
  }

  #[test]
  fn copies_a_suppressed_component_with_the_fq_shift() {
    let (mut header, topology) = synthetic(12, 0);
    header.fq = 4;
    let (w, h) = (header.plane_width(), header.plane_height());
    let plane = noise(w * h, 7);
    let precincts: Vec<Precinct> = (0..h / 2)
      .map(|p| Precinct {
        bands: vec![BandData {
          gtli: 0,
          // Each line carries its own GCLI array of ceil(width / Ng) entries,
          // so two lines need twice that. Not ceil(2 * width / Ng), which
          // rounds differently whenever width is not a multiple of Ng.
          gcli: vec![0; 2 * w.div_ceil(4)],
          coeff: plane[2 * p * w..(2 * p + 2) * w].iter().map(|&v| sm(v)).collect(),
        }],
      })
      .collect();
    let planes = inverse(&header, &topology, &precincts);
    let expected: Vec<i32> = plane.iter().map(|&v| v << 4).collect();
    assert_eq!(planes[0], expected);
  }
}
