// SPDX-License-Identifier: LGPL-2.1-only
// Copyright 2021 Daniel Vogelbacher <daniel@chaospixel.com>

// Original Crx decoder crx.cpp was written by Alexey Danilchenko for libraw.
// Rewritten in Rust by Daniel Vogelbacher, based on logic found in
// crx.cpp and documentation done by Laurent Clévy (https://github.com/lclevy/canon_cr3).

use super::{
  BandParam, BitPump, CodecParams, CrxError, Result,
  decoder::constrain,
  mdat::{Subband, Tile},
};
use crate::decompressors::crx::{decoder::error_code_signed, rice::RiceDecoder};
use crate::safeint::SafeInt;
use log::warn;

/// QStep table for QP [0,1,2,3,4,5]
#[rustfmt::skip]
pub(super) const Q_STEP_TBL: [u32; 6] = [0x28, 0x2D, 0x33, 0x39, 0x40, 0x48];

/// Holds the QStep information for a tile
#[derive(Clone, Debug)]
#[allow(unused)]
pub struct QStep {
  /// QStep tables for each compression level
  pub q_step_tbl: Vec<u32>,
  pub width: usize,
  pub height: usize,
}

impl QStep {
  pub fn new(width: usize, height: usize) -> Self {
    Self {
      q_step_tbl: Vec::with_capacity(width * height),
      width,
      height,
    }
  }
}

impl CodecParams {
  /// Update Q parameter.
  /// Seems not to be used in real world (untested).
  pub(super) fn update_q_param(_band: &Subband, param: &mut BandParam) -> Result<()> {
    warn!("Untested routine, please send in a sample file");
    let bit_code = param.rice.adaptive_rice_decode(true, 23, 8, 0)?;
    param.q_param = ((param.q_param as i32) + error_code_signed(bit_code)).get() as u32;
    if param.rice.k() > 7 {
      Err(CrxError::General(format!(
        "Overflow while updating Q parameter: K is out of range: {}",
        param.rice.k()
      )))
    } else {
      Ok(())
    }
  }

  /// Decode line with inverse quantization
  pub(super) fn decode_line_with_iquantization(&self, band: &Subband, param: &mut BandParam, q_step: Option<&QStep>) -> super::Result<Vec<SafeInt<i32>>> {
    match param.decoded_ahead.pop_front() {
      Some(line) => line,
      None => self.decode_next_line(band, param, q_step),
    }
  }

  /// Entropy decode and inverse quantize the next line of the subband bitstream
  pub(super) fn decode_next_line(&self, band: &Subband, param: &mut BandParam, q_step: Option<&QStep>) -> super::Result<Vec<SafeInt<i32>>> {
    if band.data_size == 0 {
      return Ok(Vec::new());
    }

    // only LL bands has support_partial, but quantization is not applied to
    // LL bands. So this never happen in real world.
    if band.support_partial && q_step.is_none() {
      debug_assert_eq!(1, 2); // make sure we detect such files, then this statement can be removed
      Self::update_q_param(band, param)?;
    }

    // Entropy decode the current line, then apply inverse quantization
    self.decode_line(param)?;

    match q_step {
      Some(q_step) => {
        // new version
        let q_step_row = &q_step.q_step_tbl[(q_step.width * band.get_subband_row(param.cur_line - 1))..];
        // Quantization step of a value of the QStep table
        let step = |q: u32| constrain(band.q_step_base + ((q * band.q_step_multi as u32) >> 3) as i32, 1, 0x168000);
        let (start, rest) = param.decoded_buf_mut().split_at_mut(band.col_start_addon);
        let (mid, end) = rest.split_at_mut(band.width - band.col_end_addon - band.col_start_addon);

        // The columns before the first QStep column take its step
        if !start.is_empty() {
          let step = step(q_step_row[0]);
          start.iter_mut().for_each(|value| *value *= step);
        }
        // Each QStep value covers 1 << level_shift columns
        let cols = 1 << band.level_shift;
        let q_values = &q_step_row[..mid.len().div_ceil(cols)];
        for (chunk, &q) in mid.chunks_mut(cols).zip(q_values) {
          let step = step(q);
          chunk.iter_mut().for_each(|value| *value *= step);
        }
        // The columns after the last QStep column take its step
        if !end.is_empty() {
          let step = step(q_step_row[(mid.len() - 1) >> band.level_shift]);
          end.iter_mut().for_each(|value| *value *= step);
        }
      }
      None => {
        //eprintln!("q-param: {}", param.q_param);
        // prev. version
        let q_scale = if param.q_param / 6 >= 6 {
          Q_STEP_TBL[param.q_param as usize % 6] * (1 << (param.q_param / 6 + 26))
        } else {
          Q_STEP_TBL[param.q_param as usize % 6] >> (6 - param.q_param / 6)
        };
        // Optimization: if scale is 1, no multiplication is required
        if q_scale != 1 {
          let q_scale = q_scale as i32;
          param.decoded_buf_mut().iter_mut().for_each(|value| *value *= q_scale);
        }
      }
    }
    Ok(Vec::from(param.decoded_buf()))
  }
}

