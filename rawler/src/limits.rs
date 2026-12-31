// SPDX-License-Identifier: LGPL-2.1-only
// Copyright The dnglab Authors

//! Memory of the image buffers of a decode
//!
//! The decoders allocate image buffers of the size a file declares. These
//! allocations are fallible: a size that overflows or memory the allocator
//! can't provide is a [`LimitError`], not an abort of the process.

use thiserror::Error;

/// An image buffer can't be allocated
#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum LimitError {
  /// The allocator can't provide the bytes, `bytes` is `u64::MAX` for a
  /// size that overflows
  #[error("Allocation of {bytes} bytes for an image failed")]
  OutOfMemory { bytes: u64 },
}

impl From<LimitError> for String {
  fn from(err: LimitError) -> Self {
    err.to_string()
  }
}

/// A buffer of `width` × `height` default values, an error if its size
/// overflows or it can't be allocated
pub(crate) fn try_vec<T: Clone + Default>(width: usize, height: usize) -> Result<Vec<T>, LimitError> {
  let len = width.checked_mul(height);
  let bytes = len.and_then(|len| len.checked_mul(size_of::<T>()));
  let (Some(len), Some(bytes)) = (len, bytes) else {
    return Err(LimitError::OutOfMemory { bytes: u64::MAX });
  };
  let mut data = Vec::new();
  data.try_reserve_exact(len).map_err(|_| LimitError::OutOfMemory { bytes: bytes as u64 })?;
  data.resize(len, T::default());
  Ok(data)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn sizes_that_cant_be_allocated_are_an_error() {
    assert_eq!(try_vec::<u16>(3, 2), Ok(vec![0; 6]));
    assert_eq!(try_vec::<u16>(usize::MAX, 2), Err(LimitError::OutOfMemory { bytes: u64::MAX }));
    // More than any allocator provides, but no overflow
    assert_eq!(try_vec::<u16>(1 << 31, 1 << 31), Err(LimitError::OutOfMemory { bytes: 1 << 63 }));
  }
}
