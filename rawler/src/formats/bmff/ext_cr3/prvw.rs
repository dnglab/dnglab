// SPDX-License-Identifier: MIT
// Copyright 2026 Daniel Mauderer

use super::super::{BmffError, BoxHeader, FourCC, ReadBox, Result, read_box_header_ext};
use byteorder::{BigEndian, ReadBytesExt};
use log::debug;
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom};

/// Top-level uuid box eaf42b5e-1c98-4b88-b9fb-b7dc406e4d16 of a CR3 file,
/// holds the PRVW box with the medium size preview JPEG
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Cr3PreviewBox {
  pub header: BoxHeader,
  pub prvw: Option<PrvwBox>,
}

impl Cr3PreviewBox {
  pub const UUID: [u8; 16] = [0xea, 0xf4, 0x2b, 0x5e, 0x1c, 0x98, 0x4b, 0x88, 0xb9, 0xfb, 0xb7, 0xdc, 0x40, 0x6e, 0x4d, 0x16];
}

impl<R: Read + Seek> ReadBox<&mut R> for Cr3PreviewBox {
  fn read_box(mut reader: &mut R, header: BoxHeader) -> Result<Self> {
    // 8 unknown bytes before the child boxes
    let mut current = reader.seek(SeekFrom::Current(8))?;
    let mut prvw = None;

    while current < header.end_offset() {
      let child = BoxHeader::parse_child(&mut reader, &header)?;
      match child.typ {
        PrvwBox::TYP => prvw = Some(PrvwBox::read_box(&mut reader, child)?),
        _ => {
          debug!("Unknown box in CR3 preview uuid box: {:?}", child.typ);
          child.finish(&mut reader)?;
        }
      }
      current = reader.stream_position()?;
    }

    header.finish(&mut *reader)?;

    Ok(Self { header, prvw })
  }
}

/// Preview JPEG of a CR3 file, 1620 pixels wide for most cameras
///
/// Layout after the box header: version and flags (4 bytes), an unknown u16,
/// width (u16), height (u16), an unknown u16, JPEG length (u32), the JPEG data.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct PrvwBox {
  pub header: BoxHeader,
  pub version: u8,
  pub width: u16,
  pub height: u16,
  /// File offset of the JPEG data
  pub jpeg_offset: u64,
  pub jpeg_len: u32,
}

impl PrvwBox {
  pub const TYP: FourCC = FourCC::with(['P', 'R', 'V', 'W']);
}

impl<R: Read + Seek> ReadBox<&mut R> for PrvwBox {
  fn read_box(reader: &mut R, header: BoxHeader) -> Result<Self> {
    let (version, _flags) = read_box_header_ext(reader)?;
    let _unknown1 = reader.read_u16::<BigEndian>()?;
    let width = reader.read_u16::<BigEndian>()?;
    let height = reader.read_u16::<BigEndian>()?;
    let _unknown2 = reader.read_u16::<BigEndian>()?;
    let jpeg_len = reader.read_u32::<BigEndian>()?;
    let jpeg_offset = reader.stream_position()?;
    if jpeg_offset + jpeg_len as u64 > header.end_offset() {
      return Err(BmffError::Parse(format!(
        "PRVW box at offset {} with size {} has a JPEG of {} bytes at offset {} beyond its end",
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