impl Tile {
  /// Predict symbol for QP table
  /// This uses MED but depending on the column position,
  /// b-c or d-b is used as delta_h
  fn predict_qp_symbol(left: i32, top: i32, delta_h: i32, delta_v: i32) -> i32 {
    match ((delta_v < 0) ^ (delta_h < 0), (left < top) ^ (delta_h < 0)) {
      (false, false) | (false, true) => left + delta_h,
      (true, false) => left,
      (true, true) => top,
    }
  }

  /// Make the QStep table out of the QP table
  fn make_qstep(&self, params: &CodecParams, qp_table: Vec<i32>) -> Result<Vec<QStep>> {
    debug_assert!(params.levels <= 3 && params.levels > 0);
    let qp_width = (self.plane_width >> 3) + if self.plane_width & 7 != 0 { 1 } else { 0 };
    let qp_height = (self.plane_height >> 1) + (self.plane_height & 1);
    let qp_height4 = (self.plane_height >> 2) + if self.plane_height & 3 > 0 { 1 } else { 0 };
    let qp_height8 = (self.plane_height >> 3) + if self.plane_height & 7 > 0 { 1 } else { 0 };

    let mut q_steps = Vec::with_capacity(params.levels as usize);

    // Lookup function into Q_STEP_TBL
    let q_lookup = |quant_val: i32| -> u32 {
      //eprintln!("quant_val: {quant_val}");
      if quant_val / 6 >= 6 {
        // Original code uses obscure calculation:
        //
        //   Q_STEP_TBL[quant_val as usize % 6] * (1 << (quant_val as u32 / 6 + 26))
        //
        // But this branch is only selected when (quant_val / 6) is >= 6, so the bit shift count
        // is always 6 + 26 = 32 or even higher!
        // The shl operand is a 32 bit value, so maximum count for shift is 31. x86 processors do mask
        // the shift count to 0x1F, so this calculation would lead to 0 - which produces
        // artifacts in decompressed image.
        //
        // To fix these artifacts and shl overflow, we skip the multiplication
        // and use wrapping_shl() which auto-apply bit masking.
        Q_STEP_TBL[quant_val as usize % 6].wrapping_shl(quant_val as u32 / 6 + 26)
      } else {
        Q_STEP_TBL[quant_val as usize % 6] >> (6 - quant_val / 6)
      }
    };

    // Iterate 3, 2, 1
    for level in (1..=params.levels).rev() {
      match level {
        3 => {
          let mut q_step = QStep::new(qp_width, qp_height8);
          for qp_row in 0..qp_height8 {
            let row0_idx = qp_width * std::cmp::min(4 * qp_row + 0, qp_height - 1);
            let row1_idx = qp_width * std::cmp::min(4 * qp_row + 1, qp_height - 1);
            let row2_idx = qp_width * std::cmp::min(4 * qp_row + 2, qp_height - 1);
            let row3_idx = qp_width * std::cmp::min(4 * qp_row + 3, qp_height - 1);
            for qp_col in 0..qp_width {
              let qp_sum = qp_table[row0_idx + qp_col] + qp_table[row1_idx + qp_col] + qp_table[row2_idx + qp_col] + qp_table[row3_idx + qp_col];
              let quant_val = if qp_sum.is_negative() {
                (qp_sum + 3) / 4 // Round?
              } else {
                qp_sum / 4
              };

              let x = q_lookup(quant_val);
              //eprintln!("QSTEP 8: {:?}", x);
              q_step.q_step_tbl.push(x);
            }
          }
          debug_assert_eq!(q_step.q_step_tbl.len(), qp_width * qp_height8);

          q_steps.push(q_step);
        }
        2 => {
          let mut q_step = QStep::new(qp_width, qp_height4);
          for qp_row in 0..qp_height4 {
            let row0_idx = qp_width * std::cmp::min(2 * qp_row + 0, qp_height - 1);
            let row1_idx = qp_width * std::cmp::min(2 * qp_row + 1, qp_height - 1);
            for qp_col in 0..qp_width {
              let quant_val = (qp_table[row0_idx + qp_col] + qp_table[row1_idx + qp_col]) / 2;
              let x = q_lookup(quant_val);
              //eprintln!("QSTEP 4: {:?}", x);
              q_step.q_step_tbl.push(x);
            }
          }
          debug_assert_eq!(q_step.q_step_tbl.len(), qp_width * qp_height4);
          //eprintln!("4: {:?}, {:?}", q_step.q_step_tbl[405], q_step.q_step_tbl[8433]);
          q_steps.push(q_step);
        }
        1 => {
          //println!("1 qp_height: {}, qp_width: {}", qp_height, qp_width);
          let mut q_step = QStep::new(qp_width, qp_height);
          for qp_row in 0..qp_height {
            for qp_col in 0..qp_width {
              let quant_val = qp_table[(qp_row * qp_width) + qp_col];
              let x = q_lookup(quant_val);
              //eprintln!("QSTEP 0: {:?}", x);
              q_step.q_step_tbl.push(x);
            }
          }
          debug_assert_eq!(q_step.q_step_tbl.len(), qp_width * qp_height);
          q_steps.push(q_step);
        }
        _ => {
          return Err(CrxError::General(format!("Unsupported level while generating qstep data: {}", level)));
        }
      }
    }
    Ok(q_steps)
  }

