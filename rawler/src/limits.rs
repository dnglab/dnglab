// SPDX-License-Identifier: LGPL-2.1-only
// Copyright The dnglab Authors

//! Limits of the image buffers of a decode
//!
//! The decoders allocate image buffers of the size a file declares. These
//! allocations are fallible: a size that overflows or memory the allocator
//! can't provide is a [`LimitError`], not an abort of the process.
//!
//! An application that decodes files it doesn't trust can also set
//! [`Limits`] in [`RawDecodeParams::limits`], to refuse images that are larger
//! than it wants to process before they are allocated. No limits are set by
//! default.
//!
//! [`RawDecodeParams::limits`]: crate::decoders::RawDecodeParams::limits

use std::cell::Cell;

use thiserror::Error;

/// Limits of a decode, see [the module](self)
///
/// The decoder returned by [`crate::get_decoder()`] applies the limits of
/// the [`RawDecodeParams`](crate::decoders::RawDecodeParams) it is called with:
///
/// - `max_pixels` limits the width × height of the raw image. With it,
///   [`Decoder::raw_image()`](crate::decoders::Decoder::raw_image) reads the
///   size of the image (a dummy decode, which allocates no pixels) before it
///   decodes the pixels.
/// - `max_alloc_bytes` limits the bytes of each image buffer that the decoder
///   allocates on the calling thread, for the raw image and the previews of
///   all calls that take the parameters. Buffers allocated by threads of a
///   parallel decode, by other libraries (e.g. JPEG previews) and the
///   metadata are not limited.
#[derive(Clone, Copy, Debug, Default, Hash, PartialEq, Eq)]
#[non_exhaustive]
pub struct Limits {
  /// Maximum width × height of the raw image, unlimited if `None`
  pub max_pixels: Option<u64>,
  /// Maximum bytes of one image buffer, unlimited if `None`
  pub max_alloc_bytes: Option<u64>,
}

impl Limits {
  /// No limits, the default
  pub const NONE: Self = Self {
    max_pixels: None,
    max_alloc_bytes: None,
  };

  /// The limits with `max_pixels`
  pub const fn with_max_pixels(self, max_pixels: u64) -> Self {
    Self {
      max_pixels: Some(max_pixels),
      ..self
    }
  }

  /// The limits with `max_alloc_bytes`
  pub const fn with_max_alloc_bytes(self, max_alloc_bytes: u64) -> Self {
    Self {
      max_alloc_bytes: Some(max_alloc_bytes),
      ..self
    }
  }

  /// An error if an image of `width` × `height` pixels exceeds `max_pixels`
  pub fn check_pixels(&self, width: usize, height: usize) -> Result<(), LimitError> {
    let (width, height) = (width as u64, height as u64);
    match self.max_pixels {
      Some(limit) if width.checked_mul(height).is_none_or(|pixels| pixels > limit) => Err(LimitError::Pixels { width, height, limit }),
      _ => Ok(()),
    }
  }

  /// Runs `f` with the limits applied to the image buffers that are
  /// allocated on this thread
  pub(crate) fn scope<R>(&self, f: impl FnOnce() -> R) -> R {
    /// Restores the limits of the enclosing scope, also if `f` panics
    struct Restore(Limits);
    impl Drop for Restore {
      fn drop(&mut self) {
        CURRENT.with(|current| current.set(self.0));
      }
    }
    let _restore = Restore(CURRENT.with(|current| current.replace(*self)));
    f()
  }
}

thread_local! {
  /// Limits of the decode on this thread
  static CURRENT: Cell<Limits> = const { Cell::new(Limits::NONE) };
}

/// An image exceeds a [`Limits`] or can't be allocated
#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum LimitError {
  /// The allocator can't provide the bytes, `bytes` is `u64::MAX` for a
  /// size that overflows
  #[error("Allocation of {bytes} bytes for an image failed")]
  OutOfMemory { bytes: u64 },
  /// The raw image has more pixels than [`Limits::max_pixels`]
  #[error("Image of {width}x{height} pixels exceeds the limit of {limit} pixels")]
  Pixels { width: u64, height: u64, limit: u64 },
  /// An image buffer is larger than [`Limits::max_alloc_bytes`]
  #[error("Allocation of {bytes} bytes for an image exceeds the limit of {limit} bytes")]
  AllocBytes { bytes: u64, limit: u64 },
}

impl From<LimitError> for String {
  fn from(err: LimitError) -> Self {
    err.to_string()
  }
}

/// Bytes of a buffer of `width` × `height` values of `T`, an error if they
/// overflow or exceed the `max_alloc_bytes` of the current decode
pub(crate) fn check_alloc<T>(width: usize, height: usize) -> Result<usize, LimitError> {
  let Some(bytes) = width.checked_mul(height).and_then(|len| len.checked_mul(size_of::<T>())) else {
    return Err(LimitError::OutOfMemory { bytes: u64::MAX });
  };
  match CURRENT.with(|current| current.get().max_alloc_bytes) {
    Some(limit) if bytes as u64 > limit => Err(LimitError::AllocBytes { bytes: bytes as u64, limit }),
    _ => Ok(bytes),
  }
}

/// A buffer of `width` × `height` default values, an error if its size
/// overflows, exceeds the limits of the current decode or can't be allocated
pub(crate) fn try_vec<T: Clone + Default>(width: usize, height: usize) -> Result<Vec<T>, LimitError> {
  let bytes = check_alloc::<T>(width, height)?;
  let len = width * height;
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

  #[test]
  fn alloc_limit_applies_in_its_scope() {
    let limits = Limits::default().with_max_alloc_bytes(12);
    limits.scope(|| {
      assert_eq!(try_vec::<u16>(3, 2), Ok(vec![0; 6]));
      assert_eq!(try_vec::<u16>(7, 1), Err(LimitError::AllocBytes { bytes: 14, limit: 12 }));
      // An inner scope replaces the limits, until it ends
      Limits::NONE.scope(|| assert!(try_vec::<u16>(7, 1).is_ok()));
      assert!(try_vec::<u16>(7, 1).is_err());
    });
    assert!(try_vec::<u16>(7, 1).is_ok());
    // The limits of a scope that panicked end, too
    let _ = std::panic::catch_unwind(|| limits.scope(|| panic!("decoder failed")));
    assert!(try_vec::<u16>(7, 1).is_ok());
  }

  #[test]
  fn pixel_limit() {
    let limits = Limits::default().with_max_pixels(100);
    assert_eq!(limits.check_pixels(10, 10), Ok(()));
    assert_eq!(
      limits.check_pixels(101, 1),
      Err(LimitError::Pixels {
        width: 101,
        height: 1,
        limit: 100
      })
    );
    assert!(limits.check_pixels(usize::MAX, usize::MAX).is_err());
    assert_eq!(Limits::NONE.check_pixels(usize::MAX, usize::MAX), Ok(()));
  }
}
