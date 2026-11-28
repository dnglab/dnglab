// SPDX-License-Identifier: MIT
// Copyright 2020 Alfred Gutierrez
// Copyright 2021 Daniel Vogelbacher <daniel@chaospixel.com>

use std::{
  fmt,
  io::{self, Cursor, Read, Seek, SeekFrom},
};

use byteorder::{BigEndian, ReadBytesExt};
use log::{debug, warn};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

pub mod co64;
pub mod dinf;
pub mod ext_cr3;
pub mod free;
pub mod ftyp;
pub mod hdlr;
pub mod mdat;
pub mod mdhd;
pub mod mdia;
pub mod minf;
pub mod moov;
pub mod mvhd;
pub mod skip;
pub mod stbl;
pub mod stsc;
pub mod stsd;
pub mod stsz;
pub mod stts;
pub mod tkhd;
pub mod trak;
pub mod vendor;
pub mod vmhd;

use ftyp::FtypBox;
use mdat::MdatBox;
use moov::MoovBox;
use uuid::Uuid;
use vendor::VendorBox;

use self::ext_cr3::{cr3xpacket::Cr3XpacketBox, prvw::Cr3PreviewBox};

type BoxUuid = Uuid;

pub const UUID_TYP: FourCC = FourCC::with(['u', 'u', 'i', 'd']);

