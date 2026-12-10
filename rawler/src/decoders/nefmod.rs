use image::DynamicImage;
use log::debug;
use log::warn;
use serde::Deserialize;
use serde::Serialize;
use std::cmp::Reverse;


unsafe extern "C" {
  fn rapidraw_decode_nef_he(
    input: *const u8,
    input_len: usize,
    output: *mut *mut u16,
    width: *mut u32,
    height: *mut u32,
  ) -> i32;

  fn rapidraw_free_nef_he(pixels: *mut u16);
}


pub fn decode_nikon_he_bridge(
  input: &[u8],
) -> std::result::Result<(Vec<u16>, u32, u32), i32> {
  let mut output: *mut u16 = std::ptr::null_mut();
  let mut width: u32 = 0;
  let mut height: u32 = 0;

  #[cfg(debug_assertions)]
  eprintln!(
    "[Nikon HE] Calling decoder bridge: input_bytes={}",
    input.len()
  );

  let result = unsafe {
    rapidraw_decode_nef_he(
      input.as_ptr(),
                           input.len(),
                           &mut output,
                           &mut width,
                           &mut height,
    )
  };

  #[cfg(debug_assertions)]
  eprintln!(
    "[Nikon HE] Bridge returned: code={}, width={}, height={}, output_null={}",
    result,
    width,
    height,
    output.is_null()
  );

  if result != 0 {
    return Err(result);
  }

  if output.is_null() || width == 0 || height == 0 {
    if !output.is_null() {
      unsafe {
        rapidraw_free_nef_he(output);
      }
    }
    return Err(-2);
  }

  let count = match (width as usize).checked_mul(height as usize) {
    Some(count) => count,
    None => {
      unsafe {
        rapidraw_free_nef_he(output);
      }
      return Err(-3);
    }
  };

  #[cfg(debug_assertions)]
  eprintln!(
    "[Nikon HE] Copying decoded pixel data: width={}, height={}, pixel_count={}",
    width,
    height,
    count
  );

  let pixels = unsafe {
    let data = std::slice::from_raw_parts(output, count);
    let copy = data.to_vec();
    rapidraw_free_nef_he(output);
    copy
  };

  Ok((pixels, width, height))
}


