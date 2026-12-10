// SPDX-License-Identifier: LGPL-2.1
// Copyright 2026

//! JPEG XS (ISO/IEC 21122) decoding, as used by Nikon "High Efficiency" NEF.
//!
//! Nikon's HE and HE* modes store the CFA payload as a JPEG XS codestream
//! with a handful of vendor deviations. The encoder looks like intoPIX
//! TicoRAW: the `CAP` marker reads `CONTACT_INTOPIX_`. HE and HE* are the
//! same structure and differ only in rate.
//!
//! Four things are worth knowing before reading the submodules:
//!
//! * the four components are a star-tetrix decorrelation of the Bayer planes,
//!   `(Y, Cr, Δ, Cb)`, not the planes themselves;
//! * each component plane is half the CFA grid in both axes, even though the
//!   subsampling factors read as 1;
//! * exactly one component skips the wavelet, and it is index 2 rather than
//!   the last one;
//! * packets within a precinct are ordered subband-major, and the weights
//!   table is stored in that same order.

pub mod bitreader;
pub mod dwt;
pub mod entropy;
pub mod header;
pub mod mct;
pub mod pi;

use crate::RawlerError;
use crate::Result;

/// Locates external reference data for the entropy cross-check tests (output
/// of the patched SVT-JPEG-XS decoder, which is too large to check in). Point
/// `RAWLER_JPEGXS_REFERENCE` at a directory containing `he_star.jxs` and
/// `precinct0.txt`; see [`entropy`] for how to regenerate them. That decoder
/// is only a reference for the entropy stage (its output stage is standard
/// JPEG XS, not Nikon's).
///
/// If unset, these tests return early. If set to an incomplete directory,
/// they fail.
#[cfg(test)]
pub(crate) mod reference {
  use std::path::PathBuf;

  pub fn dir(test: &str) -> Option<PathBuf> {
    let dir = std::env::var_os("RAWLER_JPEGXS_REFERENCE");
    if dir.is_none() {
      eprintln!("skipping {}: set RAWLER_JPEGXS_REFERENCE to the reference data directory", test);
    }
    dir.map(PathBuf::from)
  }

  pub fn read(dir: &PathBuf, name: &str) -> Vec<u8> {
    std::fs::read(dir.join(name)).unwrap_or_else(|e| panic!("RAWLER_JPEGXS_REFERENCE is set but {} is unreadable: {}", name, e))
  }
}

/// Decode a Nikon HE/HE* codestream into its four Bayer quad planes `(R, G1,
/// G2, B)`, each half the CFA grid in both axes, as 14-bit sensor values.
pub fn decode_planes(stream: &[u8]) -> Result<(header::Header, Vec<Vec<u16>>)> {
  let header = header::parse(stream)?;
  check_profile(&header, stream.len())?;
  decode_checked(stream, header)
}

/// Validates that the parsed header matches the Nikon HE/HE* profile before
/// allocating decode buffers.
fn check_profile(header: &header::Header, stream_len: usize) -> Result<()> {
  let unsupported = |what: String| Err(RawlerError::decoder_failed(format!("JPEG XS: unsupported codestream, {}", what)));
  if header.components.len() != 4 {
    return unsupported(format!("{} components", header.components.len()));
  }
  if let Some(c) = header
    .components
    .iter()
    .find(|c| c.bit_depth != header::Curve::RAW_DEPTH || c.sx != 1 || c.sy != 1)
  {
    return unsupported(format!("a component of {} bits subsampled {}x{}", c.bit_depth, c.sx, c.sy));
  }
  if header.bw != header::Curve::CODED_DEPTH + 2 || header.fq > 8 || header.br != 4 {
    return unsupported(format!("Bw = {}, Fq = {}, Br = {}", header.bw, header.fq, header.br));
  }
  if header.group_size != 4 || header.sig_group_size == 0 {
    return unsupported(format!("Ng = {}, Ss = {}", header.group_size, header.sig_group_size));
  }
  if header.precinct_width != 0 || header.fslc != 0 || header.cpih != 0 {
    return unsupported(format!("Cw = {}, Fslc = {}, Cpih = {}", header.precinct_width, header.fslc, header.cpih));
  }
  if header.fs != 1 || header.rm > 1 || header.qpih > 1 {
    return unsupported(format!("Fs = {}, Rm = {}, Qpih = {}", header.fs, header.rm, header.qpih));
  }
  let (w, h) = (header.grid_width as usize, header.grid_height as usize);
  if !w.is_multiple_of(2) || !h.is_multiple_of(4) || w < 16 || h < 4 {
    return unsupported(format!("a {}x{} frame", w, h));
  }
  // Require at least 0.5 bits per photosite so tiny malformed streams cannot
  // trigger huge allocations.
  if stream_len < (w / 2) * (h / 4) / 2 {
    return Err(RawlerError::decoder_failed(format!(
      "JPEG XS: {} bytes cannot hold a {}x{} frame",
      stream_len, w, h
    )));
  }
  Ok(())
}