pub fn read_box_header_ext<R: Read>(reader: &mut R) -> Result<(u8, u32)> {
  let version = reader.read_u8()?;
  let flags = reader.read_u24::<BigEndian>()?;
  Ok((version, flags))
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct BoxHeader {
  pub size: u64,
  pub typ: FourCC,
  pub uuid: Option<BoxUuid>,
  pub offset: u64, // File offset
  pub header_len: u64,
  // Full Box fields
  //pub version: Option<u8>,
  //pub flags: Option<u32>,
}

impl BoxHeader {
  pub fn parse<R: Read + Seek>(mut reader: R) -> Result<Self> {
    let start = reader.stream_position()?;
    let mut size = reader.read_u32::<BigEndian>()? as u64;
    let typ = reader.read_u32::<BigEndian>()?.into();
    if size == 1 {
      size = reader.read_u64::<BigEndian>()?;
    }
    let mut uuid = None;
    if typ == UUID_TYP {
      let mut buf = [0; 16];
      reader.read_exact(&mut buf)?;
      uuid = Some(Uuid::from_bytes(buf));
    }

    let current = reader.stream_position()?;
    let header_len = current - start;
    let end = reader.seek(SeekFrom::End(0))?;
    reader.seek(SeekFrom::Start(current))?;
    if size == 0 {
      // ISO/IEC 14496-12: the box extends to the end of the file.
      size = end - start;
    } else if size > end.saturating_sub(start) {
      // The size comes from the file, a box beyond its end would make the
      // readers of its data allocate that size
      return Err(BmffError::Parse(format!(
        "Box {:?} at offset {} with size {} extends beyond the end of the file at {}",
        typ, start, size, end
      )));
    } else if size < header_len {
      // The box would end before its own header does, so a container
      // loop reading it would never advance.
      return Err(BmffError::Parse(format!(
        "Invalid size {} for box {:?} at offset {}, smaller than its header ({} bytes)",
        size, typ, start, header_len
      )));
    }
    Ok(BoxHeader {
      size,
      typ,
      uuid,
      offset: start,
      header_len,
    })
  }

  /// Header of a box inside the box `parent`, an error if it ends after
  /// the parent
  pub fn parse_child<R: Read + Seek>(reader: R, parent: &BoxHeader) -> Result<Self> {
    let header = Self::parse(reader)?;
    if header.end_offset() > parent.end_offset() {
      return Err(BmffError::Parse(format!(
        "Box {:?} at offset {} with size {} extends beyond its parent box {:?}, which ends at {}",
        header.typ,
        header.offset,
        header.size,
        parent.typ,
        parent.end_offset()
      )));
    }
    Ok(header)
  }

  /// The `count` of entries of `entry_size` bytes from the reader position,
  /// an error if they don't fit in the box. The count comes from the file,
  /// so this is checked before allocating the entries.
  pub fn check_entries<R: Seek>(&self, mut reader: R, count: u32, entry_size: u64) -> Result<usize> {
    let available = self.end_offset().saturating_sub(reader.stream_position()?);
    if count as u64 * entry_size > available {
      return Err(BmffError::Parse(format!(
        "Box {:?} at offset {} has {} entries of {} bytes, but only {} bytes are left",
        self.typ, self.offset, count, entry_size, available
      )));
    }
    Ok(count as usize)
  }

  /// Seek to the end of the box, an error if its fields were read beyond it
  pub fn finish<R: Seek>(&self, mut reader: R) -> Result<()> {
    let pos = reader.stream_position()?;
    if pos > self.end_offset() {
      return Err(BmffError::Parse(format!(
        "Box {:?} at offset {} with size {} is shorter than its {} bytes of fields",
        self.typ,
        self.offset,
        self.size,
        pos - self.offset
      )));
    }
    reader.seek(SeekFrom::Start(self.end_offset()))?;
    Ok(())
  }

  pub fn end_offset(&self) -> u64 {
    self.offset + self.size
  }
}

#[derive(Error, Debug)]
pub enum BmffError {
  #[error("I/O error while reading BMFF: {}", _0)]
  Io(#[from] io::Error),

  #[error("Parser error: {}", _0)]
  Parse(String),
}

type Result<T> = std::result::Result<T, BmffError>;

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct FileBox {
  pub ftyp: FtypBox,
  pub moov: MoovBox,
  pub mdat: MdatBox,
  pub vendor: Vec<VendorBox>,
  pub cr3xpacket: Option<Cr3XpacketBox>,
  /// UUID box eaf42b5e-1c98-4b88-b9fb-b7dc406e4d16 with the CR3 preview JPEG
  pub cr3preview: Option<Cr3PreviewBox>,
}

impl FileBox {
  pub fn parse<R: Read + Seek>(mut file: R) -> Result<FileBox> {
    let size = file.seek(SeekFrom::End(0))?;
    let mut current = file.seek(SeekFrom::Start(0))?;

    let mut ftyp = None;
    let mut moov = None;
    let mut mdat = None;
    let mut vendors = Vec::new();
    let mut cr3xpacket = None;
    let mut cr3preview = None;

    while current < size {
      // get box?

      let header = BoxHeader::parse(&mut file)?;

      //let ftyp = Some(FtypBox::read_box(&mut file, header)?);

      match header.typ {
        FtypBox::TYP => {
          debug!("Found ftyp box");
          ftyp = Some(FtypBox::read_box(&mut file, header)?);
        }
        MoovBox::TYP => {
          debug!("Found moov box");
          moov = Some(MoovBox::read_box(&mut file, header)?);
        }
        MdatBox::TYP => {
          debug!("Found mdat box");
          mdat = Some(MdatBox::read_box(&mut file, header)?);
        }
        _ => {
          if let Some(uuid) = header.uuid {
            if uuid == Uuid::from_bytes(Cr3XpacketBox::UUID) {
              cr3xpacket = Some(Cr3XpacketBox::read_box(&mut file, header)?);
            } else if uuid == Uuid::from_bytes(Cr3PreviewBox::UUID) {
              // A corrupt preview must not make the raw data unreadable
              let end = header.end_offset();
              match Cr3PreviewBox::read_box(&mut file, header) {
                Ok(preview) => cr3preview = Some(preview),
                Err(err) => {
                  warn!("Ignoring the CR3 preview box: {}", err);
                  file.seek(SeekFrom::Start(end))?;
                }
              }
            } else {
              debug!("Vendor box found in filebox: {:?}", header.typ);
              let vendor = VendorBox::read_box(&mut file, header)?;
              vendors.push(vendor);
            }
          } else {
            debug!("Vendor box found in filebox: {:?}", header.typ);
            let vendor = VendorBox::read_box(&mut file, header)?;
            vendors.push(vendor);
          }
        }
      }
      if file.stream_position()? != current {
        current = file.stream_position()?;
      } else {
        // If parsing has not moved cursor, we probably have a corrupt file or it's not a BMFF at all.
        return Err(BmffError::Parse("Unable to find valid BMFF box, corrupt file?".into()));
      }
    }

    Ok(Self {
      ftyp: ftyp.ok_or_else(|| BmffError::Parse("ftyp box not found, corrupt file?".into()))?,
      moov: moov.ok_or_else(|| BmffError::Parse("moov box not found, corrupt file?".into()))?,
      mdat: mdat.ok_or_else(|| BmffError::Parse("mdat box not found, corrupt file?".into()))?,
      vendor: vendors,
      cr3xpacket,
      cr3preview,
    })
  }
}

pub fn parse_buffer(buf: &[u8]) -> Result<FileBox> {
  // TODO: add AsRef<u8>
  let mut cursor = Cursor::new(buf);
  let filebox = FileBox::parse(&mut cursor)?;
  Ok(filebox)
}

#[derive(Default, PartialEq, Eq, Clone, Copy)]
pub struct FourCC {
  pub value: [u8; 4],
}

impl Serialize for FourCC {
  fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
  where
    S: Serializer,
  {
    serializer.serialize_str(&self.to_string())
  }
}

impl<'de> Deserialize<'de> for FourCC {
  fn deserialize<D>(deserializer: D) -> std::result::Result<FourCC, D::Error>
  where
    D: Deserializer<'de>,
  {
    use serde::de::Error;
    let s = String::deserialize(deserializer)?;
    if s.len() != 4 {
      Err(D::Error::custom(format!("Invalid FourCC value: {}", s)))
    } else {
      Ok(FourCC {
        value: [s.as_bytes()[0], s.as_bytes()[1], s.as_bytes()[2], s.as_bytes()[3]],
      })
    }
  }
}

impl FourCC {
  const fn with(v: [char; 4]) -> Self {
    Self {
      value: [v[0] as u8, v[1] as u8, v[2] as u8, v[3] as u8],
    }
  }
}

impl From<u32> for FourCC {
  fn from(number: u32) -> Self {
    FourCC { value: number.to_be_bytes() }
  }
}

impl From<FourCC> for u32 {
  fn from(fourcc: FourCC) -> u32 {
    (&fourcc).into()
  }
}

impl From<&FourCC> for u32 {
  fn from(fourcc: &FourCC) -> u32 {
    u32::from_be_bytes(fourcc.value)
  }
}

impl std::str::FromStr for FourCC {
  type Err = BmffError;

  fn from_str(s: &str) -> Result<Self> {
    if let [a, b, c, d] = s.as_bytes() {
      Ok(Self { value: [*a, *b, *c, *d] })
    } else {
      Err(BmffError::Parse("expected exactly four bytes in string".into()))
    }
  }
}

impl From<[u8; 4]> for FourCC {
  fn from(value: [u8; 4]) -> FourCC {
    FourCC { value }
  }
}

impl fmt::Debug for FourCC {
  fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
    let code: u32 = self.into();
    let string = String::from_utf8_lossy(&self.value[..]);
    write!(f, "{} / {:#010X}", string, code)
  }
}

impl fmt::Display for FourCC {
  fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
    write!(f, "{}", String::from_utf8_lossy(&self.value[..]))
  }
}

