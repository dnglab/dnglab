use crate::RawImage;
use crate::decoders::*;
use crate::decompressors::ljpeg::huffman::*;
use crate::decompressors::packed::*;
use crate::formats::ciff::*;
use crate::pumps::BitPump;
use crate::pumps::BitPumpJPEG;

const CRW_FIRST_TREE: [[u8; 29]; 3] = [
  [
    0, 1, 4, 2, 3, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x04, 0x03, 0x05, 0x06, 0x02, 0x07, 0x01, 0x08, 0x09, 0x00, 0x0a, 0x0b, 0xff,
  ],
  [
    0, 2, 2, 3, 1, 1, 1, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0x03, 0x02, 0x04, 0x01, 0x05, 0x00, 0x06, 0x07, 0x09, 0x08, 0x0a, 0x0b, 0xff,
  ],
  [
    0, 0, 6, 3, 1, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x06, 0x05, 0x07, 0x04, 0x08, 0x03, 0x09, 0x02, 0x00, 0x0a, 0x01, 0x0b, 0xff,
  ],
];

const CRW_SECOND_TREE: [[u8; 180]; 3] = [
  [
    0, 2, 2, 2, 1, 4, 2, 1, 2, 5, 1, 1, 0, 0, 0, 139, 0x03, 0x04, 0x02, 0x05, 0x01, 0x06, 0x07, 0x08, 0x12, 0x13, 0x11, 0x14, 0x09, 0x15, 0x22, 0x00, 0x21,
    0x16, 0x0a, 0xf0, 0x23, 0x17, 0x24, 0x31, 0x32, 0x18, 0x19, 0x33, 0x25, 0x41, 0x34, 0x42, 0x35, 0x51, 0x36, 0x37, 0x38, 0x29, 0x79, 0x26, 0x1a, 0x39, 0x56,
    0x57, 0x28, 0x27, 0x52, 0x55, 0x58, 0x43, 0x76, 0x59, 0x77, 0x54, 0x61, 0xf9, 0x71, 0x78, 0x75, 0x96, 0x97, 0x49, 0xb7, 0x53, 0xd7, 0x74, 0xb6, 0x98, 0x47,
    0x48, 0x95, 0x69, 0x99, 0x91, 0xfa, 0xb8, 0x68, 0xb5, 0xb9, 0xd6, 0xf7, 0xd8, 0x67, 0x46, 0x45, 0x94, 0x89, 0xf8, 0x81, 0xd5, 0xf6, 0xb4, 0x88, 0xb1, 0x2a,
    0x44, 0x72, 0xd9, 0x87, 0x66, 0xd4, 0xf5, 0x3a, 0xa7, 0x73, 0xa9, 0xa8, 0x86, 0x62, 0xc7, 0x65, 0xc8, 0xc9, 0xa1, 0xf4, 0xd1, 0xe9, 0x5a, 0x92, 0x85, 0xa6,
    0xe7, 0x93, 0xe8, 0xc1, 0xc6, 0x7a, 0x64, 0xe1, 0x4a, 0x6a, 0xe6, 0xb3, 0xf1, 0xd3, 0xa5, 0x8a, 0xb2, 0x9a, 0xba, 0x84, 0xa4, 0x63, 0xe5, 0xc5, 0xf3, 0xd2,
    0xc4, 0x82, 0xaa, 0xda, 0xe4, 0xf2, 0xca, 0x83, 0xa3, 0xa2, 0xc3, 0xea, 0xc2, 0xe2, 0xe3, 0xff, 0xff,
  ],
  [
    0, 2, 2, 1, 4, 1, 4, 1, 3, 3, 1, 0, 0, 0, 0, 140, 0x02, 0x03, 0x01, 0x04, 0x05, 0x12, 0x11, 0x06, 0x13, 0x07, 0x08, 0x14, 0x22, 0x09, 0x21, 0x00, 0x23,
    0x15, 0x31, 0x32, 0x0a, 0x16, 0xf0, 0x24, 0x33, 0x41, 0x42, 0x19, 0x17, 0x25, 0x18, 0x51, 0x34, 0x43, 0x52, 0x29, 0x35, 0x61, 0x39, 0x71, 0x62, 0x36, 0x53,
    0x26, 0x38, 0x1a, 0x37, 0x81, 0x27, 0x91, 0x79, 0x55, 0x45, 0x28, 0x72, 0x59, 0xa1, 0xb1, 0x44, 0x69, 0x54, 0x58, 0xd1, 0xfa, 0x57, 0xe1, 0xf1, 0xb9, 0x49,
    0x47, 0x63, 0x6a, 0xf9, 0x56, 0x46, 0xa8, 0x2a, 0x4a, 0x78, 0x99, 0x3a, 0x75, 0x74, 0x86, 0x65, 0xc1, 0x76, 0xb6, 0x96, 0xd6, 0x89, 0x85, 0xc9, 0xf5, 0x95,
    0xb4, 0xc7, 0xf7, 0x8a, 0x97, 0xb8, 0x73, 0xb7, 0xd8, 0xd9, 0x87, 0xa7, 0x7a, 0x48, 0x82, 0x84, 0xea, 0xf4, 0xa6, 0xc5, 0x5a, 0x94, 0xa4, 0xc6, 0x92, 0xc3,
    0x68, 0xb5, 0xc8, 0xe4, 0xe5, 0xe6, 0xe9, 0xa2, 0xa3, 0xe3, 0xc2, 0x66, 0x67, 0x93, 0xaa, 0xd4, 0xd5, 0xe7, 0xf8, 0x88, 0x9a, 0xd7, 0x77, 0xc4, 0x64, 0xe2,
    0x98, 0xa5, 0xca, 0xda, 0xe8, 0xf3, 0xf6, 0xa9, 0xb2, 0xb3, 0xf2, 0xd2, 0x83, 0xba, 0xd3, 0xff, 0xff,
  ],
  [
    0, 0, 6, 2, 1, 3, 3, 2, 5, 1, 2, 2, 8, 10, 0, 117, 0x04, 0x05, 0x03, 0x06, 0x02, 0x07, 0x01, 0x08, 0x09, 0x12, 0x13, 0x14, 0x11, 0x15, 0x0a, 0x16, 0x17,
    0xf0, 0x00, 0x22, 0x21, 0x18, 0x23, 0x19, 0x24, 0x32, 0x31, 0x25, 0x33, 0x38, 0x37, 0x34, 0x35, 0x36, 0x39, 0x79, 0x57, 0x58, 0x59, 0x28, 0x56, 0x78, 0x27,
    0x41, 0x29, 0x77, 0x26, 0x42, 0x76, 0x99, 0x1a, 0x55, 0x98, 0x97, 0xf9, 0x48, 0x54, 0x96, 0x89, 0x47, 0xb7, 0x49, 0xfa, 0x75, 0x68, 0xb6, 0x67, 0x69, 0xb9,
    0xb8, 0xd8, 0x52, 0xd7, 0x88, 0xb5, 0x74, 0x51, 0x46, 0xd9, 0xf8, 0x3a, 0xd6, 0x87, 0x45, 0x7a, 0x95, 0xd5, 0xf6, 0x86, 0xb4, 0xa9, 0x94, 0x53, 0x2a, 0xa8,
    0x43, 0xf5, 0xf7, 0xd4, 0x66, 0xa7, 0x5a, 0x44, 0x8a, 0xc9, 0xe8, 0xc8, 0xe7, 0x9a, 0x6a, 0x73, 0x4a, 0x61, 0xc7, 0xf4, 0xc6, 0x65, 0xe9, 0x72, 0xe6, 0x71,
    0x91, 0x93, 0xa6, 0xda, 0x92, 0x85, 0x62, 0xf3, 0xc5, 0xb2, 0xa4, 0x84, 0xba, 0x64, 0xa5, 0xb3, 0xd2, 0x81, 0xe5, 0xd3, 0xaa, 0xc4, 0xca, 0xf2, 0xb1, 0xe4,
    0xd1, 0x83, 0x63, 0xea, 0xc3, 0xe2, 0x82, 0xf1, 0xa3, 0xc2, 0xa1, 0xc1, 0xe3, 0xa2, 0xe1, 0xff, 0xff,
  ],
];