fn decode_checked(stream: &[u8], header: header::Header) -> Result<(header::Header, Vec<Vec<u16>>)> {
  let topology = pi::build(&header)?;
  let mut idwt = dwt::Idwt::new(&header, &topology)?;

  let mut offset = header.first_slice;
  let mut remaining = header.precinct_count();
  for slice in 0..header.slice_count() {
    // SLH: the marker, a length of 4 and the slice's index.
    let index = (slice as u16).to_be_bytes();
    if stream.get(offset..offset + 6) != Some(&[0xff, 0x20, 0x00, 0x04, index[0], index[1]]) {
      return Err(RawlerError::decoder_failed(format!("JPEG XS: no SLH marker for slice {}", slice)));
    }
    offset += 6;
    // Vertical prediction chains through the slice and resets at its start.
    let mut top: Option<entropy::Precinct> = None;
    for _ in 0..remaining.min(header.slice_height as usize) {
      let (precinct, next) = entropy::decode_precinct(stream, offset, &header, &topology, top.as_ref())?;
      offset = next;
      idwt.push_precinct(&precinct)?;
      top = Some(precinct);
      remaining -= 1;
    }
  }
  if stream.get(offset..offset + 2) != Some(&[0xff, 0x11]) {
    return Err(RawlerError::decoder_failed("JPEG XS: no EOC marker after the last slice"));
  }

  let planes = mct::transform(idwt.finish()?, &header)?;
  Ok((header, planes))
}

/// Decode a Nikon HE/HE* codestream into a `width` x `height` RGGB CFA mosaic.
/// Rejects streams whose header dimensions do not match `(width, height)`
/// before allocating.
pub fn decode(stream: &[u8], width: usize, height: usize) -> Result<(Vec<u16>, usize, usize)> {
  let header = header::parse(stream)?;
  if (header.grid_width as usize, header.grid_height as usize) != (width, height) {
    return Err(RawlerError::decoder_failed(format!(
      "JPEG XS: codestream is {}x{} but container expects {}x{}",
      header.grid_width, header.grid_height, width, height
    )));
  }
  check_profile(&header, stream.len())?;
  let (header, planes) = decode_checked(stream, header)?;
  let (w, h) = (header.plane_width(), header.plane_height());
  let mosaic = mct::interleave(&planes, w, h)?;
  Ok((mosaic, 2 * w, 2 * h))
}

#[cfg(test)]
mod tests {
  use super::header::testdata::SAMPLE;
  use super::*;

  fn check_profile_err(at: usize, value: u8) -> String {
    let mut bytes = SAMPLE;
    bytes[at] = value;
    let header = header::parse(&bytes).expect("header parses");
    check_profile(&header, 6064 * 4040 / 16).expect_err("rejected").to_string()
  }

  #[test]
  fn accepts_the_camera_profile() {
    let header = header::parse(&SAMPLE).expect("header parses");
    assert!(check_profile(&header, 6064 * 4040 / 16).is_ok());
  }