pub trait ReadBox<T>: Sized {
  fn read_box(_: T, header: BoxHeader) -> Result<Self>;
}

#[derive(Clone, Debug)]
pub struct Bmff {
  pub filebox: FileBox,
}

impl Bmff {
  pub fn new<R: Read + Seek>(file: R) -> Result<Self> {
    let filebox = FileBox::parse(file)?;
    Ok(Self { filebox })
  }

  pub fn new_buf(buf: &[u8]) -> Result<Self> {
    let filebox = parse_buffer(buf)?;
    Ok(Self { filebox })
  }

  pub fn compatible_brand(&self, brand: &str) -> bool {
    self.filebox.ftyp.compatible_brands.iter().any(|b| b.to_string() == brand)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn boxed(typ: &[u8; 4], size: u32, payload: &[u8]) -> Vec<u8> {
    let mut b = size.to_be_bytes().to_vec();
    b.extend_from_slice(typ);
    b.extend_from_slice(payload);
    b
  }

  fn ftyp() -> Vec<u8> {
    boxed(b"ftyp", 24, b"crx \x00\x00\x00\x01crx isom")
  }

  #[test]
  fn size_zero_extends_to_end_of_file() {
    let data = boxed(b"mdat", 0, &[1, 2, 3, 4]);
    let header = BoxHeader::parse(&mut Cursor::new(&data)).expect("header");
    assert_eq!(header.size, 12);
    assert_eq!(header.header_len, 8);
    assert_eq!(header.end_offset(), 12);
  }

  #[test]
  fn size_beyond_end_of_file_is_rejected() {
    let data = boxed(b"CMT1", 13, &[1, 2, 3, 4]);
    assert!(matches!(BoxHeader::parse(&mut Cursor::new(&data)), Err(BmffError::Parse(_))));
    // 64-bit size
    let mut data = boxed(b"CMT1", 1, &u64::MAX.to_be_bytes());
    data.extend_from_slice(&[1, 2, 3, 4]);
    assert!(matches!(BoxHeader::parse(&mut Cursor::new(&data)), Err(BmffError::Parse(_))));
    let data = boxed(b"CMT1", 12, &[1, 2, 3, 4]);
    assert_eq!(BoxHeader::parse(&mut Cursor::new(&data)).expect("header").end_offset(), 12);
  }

  #[test]
  fn size_smaller_than_header_is_rejected() {
    let data = boxed(b"free", 3, &[]);
    assert!(matches!(BoxHeader::parse(&mut Cursor::new(&data)), Err(BmffError::Parse(_))));
  }

  // dnglab/dnglab#848: a box with size 0 inside moov made the moov loop
  // read the same box forever until memory ran out.
  #[test]
  fn zero_size_box_in_moov_terminates() {
    let mut data = ftyp();
    data.extend(boxed(b"moov", 16, &[0; 8]));
    assert!(parse_buffer(&data).is_err());
  }

  #[test]
  fn box_beyond_its_parent_is_an_error() {
    // A free box of 16 bytes in a moov box of 16 bytes, followed by 8 bytes
    let mut data = ftyp();
    data.extend(boxed(b"moov", 16, &boxed(b"free", 16, &[])));
    data.extend_from_slice(&[0; 8]);
    assert!(matches!(parse_buffer(&data), Err(BmffError::Parse(msg)) if msg.contains("beyond its parent")));
  }

  #[test]
  fn box_shorter_than_its_fields_is_an_error() {
    // mvhd needs 4 + 16 bytes of fields, it has 4
    let data = boxed(b"mvhd", 12, &[0; 20]);
    let mut reader = Cursor::new(&data);
    let header = BoxHeader::parse(&mut reader).expect("header");
    assert!(matches!(mvhd::MvhdBox::read_box(&mut reader, header), Err(BmffError::Parse(msg)) if msg.contains("shorter")));
    // CRAW with 12 of its 82 bytes of fields
    let data = boxed(b"CRAW", 20, &[0; 90]);
    let mut reader = Cursor::new(&data);
    let header = BoxHeader::parse(&mut reader).expect("header");
    assert!(ext_cr3::craw::CrawBox::read_box(&mut reader, header).is_err());
  }

  #[test]
  fn entry_counts_must_fit_in_the_box() {
    // Full box header, then a count of u32::MAX and one entry
    let entries = |extra: &[u8]| [&[0, 0, 0, 0], &u32::MAX.to_be_bytes()[..], &[0; 16], extra].concat();
    let check = |typ: &[u8; 4], payload: &[u8]| {
      let data = boxed(typ, 8 + payload.len() as u32, payload);
      let mut reader = Cursor::new(data);
      let header = BoxHeader::parse(&mut reader).expect("header");
      match typ {
        b"stsc" => stsc::StscBox::read_box(&mut reader, header).map(|_| ()),
        b"co64" => co64::Co64Box::read_box(&mut reader, header).map(|_| ()),
        b"stts" => stts::SttsBox::read_box(&mut reader, header).map(|_| ()),
        _ => unreachable!(),
      }
    };
    for typ in [b"stsc", b"co64", b"stts"] {
      assert!(matches!(check(typ, &entries(&[])), Err(BmffError::Parse(msg)) if msg.contains("entries")));
    }
    // stsz with a sample size of 0 and u32::MAX sample sizes
    let payload = [&[0; 8][..], &u32::MAX.to_be_bytes()].concat();
    let data = boxed(b"stsz", 8 + payload.len() as u32, &payload);
    let mut reader = Cursor::new(data);
    let header = BoxHeader::parse(&mut reader).expect("header");
    assert!(stsz::StszBox::read_box(&mut reader, header).is_err());
  }

  #[test]
  fn ftyp_brands() {
    let read = |data: Vec<u8>| {
      let mut reader = Cursor::new(data);
      let header = BoxHeader::parse(&mut reader)?;
      ftyp::FtypBox::read_box(&mut reader, header)
    };
    let brands = |ftyp: ftyp::FtypBox| ftyp.compatible_brands.iter().map(ToString::to_string).collect::<Vec<_>>();
    assert_eq!(brands(read(ftyp()).expect("ftyp")), ["crx ", "isom"]);
    // Too short for the major brand and the minor version
    assert!(read(boxed(b"ftyp", 8, &[])).is_err());
    assert!(read(boxed(b"ftyp", 12, b"crx ")).is_err());
    // 64-bit size
    let data = boxed(b"ftyp", 1, &[&32_u64.to_be_bytes()[..], b"crx \x00\x00\x00\x01crx isom"].concat());
    assert_eq!(brands(read(data).expect("ftyp")), ["crx ", "isom"]);
  }

  /// Read the box in `data` with `read`
  fn read<T>(data: Vec<u8>, read: impl Fn(&mut Cursor<Vec<u8>>, BoxHeader) -> Result<T>) -> Result<T> {
    let mut reader = Cursor::new(data);
    let header = BoxHeader::parse(&mut reader)?;
    read(&mut reader, header)
  }

  #[test]
  fn unexpected_values_are_errors() {
    // IAD1 of image type 1
    let payload = [&[0; 4][..], &[0, 1, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0], &[0; 16]].concat();
    assert!(
      read(boxed(b"IAD1", 8 + payload.len() as u32, &payload), |r, h| ext_cr3::iad1::Iad1Box::read_box(
        r, h
      ))
      .is_err()
    );
    // mvhd and mdhd of version 2
    let payload = [&[2, 0, 0, 0][..], &[0; 28]].concat();
    assert!(read(boxed(b"mvhd", 8 + payload.len() as u32, &payload), |r, h| mvhd::MvhdBox::read_box(r, h)).is_err());
    assert!(read(boxed(b"mdhd", 8 + payload.len() as u32, &payload), |r, h| mdhd::MdhdBox::read_box(r, h)).is_err());
    // stsd with two CTMD boxes of 8 header and 8 field bytes
    let ctmd = boxed(b"CTMD", 20, &[0; 12]);
    let payload = [&[0; 8][..], &ctmd, &ctmd].concat();
    assert!(read(boxed(b"stsd", 8 + payload.len() as u32, &payload), |r, h| stsd::StsdBox::read_box(r, h)).is_err());
    // CTMD with data after its records is fine
    let ctmd = boxed(b"CTMD", 24, &[0; 16]);
    let ctmd = read(ctmd, |r, h| ext_cr3::ctmd::CtmdBox::read_box(r, h)).expect("CTMD");
    assert!(ctmd.records.is_empty());
  }

  /// stsc box with entries of first chunk and samples per chunk
  fn stsc_box(entries: &[(u32, u32)]) -> Vec<u8> {
    let mut payload = vec![0; 4];
    payload.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for (first_chunk, samples_per_chunk) in entries {
      payload.extend([first_chunk.to_be_bytes(), samples_per_chunk.to_be_bytes(), 1_u32.to_be_bytes()].concat());
    }
    boxed(b"stsc", 8 + payload.len() as u32, &payload)
  }

  #[test]
  fn stsc_first_samples() {
    // Chunks 1 to 3 with 2 samples, 4 and 5 with 1, then 3 samples each
    let stsc = read(stsc_box(&[(1, 2), (4, 1), (6, 3)]), |r, h| stsc::StscBox::read_box(r, h)).expect("stsc");
    assert_eq!(stsc.entries.iter().map(|entry| entry.first_sample).collect::<Vec<_>>(), [1, 7, 9]);
    // Chunks out of order and overflowing sample numbers
    assert!(read(stsc_box(&[(4, 1), (2, 1)]), |r, h| stsc::StscBox::read_box(r, h)).is_err());
    assert!(read(stsc_box(&[(1, u32::MAX), (3, 1)]), |r, h| stsc::StscBox::read_box(r, h)).is_err());
  }

  #[test]
  fn undersized_box_in_moov_is_an_error() {
    let mut data = ftyp();
    data.extend(boxed(b"moov", 16, &boxed(b"free", 3, &[])));
    assert!(matches!(parse_buffer(&data), Err(BmffError::Parse(msg)) if msg.contains("Invalid size 3")));
  }
}