#[derive(Debug, Clone)]
pub struct CrwDecoder<'a> {
  #[allow(unused)]
  rawloader: &'a RawLoader,
  ciff: CiffIFD,
  camera: CameraLookup,
}

impl<'a> CrwDecoder<'a> {
  pub fn new(file: &RawSource, rawloader: &'a RawLoader) -> Result<CrwDecoder<'a>> {
    let ciff = CiffIFD::new_file(file).map_err(RawlerError::decoder_failed)?;

    let makemodel = fetch_ciff_tag!(ciff, CiffTag::MakeModel).get_strings();
    if makemodel.len() < 2 {
      return Err(RawlerError::decoder_failed("CRW: MakeModel tag needs to have 2 strings".to_string()));
    }
    let camera = rawloader.lookup_camera_with_everything(&makemodel[0], &makemodel[1], "");

    Ok(CrwDecoder { ciff, rawloader, camera })
  }
}

impl<'a> Decoder for CrwDecoder<'a> {
  fn raw_image(&self, file: &RawSource, _params: &RawDecodeParams, dummy: bool) -> Result<RawImage> {
    let camera = self.camera.supported()?;
    let image = if camera.model == "Canon PowerShot Pro70" {
      let src = file.subview_until_eof(26)?;
      decompress_10le_lsb16(src, 1552, 1024, dummy).map_err(RawlerError::decoder_failed)?
    } else {
      let sensorinfo = fetch_ciff_tag!(self.ciff, CiffTag::SensorInfo);
      let (width, height) = match (sensorinfo.try_u32(1), sensorinfo.try_u32(2)) {
        (Some(width), Some(height)) => (width as usize, height as usize),
        _ => return Err(decoder_error!("CRW: SensorInfo has no image size")),
      };
      self.decode_compressed(camera, file, width, height, dummy)?
    };

    let wb = {
      let wb_raw = self.get_wb(camera)?;
      match camera.cfa.unique_colors() {
        3 => normalize_wb(wb_raw),
        4 => {
          let maxval = wb_raw.into_iter().map(|v| v as i32).min().unwrap_or(0) as f32;
          [wb_raw[0] / maxval, wb_raw[1] / maxval, wb_raw[2] / maxval, wb_raw[3] / maxval]
        }
        colors => return Err(decoder_error!("CRW: CFA with {} colors is not supported", colors)),
      }
    };

    let cpp = 1;
    let mut img = ok_cfa_image(camera.clone(), cpp, wb, image, dummy)?;
    img.orientation = self.orientation();
    Ok(img)
  }