  #[test]
  fn rejects_unsupported_profile_fields() {
    // Byte offsets in SAMPLE: 55 Cw low, 59 Ng, 61 Bw, 62 Fq|Br, 63 Fslc|Ppoc|Cpih,
    // 65 Lh|Rl|Qpih|Fs|Rm, 83 component bit_depth, 84 component sx|sy.
    assert!(check_profile_err(62, 0xf4).contains("Fq = 15"));
    assert!(check_profile_err(62, 0x47).contains("Br = 7"));
    assert!(check_profile_err(61, 20).contains("Bw = 20"));
    assert!(check_profile_err(59, 8).contains("Ng = 8"));
    assert!(check_profile_err(55, 8).contains("Cw = 8"));
    assert!(check_profile_err(63, 0x13).contains("Cpih = 3"));
    assert!(check_profile_err(63, 0x90).contains("Fslc = 1"));
    assert!(check_profile_err(65, 0x10).contains("Fs = 0"));
    assert!(check_profile_err(65, 0x17).contains("Rm = 3"));
    assert!(check_profile_err(83, 12).contains("12 bits"));
    assert!(check_profile_err(84, 0x21).contains("subsampled 2x1"));
    // Odd width, and height not a multiple of 4.
    assert!(check_profile_err(51, 0xb1).contains("6065x4040"));
    assert!(check_profile_err(53, 0xca).contains("6064x4042"));
  }

  #[test]
  fn rejects_oversized_or_mismatched_dimensions() {
    // Max-dimension header with a tiny payload must fail the size check before allocating.
    let mut bytes = SAMPLE;
    bytes[50..54].copy_from_slice(&[0xff, 0xfe, 0xff, 0xfc]);
    let err = decode_planes(&bytes).expect_err("rejected").to_string();
    assert!(err.contains("cannot hold a 65534x65532 frame"), "{}", err);

    let err = decode(&SAMPLE, 6064, 4044).expect_err("rejected").to_string();
    assert!(err.contains("6064x4040 but container expects 6064x4044"), "{}", err);
  }

  /// Public samples from ticoraw's conformance kit (`conformance/fetch.sh`)
  /// with expected little-endian u16 mosaic MD5s (matching Adobe DNG Converter 18.7).
  const CONFORMANCE: [(&str, usize, usize, &str); 5] = [
    ("z6iii_he.nef", 6064, 4040, "dd5de299c10cc41c0a8f8bcba4082046"),
    ("z6iii_hestar_16x9.nef", 6064, 3416, "a0ab74da92c215d452d9f5ee6bca6f84"),
    ("z50ii_he_1x1.nef", 3728, 3728, "574fcb8a93b6838284ae2efead343e6c"),
    ("z5ii_he_dx.nef", 4000, 2672, "4e1e5479fe3ed5142616fe51a0a12979"),
    ("z9_hestar.nef", 8280, 5520, "7d61bee40bd95202a0b5cca71e4ee98c"),
  ];

  /// End-to-end conformance test against external NEF samples. Run with:
  ///
  /// ```text
  /// RAWLER_JPEGXS_CONFORMANCE=<dir> cargo test -p rawler --features jpegxs --release -- --ignored conformance
  /// ```
  #[test]
  #[ignore = "requires RAWLER_JPEGXS_CONFORMANCE samples"]
  fn conformance_samples_decode_as_adobe_does() {
    let dir = std::path::PathBuf::from(std::env::var_os("RAWLER_JPEGXS_CONFORMANCE").expect("RAWLER_JPEGXS_CONFORMANCE must be set"));
    for (name, width, height, want) in CONFORMANCE {
      let nef = std::fs::read(dir.join(name)).unwrap_or_else(|e| panic!("{}: {}", name, e));
      let signature = b"\xff\x10\xff\x50\x00\x22CONTACT_INTOPIX_";
      let at = nef
        .windows(signature.len())
        .position(|w| w == signature)
        .unwrap_or_else(|| panic!("{}: no codestream", name));
      let (mosaic, w, h) = decode(&nef[at..], width, height).unwrap_or_else(|e| panic!("{}: {}", name, e));
      assert_eq!((w, h), (width, height), "{}", name);
      let bytes: Vec<u8> = mosaic.iter().flat_map(|v| v.to_le_bytes()).collect();
      assert_eq!(format!("{:x}", md5::compute(&bytes)), want, "{}", name);
    }
  }
}