  pub(super) fn generate_qstep_table(&mut self, params: &CodecParams, data: &[u8]) -> Result<()> {
    match self.qp_data.as_ref() {
      Some(qp_data) => {
        //println!("generate: size: {}", qp_data.mdat_qp_data_size);
        let mdat_qp = &data[self.data_offset..self.data_offset + qp_data.mdat_qp_data_size as usize];
        let bitpump = BitPump::new(mdat_qp);
        let mut rice = RiceDecoder::new(bitpump);

        let qp_width = (self.plane_width >> 3) + if self.plane_width & 7 != 0 { 1 } else { 0 };
        let qp_height = (self.plane_height >> 1) + (self.plane_height & 1);
        let total_qp = qp_width * qp_height;

        //eprintln!("tile: {} {}", self.width, self.height);
        //eprintln!("qp_width: {}, qp_height: {}, total_qp: {}", qp_width, qp_height, total_qp);

        // Line length is width + one additional pixel at start end end (same as for pixel decoding)
        let line_len = 1 + qp_width + 1;
        let mut line_buf = [vec![0; line_len], vec![0; line_len]];
        let mut qp_table = vec![0; total_qp];

        for qp_row in 0..qp_height {
          let mut line_pos = 1; // start at first real coeff x (skip a)
          if qp_row == 0 {
            // For first top row
            line_buf[1][line_pos - 1] = 0; // init coeff a
            for _ in (0..qp_width).rev() {
              let x = line_buf[1][line_pos - 1]; // x = a
              let qp = rice.adaptive_rice_decode(true, 23, 8, 7)?;
              line_buf[1][line_pos] = (x + error_code_signed(qp)).get();
              line_pos += 1;
            }
            line_buf[1][line_pos] = line_buf[1][line_pos - 1] + 1;
          } else {
            // For all other rows
            line_buf[1][line_pos - 1] = line_buf[0][line_pos]; // init coeff a = b
            // delta_h = b-c
            let mut delta_h = line_buf[0][line_pos] - line_buf[0][line_pos - 1];
            for width in (0..qp_width).rev() {
              let a = line_buf[1][line_pos - 1];
              let b = line_buf[0][line_pos];
              let c = line_buf[0][line_pos - 1];
              let d = line_buf[0][line_pos + 1];
              let x = Self::predict_qp_symbol(a, b, delta_h, c - a);
              let qp = rice.adaptive_rice_decode(false, 23, 8, 0)?;
              line_buf[1][line_pos] = (x + error_code_signed(qp)).get();
              if width > 0 {
                delta_h = d - b;
                rice.update_k_param((qp + 2 * delta_h.unsigned_abs()) >> 1, 7);
              } else {
                rice.update_k_param(qp, 7);
              }
              line_pos += 1;
            }
            line_buf[1][line_pos] = line_buf[1][line_pos - 1] + 1;
          }

          for qp_col in 0..qp_width {
            qp_table[(qp_row * qp_width) + qp_col] = line_buf[1][qp_col + 1] + 4;
          }
          line_buf.swap(0, 1);
        }

        //for qp in &qp_table {
        //eprintln!("QP: {}", qp);
        //}
        //eprintln!("QP: {:?}", &qp_table[..]);

        self.q_step = Some(self.make_qstep(params, qp_table)?);
        Ok(())
      }
      None => Ok(()),
    }
  }
}