  fn check_supported(&self) -> Result<()> {
    self.camera.supported().map(|_| ())
  }

  fn format_dump(&self) -> FormatDump {
    todo!()
  }

  fn raw_metadata(&self, _file: &RawSource, __params: &RawDecodeParams) -> Result<RawMetadata> {
    // TODO: Add EXIF info
    let exif = Exif {
      orientation: self.orientation().map(|orientation| orientation.to_u16()),
      flash: self.flash(),
      ..Default::default()
    };
    Ok(RawMetadata::new(self.camera.metadata(), exif))
  }

  fn format_hint(&self) -> FormatHint {
    FormatHint::CRW
  }
}

impl<'a> CrwDecoder<'a> {
  /// The fourth value of the image info is the rotation in degrees
  fn orientation(&self) -> Option<Orientation> {
    let info = self.ciff.find_entry(CiffTag::ImageInfo).filter(|info| info.count > 3)?;
    Orientation::from_degrees(info.get_u32(3) as i32)
  }

  fn get_wb(&self, camera: &Camera) -> Result<[f32; 4]> {
    if let Some(levels) = self.ciff.find_entry(CiffTag::WhiteBalance) {
      let offset = camera.param_usize("wb_offset").unwrap_or(0);
      return Ok([
        levels.get_f32(offset + 0),
        levels.get_f32(offset + 1),
        levels.get_f32(offset + 2),
        levels.get_f32(offset + 3),
      ]);
    }
    if !camera.find_hint("nocinfo2") {
      if let Some(cinfo) = self.ciff.find_entry(CiffTag::ColorInfo2) {
        return Ok(if cinfo.get_u32(0) > 512 {
          [cinfo.get_f32(62), cinfo.get_f32(63), cinfo.get_f32(60), cinfo.get_f32(61)]
        // RGBE???
        } else {
          [cinfo.get_f32(51), cinfo.get_f32(50), cinfo.get_f32(53), cinfo.get_f32(52)]
        });
      }
    }
    if let Some(cinfo) = self.ciff.find_entry(CiffTag::ColorInfo1) {
      if cinfo.count == 768 {
        // D30, the levels are not those of a shot in auto mode
        if self.wb_mode() == Some(0) {
          return Ok([f32::NAN, f32::NAN, f32::NAN, f32::NAN]);
        }
        return Ok([
          1024.0 / (cinfo.get_force_u16(36) as f32),
          1024.0 / (cinfo.get_force_u16(37) as f32),
          1024.0 / (cinfo.get_force_u16(38) as f32),
          1024.0 / (cinfo.get_force_u16(39) as f32),
        ]);
      }
      return Ok(self.preset_wb(cinfo).unwrap_or([f32::NAN, f32::NAN, f32::NAN, f32::NAN]));
    }
    Ok([f32::NAN, f32::NAN, f32::NAN, f32::NAN])
  }

