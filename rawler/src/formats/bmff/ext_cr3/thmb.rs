// SPDX-License-Identifier: MIT
// Copyright 2021 Daniel Vogelbacher <daniel@chaospixel.com>

use super::super::{BmffError, BoxHeader, FourCC, ReadBox, Result, read_box_header_ext};
use byteorder::{BigEndian, ReadBytesExt};
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek};

/// Thumbnail JPEG of a CR3 file, in the Canon uuid box of moov
///
/// Layout after the box header: version and flags (4 bytes), width (u16),
/// height (u16), JPEG length (u32), two unknown u16 values, the JPEG data.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ThmbBox {
  pub header: BoxHeader,
  pub version: u8,
  pub width: u16,
  pub height: u16,
  /// File offset of the JPEG data
  pub jpeg_offset: u64,
  pub jpeg_len: u32,
}

impl ThmbBox {
  pub const TYP: FourCC = FourCC::with(['T', 'H', 'M', 'B']);
}

impl<R: Read + Seek> ReadBox<&mut R> for ThmbBox {
  fn read_box(reader: &mut R, header: BoxHeader) -> Result<Self> {
    let (version, _flags) = read_box_header_ext(reader)?;
    let width = reader.read_u16::<BigEndian>()?;
    let height = reader.read_u16::<BigEndian>()?;
    let jpeg_len = reader.read_u32::<BigEndian>()?;
    let _unknown1 = reader.read_u16::<BigEndian>()?;
    let _unknown2 = reader.read_u16::<BigEndian>()?;
    let jpeg_offset = reader.stream_position()?;
    if jpeg_offset + jpeg_len as u64 > header.end_offset() {
      return Err(BmffError::Parse(format!(
        "THMB box at offset {} with size {} has a JPEG of {} bytes at offset {} beyond its end",
        header.offset, header.size, jpeg_len, jpeg_offset
      )));
    }

    header.finish(&mut *reader)?;

    Ok(Self {
      header,
      version,
      width,
      height,
      jpeg_offset,
      jpeg_len,
    })
  }
}