  /// White balance levels of the shot from the table with the levels of each
  /// white balance preset. A shot in auto mode has no levels in this table.
  fn preset_wb(&self, cinfo: &CiffEntry) -> Option<[f32; 4]> {
    let first = cinfo.get_force_u16(0);
    // Index of the first row and the rows of the white balance modes:
    // 1 daylight, 2 cloudy, 3 tungsten, 4 fluorescent, 5 flash, 14 fluorescent high, 17 underwater
    let (first_row, rows): (usize, &[(u16, usize)]) = match (first, cinfo.count) {
      // G3, G5, S45, S50
      (0, 2048) => (40, &[(1, 2), (2, 3), (3, 4), (4, 5), (5, 7)]),
      // Pro1
      (0x410, 2048) => (44, &[(1, 2), (2, 3), (3, 4), (4, 5), (5, 7)]),
      // G6, S60, S70
      (0x410, 3072) => (48, &[(1, 2), (2, 3), (3, 4), (4, 5), (5, 10), (14, 6), (17, 8)]),
      _ => return None,
    };
    let mode = self.wb_mode()?;
    let (_, row) = rows.iter().find(|(preset, _)| *preset == mode)?;
    let levels = first_row + row * 4;
    // The first value of the table tells if the levels are encrypted
    let key: [u16; 2] = if first == 0x410 { [0x410, 0x45f3] } else { [0, 0] };
    let level = |i: usize| (cinfo.get_force_u16(levels + i) ^ key[i & 1]) as f32;
    Some([level(1), level(0), level(3), level(2)])
  }

  /// White balance mode of the shot, 0 is auto
  fn wb_mode(&self) -> Option<u16> {
    self
      .ciff
      .find_entry(CiffTag::ShotInfo)
      .filter(|info| info.count > 7)
      .map(|info| info.get_force_u16(7))
  }

  /// EXIF Flash tag value (bit 0: flash fired) derived from Canon CIFF
  /// `CameraSettings[28]` (`FlashActivity`).
  fn flash(&self) -> Option<u16> {
    let activity = self
      .ciff
      .find_entry(CiffTag::CameraSettings)
      .filter(|entry| entry.typ == 0x1000 && entry.count > 28)
      .and_then(|entry| entry.try_u32(28))?;
    // 0xffff (-1) and 0x00ff (255, seen on EOS D30) are unknown/unset sentinels.
    match activity {
      0 => Some(0),
      0xff | 0xffff => None,
      _ => Some(1),
    }
  }

  fn create_hufftables(num: usize) -> [HuffTable; 2] {
    [Self::create_hufftable(&CRW_FIRST_TREE[num]), Self::create_hufftable(&CRW_SECOND_TREE[num])]
  }

  fn create_hufftable(table: &[u8]) -> HuffTable {
    let mut htable = HuffTable::empty();

    for i in 0..16 {
      htable.bits[i + 1] = table[i] as u32;
    }
    for i in 16..table.len() {
      htable.huffval[i - 16] = table[i] as u32;
    }

    htable.disable_cache = true;
    htable.initialize().expect("failed to initialize CRW Huffman table");
    htable
  }

  fn decode_compressed(&self, camera: &Camera, file: &RawSource, width: usize, height: usize, dummy: bool) -> Result<PixU16> {
    let lowbits = !camera.find_hint("nolowbits");
    let dectable = fetch_ciff_tag!(self.ciff, CiffTag::DecoderTable)
      .try_u32(0)
      .ok_or_else(|| decoder_error!("CRW: DecoderTable has no value"))? as usize;
    if dectable > 2 {
      return Err(decoder_error!("CRW: Unknown decoder table {}", dectable));
    }
    Self::do_decode(file, lowbits, dectable, width, height, dummy)
  }

  pub(crate) fn do_decode(file: &RawSource, lowbits: bool, dectable: usize, width: usize, height: usize, dummy: bool) -> Result<PixU16> {
    // The 2 low bits of each pixel are stored before the compressed data
    let lowbits_len = width
      .checked_mul(height)
      .map(|pixels| pixels / 4)
      .ok_or_else(|| decoder_error!("CRW: image size {}x{} overflows", width, height))?;
    let mut out = alloc_image_ok!(width, height, dummy);

    let htables = Self::create_hufftables(dectable);
    let offset = 540 + if lowbits { lowbits_len } else { 0 };
    let src = file.subview_until_eof(offset as u64)?;
    let mut pump = BitPumpJPEG::new(src);

    let mut carry: i32 = 0;
    let mut base = [0_i32; 2];
    let mut pnum = 0;
    for pixout in out.pixels_mut().as_chunks_mut::<64>().0 {
      // Decode a block of 64 differences
      let mut diffbuf = [0_i32; 64];
      let mut i: usize = 0;
      while i < 64 {
        let tbl = &htables[(i > 0) as usize];
        let leaf = tbl.huff_get_bits(&mut pump)?;
        if leaf == 0 && i != 0 {
          break;
        }
        if leaf == 0xff {
          i += 1;
          continue;
        }
        i += (leaf >> 4) as usize;
        let len = leaf & 0x0f;
        if len == 0 {
          i += 1;
          continue;
        }
        let mut diff: i32 = pump.get_bits(len)? as i32;
        if (diff & (1 << (len - 1))) == 0 {
          diff -= (1 << len) - 1;
        }
        if i < 64 {
          diffbuf[i] = diff;
        }
        i += 1;
      }
      // The sums of differences overflow for crafted data only, they wrap like
      // in release builds
      diffbuf[0] = diffbuf[0].wrapping_add(carry);
      carry = diffbuf[0];

      // Save those differences to 64 pixels adjusting the predictor as we go
      for i in 0..64 {
        // At the start of lines reset the predictor to 512
        if pnum % width == 0 {
          base[0] = 512;
          base[1] = 512;
        }
        pnum += 1;
        base[i & 1] = base[i & 1].wrapping_add(diffbuf[i]);
        pixout[i] = base[i & 1] as u16;
      }
    }

    if lowbits {
      // The compressed data follows the low bits, so they are in the file
      let low = file.subview(26, lowbits_len as u64)?;
      // Add the uncompressed 2 low bits to the decoded 8 high bits
      for (o, &c) in out.pixels_mut().as_chunks_mut::<4>().0.iter_mut().zip(low) {
        let c = c as u16;
        o[0] = (o[0] << 2) | (c) & 0x03;
        o[1] = (o[1] << 2) | (c >> 2) & 0x03;
        o[2] = (o[2] << 2) | (c >> 4) & 0x03;
        o[3] = (o[3] << 2) | (c >> 6) & 0x03;
        if width == 2672 {
          // No idea why this is needed, probably some broken camera
          if o[0] < 512 {
            o[0] += 2
          }
          if o[1] < 512 {
            o[1] += 2
          }
          if o[2] < 512 {
            o[2] += 2
          }
          if o[3] < 512 {
            o[3] += 2
          }
        }
      }
    }
    Ok(out)
  }
}

fn normalize_wb(raw_wb: [f32; 4]) -> [f32; 4] {
  debug!("CRW raw wb: {:?}", raw_wb);
  // We never have more then RGB colors so far (no RGBE etc.)
  // So we combine G1 and G2 to get RGB wb.
  let div = raw_wb[1];
  let mut norm = raw_wb;
  norm.iter_mut().for_each(|v| {
    if v.is_normal() {
      *v /= div
    }
  });
  [norm[0], (norm[1] + norm[2]) / 2.0, norm[3], f32::NAN]
}

#[cfg(test)]
mod tests {
  use super::*;

  fn ciff_with_entry(tag_and_type: u16, values: &[u8]) -> CiffIFD {
    let mut buf = values.to_vec();
    buf.extend_from_slice(&1_u16.to_le_bytes());
    buf.extend_from_slice(&tag_and_type.to_le_bytes());
    buf.extend_from_slice(&(values.len() as u32).to_le_bytes());
    buf.extend_from_slice(&0_u32.to_le_bytes());
    buf.extend_from_slice(&(values.len() as u32).to_le_bytes());
    CiffIFD::new(&buf, 0, buf.len(), 1).expect("ciff")
  }

  fn decoder_with_ciff(rawloader: &RawLoader, ciff: CiffIFD) -> CrwDecoder<'_> {
    let camera = rawloader.lookup_camera_with_everything("Canon", "Canon PowerShot G5", "");
    CrwDecoder { rawloader, ciff, camera }
  }

  fn camera_settings_bytes(len: usize, flash_activity: Option<u16>) -> Vec<u8> {
    let mut vals = vec![0_u16; len];
    if let Some(v) = flash_activity {
      vals[28] = v;
    }
    vals.into_iter().flat_map(u16::to_le_bytes).collect()
  }

  #[test]
  fn hufftables_initialize() {
    for num in 0..CRW_FIRST_TREE.len() {
      let tables = CrwDecoder::create_hufftables(num);
      assert!(tables.iter().all(|table| table.nbits > 0), "tables {num}");
    }
  }

  #[test]
  fn flash_maps_camera_settings_activity_and_ignores_invalid_entries() {
    let loader = RawLoader::new();
    let empty_source = RawSource::new_from_slice(&[]);
    let params = RawDecodeParams::default();

    for (activity, expected) in [(0, Some(0)), (1, Some(1)), (2, Some(1)), (0xff, None), (u16::MAX, None)] {
      let ciff = ciff_with_entry(CiffTag::CameraSettings as u16, &camera_settings_bytes(29, Some(activity)));
      let decoder = decoder_with_ciff(&loader, ciff);
      assert_eq!(decoder.flash(), expected, "activity={activity}");
      let meta = decoder.raw_metadata(&empty_source, &params).expect("metadata");
      assert_eq!(meta.exif.flash, expected, "activity={activity}");
    }

    // Missing CameraSettings tag
    let empty = CiffIFD::new(&[0, 0, 0, 0, 0, 0], 0, 6, 1).expect("empty ciff");
    assert_eq!(decoder_with_ciff(&loader, empty).flash(), None);
    // Wrong type (0x1800 LONG instead of 0x1000 SHORT)
    let wrong_type = ciff_with_entry(0x182d, &camera_settings_bytes(60, Some(1)));
    assert_eq!(decoder_with_ciff(&loader, wrong_type).flash(), None);
    // Truncated CameraSettings (count == 28, no index 28)
    let truncated = ciff_with_entry(CiffTag::CameraSettings as u16, &camera_settings_bytes(28, None));
    assert_eq!(decoder_with_ciff(&loader, truncated).flash(), None);
  }
}
