// SPDX-License-Identifier: LGPL-2.1
// Copyright 2026 Daniel Vogelbacher <daniel@chaospixel.com>

//! Integers with overflow checks that do not depend on the build profile
//!
//! Decompressors often work with integer ranges that are not documented.
//! [`SafeInt<T>`] wraps a primitive integer and implements the integer
//! operators for it. Whether these operators check for overflow is decided
//! by this module and not by the `overflow-checks` setting of the profile:
//!
//! - With checks on, an operation that overflows panics with the operands
//!   and the location of the caller, like the overflow checks of Rust.
//!   [`SafeInt::cast`], [`SafeInt::assert_bits`] and [`SafeInt::assert_range`]
//!   panic if the value does not fit.
//! - With checks off, every operation wraps like the `wrapping_*` methods
//!   of the primitive types, and the assertions compile to nothing. This
//!   keeps hot loops free of branches, so they can be vectorized.
//!
//! The checks are on in builds with `debug_assertions` (dev and test
//! builds) and in every build with the feature `safeint-checks`, for example
//! `cargo build --release --features rawler/safeint-checks`. See [`CHECKS`].
//!
//! Fuzz builds (`cfg(fuzzing)`) have `debug_assertions`, but the checks are
//! off there unless the feature is enabled: crafted data overflows and
//! leaves every range, so fuzzers see the behaviour of release builds. The
//! checks are meant to find overflows in real files.
//!
//! Wraps that the format requires, for example arithmetic modulo 2^16, use
//! the explicit `wrapping_*` methods, which never check.
//!
//! ```
//! use rawler::safeint::SafeInt;
//!
//! let diff = SafeInt::new(-1234_i32).assert_bits(17);
//! let pred = SafeInt::new(1000_i32) + 2000 - 500;
//! let pixel: u16 = (pred + diff).cast::<u16>().get();
//! assert_eq!(pixel, 1266);
//! ```

use std::fmt;
use std::hash::Hash;
use std::ops::{
  Add, AddAssign, BitAnd, BitAndAssign, BitOr, BitOrAssign, BitXor, BitXorAssign, Div, DivAssign, Mul, MulAssign, Neg, Not, RangeBounds, Rem, RemAssign, Shl,
  ShlAssign, Shr, ShrAssign, Sub, SubAssign,
};

use num::traits::AsPrimitive;

/// `true` if operations on [`SafeInt`] check for overflow and range violations
pub const CHECKS: bool = cfg!(any(feature = "safeint-checks", all(debug_assertions, not(fuzzing))));

/// Integer with overflow checks that can be turned on and off independently
/// of the build profile, see the [module documentation](self).
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct SafeInt<T>(T);

mod private {
  pub trait Sealed {}
}

/// Primitive integer types that [`SafeInt`] can hold
pub trait SafeIntPrimitive:
  private::Sealed
  + Copy
  + Default
  + Eq
  + Ord
  + Hash
  + fmt::Debug
  + fmt::Display
  + Div<Output = Self>
  + Rem<Output = Self>
  + BitAnd<Output = Self>
  + BitOr<Output = Self>
  + BitXor<Output = Self>
  + Not<Output = Self>
  + 'static
{
  #[doc(hidden)]
  const BITS: u32;
  #[doc(hidden)]
  fn checked_add(self, rhs: Self) -> Option<Self>;
  #[doc(hidden)]
  fn checked_sub(self, rhs: Self) -> Option<Self>;
  #[doc(hidden)]
  fn checked_mul(self, rhs: Self) -> Option<Self>;
  #[doc(hidden)]
  fn checked_shl(self, rhs: u32) -> Option<Self>;
  #[doc(hidden)]
  fn checked_shr(self, rhs: u32) -> Option<Self>;
  #[doc(hidden)]
  fn wrapping_add(self, rhs: Self) -> Self;
  #[doc(hidden)]
  fn wrapping_sub(self, rhs: Self) -> Self;
  #[doc(hidden)]
  fn wrapping_mul(self, rhs: Self) -> Self;
  #[doc(hidden)]
  fn wrapping_shl(self, rhs: u32) -> Self;
  #[doc(hidden)]
  fn wrapping_shr(self, rhs: u32) -> Self;
  /// The value as shift amount, `None` if it is negative or too large for `u32`
  #[doc(hidden)]
  fn shift_amount(self) -> Option<u32>;
  /// The value as shift amount, truncated like `as u32`
  #[doc(hidden)]
  fn wrapping_shift_amount(self) -> u32;
}

macro_rules! impl_prim {
  ($($t:ty)*) => {$(
    impl private::Sealed for $t {}

    impl SafeIntPrimitive for $t {
      const BITS: u32 = <$t>::BITS;

      #[inline(always)]
      fn checked_add(self, rhs: Self) -> Option<Self> {
        <$t>::checked_add(self, rhs)
      }

      #[inline(always)]
      fn checked_sub(self, rhs: Self) -> Option<Self> {
        <$t>::checked_sub(self, rhs)
      }

      #[inline(always)]
      fn checked_mul(self, rhs: Self) -> Option<Self> {
        <$t>::checked_mul(self, rhs)
      }

      #[inline(always)]
      fn checked_shl(self, rhs: u32) -> Option<Self> {
        <$t>::checked_shl(self, rhs)
      }

      #[inline(always)]
      fn checked_shr(self, rhs: u32) -> Option<Self> {
        <$t>::checked_shr(self, rhs)
      }

      #[inline(always)]
      fn wrapping_add(self, rhs: Self) -> Self {
        <$t>::wrapping_add(self, rhs)
      }

      #[inline(always)]
      fn wrapping_sub(self, rhs: Self) -> Self {
        <$t>::wrapping_sub(self, rhs)
      }

      #[inline(always)]
      fn wrapping_mul(self, rhs: Self) -> Self {
        <$t>::wrapping_mul(self, rhs)
      }

      #[inline(always)]
      fn wrapping_shl(self, rhs: u32) -> Self {
        <$t>::wrapping_shl(self, rhs)
      }

      #[inline(always)]
      fn wrapping_shr(self, rhs: u32) -> Self {
        <$t>::wrapping_shr(self, rhs)
      }

      #[inline(always)]
      fn shift_amount(self) -> Option<u32> {
        u32::try_from(self).ok()
      }

      #[inline(always)]
      fn wrapping_shift_amount(self) -> u32 {
        AsPrimitive::<u32>::as_(self)
      }
    }

    impl From<SafeInt<$t>> for $t {
      #[inline(always)]
      fn from(v: SafeInt<$t>) -> Self {
        v.0
      }
    }

    impl Add<SafeInt<$t>> for $t {
      type Output = SafeInt<$t>;

      #[inline(always)]
      #[track_caller]
      fn add(self, rhs: SafeInt<$t>) -> SafeInt<$t> {
        SafeInt(self) + rhs
      }
    }

    impl Sub<SafeInt<$t>> for $t {
      type Output = SafeInt<$t>;

      #[inline(always)]
      #[track_caller]
      fn sub(self, rhs: SafeInt<$t>) -> SafeInt<$t> {
        SafeInt(self) - rhs
      }
    }

    impl Mul<SafeInt<$t>> for $t {
      type Output = SafeInt<$t>;

      #[inline(always)]
      #[track_caller]
      fn mul(self, rhs: SafeInt<$t>) -> SafeInt<$t> {
        SafeInt(self) * rhs
      }
    }
  )*};
}

impl_prim!(i8 i16 i32 i64 isize u8 u16 u32 u64 usize);

/// Operations only for signed types, `$u` is the unsigned type of the same width
macro_rules! impl_signed {
  ($($t:ty => $u:ty),*) => {$(
    impl Neg for SafeInt<$t> {
      type Output = Self;

      #[inline(always)]
      #[track_caller]
      fn neg(self) -> Self {
        SafeInt(if CHECKS {
          match self.0.checked_neg() {
            Some(r) => r,
            None => unary_overflow("-", self.0),
          }
        } else {
          self.0.wrapping_neg()
        })
      }
    }

    impl SafeInt<$t> {
      /// Absolute value
      ///
      /// With checks on, it panics for `MIN`. With checks off, the absolute
      /// value of `MIN` is `MIN`, like the primitive `wrapping_abs`.
      #[inline(always)]
      #[track_caller]
      pub fn abs(self) -> Self {
        SafeInt(if CHECKS {
          match self.0.checked_abs() {
            Some(r) => r,
            None => unary_overflow("abs", self.0),
          }
        } else {
          self.0.wrapping_abs()
        })
      }

      /// Absolute value as unsigned type, which can't overflow
      #[inline(always)]
      pub fn unsigned_abs(self) -> SafeInt<$u> {
        SafeInt(self.0.unsigned_abs())
      }
    }
  )*};
}

impl_signed!(i8 => u8, i16 => u16, i32 => u32, i64 => u64, isize => usize);

// Panics for failed checks. They are outside of the operators and take the
// values by value: a reference to a value would force it out of registers in
// the hot path of the checked operation, which makes it about three times
// slower. They report the location of the caller of the operator.

#[cold]
#[inline(never)]
#[track_caller]
fn overflow<L: fmt::Display, R: fmt::Display>(lhs: L, op: &'static str, rhs: R) -> ! {
  panic!("SafeInt overflow: {lhs} {op} {rhs}")
}

#[cold]
#[inline(never)]
#[track_caller]
fn unary_overflow<T: fmt::Display>(op: &'static str, v: T) -> ! {
  panic!("SafeInt overflow: {op}({v})")
}

#[cold]
#[inline(never)]
#[track_caller]
fn cast_overflow<T: fmt::Display>(v: T, ty: &'static str) -> ! {
  panic!("SafeInt cast overflow: {v} does not fit into {ty}")
}

#[cold]
#[inline(never)]
#[track_caller]
fn bits_violation<T: fmt::Display>(v: T, bits: u32) -> ! {
  if bits == 0 {
    panic!("SafeInt assert_bits() needs at least 1 bit");
  }
  panic!("SafeInt range violation: {v} does not fit into {bits} bits")
}

#[cold]
#[inline(never)]
#[track_caller]
fn range_violation<T: fmt::Display, R: fmt::Debug>(v: T, range: R) -> ! {
  panic!("SafeInt range violation: {v} is out of {range:?}")
}

impl<T> SafeInt<T> {
  /// Wrap a primitive integer
  #[inline(always)]
  pub const fn new(v: T) -> Self {
    Self(v)
  }
}

impl<T: SafeIntPrimitive> SafeInt<T> {
  /// The primitive integer
  #[inline(always)]
  pub fn get(self) -> T {
    self.0
  }

  /// Add and wrap around on overflow, also if checks are on
  #[inline(always)]
  pub fn wrapping_add(self, rhs: impl Into<Self>) -> Self {
    Self(self.0.wrapping_add(rhs.into().0))
  }

  /// Subtract and wrap around on overflow, also if checks are on
  #[inline(always)]
  pub fn wrapping_sub(self, rhs: impl Into<Self>) -> Self {
    Self(self.0.wrapping_sub(rhs.into().0))
  }

  /// Multiply and wrap around on overflow, also if checks are on
  #[inline(always)]
  pub fn wrapping_mul(self, rhs: impl Into<Self>) -> Self {
    Self(self.0.wrapping_mul(rhs.into().0))
  }

  /// Shift left like the primitive `wrapping_shl`: shifted out bits are
  /// lost and the shift amount is masked to the bit width of `T`, also if
  /// checks are on
  #[inline(always)]
  pub fn wrapping_shl(self, rhs: u32) -> Self {
    Self(self.0.wrapping_shl(rhs))
  }

  /// Convert to another integer type
  ///
  /// With checks on, it panics if the value does not fit into `U`. With
  /// checks off, it converts like `as`.
  #[inline(always)]
  #[track_caller]
  pub fn cast<U>(self) -> SafeInt<U>
  where
    T: AsPrimitive<U>,
    U: SafeIntPrimitive + TryFrom<T>,
  {
    if CHECKS && U::try_from(self.0).is_err() {
      cast_overflow(self.0, std::any::type_name::<U>());
    }
    SafeInt(self.0.as_())
  }

  /// Convert to another integer type like `as`, also if checks are on
  ///
  /// This is for intended truncation, or to reinterpret the bits of a
  /// signed value as unsigned or the other way round.
  #[inline(always)]
  pub fn wrapping_cast<U>(self) -> SafeInt<U>
  where
    T: AsPrimitive<U>,
    U: SafeIntPrimitive,
  {
    SafeInt(self.0.as_())
  }

  /// Check that the value fits into `bits` bits
  ///
  /// For signed types, the range is `-2^(bits-1)..=2^(bits-1)-1`, for
  /// unsigned types `0..=2^bits-1`. `bits` must be at least 1. With checks
  /// off, this does nothing.
  #[inline(always)]
  #[track_caller]
  pub fn assert_bits(self, bits: u32) -> Self {
    if CHECKS {
      // Shift the value to the top and back, which extends the sign of
      // signed types and zeros of unsigned types.
      let fits = bits >= T::BITS || (bits > 0 && self.0.wrapping_shl(T::BITS - bits).wrapping_shr(T::BITS - bits) == self.0);
      if !fits {
        bits_violation(self.0, bits);
      }
    }
    self
  }

  /// Check that the value is in `range`, for example `0..=65535`
  ///
  /// With checks off, this does nothing.
  #[inline(always)]
  #[track_caller]
  pub fn assert_range<R: RangeBounds<T> + fmt::Debug>(self, range: R) -> Self {
    if CHECKS && !range.contains(&self.0) {
      range_violation(self.0, range);
    }
    self
  }
}

impl<T: SafeIntPrimitive> From<T> for SafeInt<T> {
  #[inline(always)]
  fn from(v: T) -> Self {
    Self(v)
  }
}

impl<T: fmt::Debug> fmt::Debug for SafeInt<T> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    fmt::Debug::fmt(&self.0, f)
  }
}

impl<T: fmt::Display> fmt::Display for SafeInt<T> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    fmt::Display::fmt(&self.0, f)
  }
}

impl<T: SafeIntPrimitive> PartialEq<T> for SafeInt<T> {
  #[inline(always)]
  fn eq(&self, other: &T) -> bool {
    self.0 == *other
  }
}

impl<T: SafeIntPrimitive> PartialOrd<T> for SafeInt<T> {
  #[inline(always)]
  fn partial_cmp(&self, other: &T) -> Option<std::cmp::Ordering> {
    Some(self.0.cmp(other))
  }
}

/// Operators that check for overflow
macro_rules! impl_checked_op {
  ($op:ident, $method:ident, $op_assign:ident, $method_assign:ident, $checked:ident, $wrapping:ident, $sym:literal) => {
    impl<T: SafeIntPrimitive> $op for SafeInt<T> {
      type Output = Self;

      #[inline(always)]
      #[track_caller]
      fn $method(self, rhs: Self) -> Self {
        SafeInt(if CHECKS {
          match self.0.$checked(rhs.0) {
            Some(r) => r,
            None => overflow(self.0, $sym, rhs.0),
          }
        } else {
          self.0.$wrapping(rhs.0)
        })
      }
    }

    impl<T: SafeIntPrimitive> $op<T> for SafeInt<T> {
      type Output = Self;

      #[inline(always)]
      #[track_caller]
      fn $method(self, rhs: T) -> Self {
        <Self as $op>::$method(self, SafeInt(rhs))
      }
    }

    impl<T: SafeIntPrimitive> $op_assign for SafeInt<T> {
      #[inline(always)]
      #[track_caller]
      fn $method_assign(&mut self, rhs: Self) {
        *self = <Self as $op>::$method(*self, rhs);
      }
    }

    impl<T: SafeIntPrimitive> $op_assign<T> for SafeInt<T> {
      #[inline(always)]
      #[track_caller]
      fn $method_assign(&mut self, rhs: T) {
        *self = <Self as $op>::$method(*self, SafeInt(rhs));
      }
    }
  };
}

impl_checked_op!(Add, add, AddAssign, add_assign, checked_add, wrapping_add, "+");
impl_checked_op!(Sub, sub, SubAssign, sub_assign, checked_sub, wrapping_sub, "-");
impl_checked_op!(Mul, mul, MulAssign, mul_assign, checked_mul, wrapping_mul, "*");

/// Operators that behave like the primitive operators in every mode
///
/// Division by zero and `MIN / -1` panic like for primitive integers, the
/// bitwise operators cannot overflow.
macro_rules! impl_forward_op {
  ($op:ident, $method:ident, $op_assign:ident, $method_assign:ident) => {
    impl<T: SafeIntPrimitive> $op for SafeInt<T> {
      type Output = Self;

      #[inline(always)]
      #[track_caller]
      fn $method(self, rhs: Self) -> Self {
        SafeInt(self.0.$method(rhs.0))
      }
    }

    impl<T: SafeIntPrimitive> $op<T> for SafeInt<T> {
      type Output = Self;

      #[inline(always)]
      #[track_caller]
      fn $method(self, rhs: T) -> Self {
        SafeInt(self.0.$method(rhs))
      }
    }

    impl<T: SafeIntPrimitive> $op_assign for SafeInt<T> {
      #[inline(always)]
      #[track_caller]
      fn $method_assign(&mut self, rhs: Self) {
        self.0 = self.0.$method(rhs.0);
      }
    }

    impl<T: SafeIntPrimitive> $op_assign<T> for SafeInt<T> {
      #[inline(always)]
      #[track_caller]
      fn $method_assign(&mut self, rhs: T) {
        self.0 = self.0.$method(rhs);
      }
    }
  };
}

impl_forward_op!(Div, div, DivAssign, div_assign);
impl_forward_op!(Rem, rem, RemAssign, rem_assign);
impl_forward_op!(BitAnd, bitand, BitAndAssign, bitand_assign);
impl_forward_op!(BitOr, bitor, BitOrAssign, bitor_assign);
impl_forward_op!(BitXor, bitxor, BitXorAssign, bitxor_assign);

impl<T: SafeIntPrimitive> Not for SafeInt<T> {
  type Output = Self;

  #[inline(always)]
  fn not(self) -> Self {
    SafeInt(!self.0)
  }
}

/// Shift left, the shift amount can be any primitive integer type
///
/// With checks on, it panics if the shift amount is not less than the bit
/// width of `T`, or if set bits are shifted out. The latter is stricter than
/// the overflow checks of Rust: a shift that is meant to drop bits uses
/// [`SafeInt::wrapping_shl`].
impl<T: SafeIntPrimitive, R: SafeIntPrimitive> Shl<R> for SafeInt<T> {
  type Output = Self;

  #[inline(always)]
  #[track_caller]
  fn shl(self, rhs: R) -> Self {
    SafeInt(if CHECKS {
      let r = rhs.shift_amount().and_then(|n| self.0.checked_shl(n).filter(|r| r.wrapping_shr(n) == self.0));
      match r {
        Some(r) => r,
        None => overflow(self.0, "<<", rhs),
      }
    } else {
      self.0.wrapping_shl(rhs.wrapping_shift_amount())
    })
  }
}

/// Shift right, the shift amount can be any primitive integer type
///
/// With checks on, it panics if the shift amount is not less than the bit
/// width of `T`. The shifted out bits are dropped in every mode.
impl<T: SafeIntPrimitive, R: SafeIntPrimitive> Shr<R> for SafeInt<T> {
  type Output = Self;

  #[inline(always)]
  #[track_caller]
  fn shr(self, rhs: R) -> Self {
    SafeInt(if CHECKS {
      match rhs.shift_amount().and_then(|n| self.0.checked_shr(n)) {
        Some(r) => r,
        None => overflow(self.0, ">>", rhs),
      }
    } else {
      self.0.wrapping_shr(rhs.wrapping_shift_amount())
    })
  }
}

impl<T: SafeIntPrimitive, R: SafeIntPrimitive> ShlAssign<R> for SafeInt<T> {
  #[inline(always)]
  #[track_caller]
  fn shl_assign(&mut self, rhs: R) {
    *self = *self << rhs;
  }
}

impl<T: SafeIntPrimitive, R: SafeIntPrimitive> ShrAssign<R> for SafeInt<T> {
  #[inline(always)]
  #[track_caller]
  fn shr_assign(&mut self, rhs: R) {
    *self = *self >> rhs;
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn ops_match_primitives() {
    crate::init_test_logger();
    let (pa, pb) = (1000_i32, -37_i32);
    let (a, b) = (SafeInt::new(pa), SafeInt::new(pb));

    assert_eq!(a + b, pa + pb);
    assert_eq!(a - b, pa - pb);
    assert_eq!(a * b, pa * pb);
    assert_eq!(a / b, pa / pb);
    assert_eq!(a % b, pa % pb);
    assert_eq!(a << 3, pa << 3);
    assert_eq!(b >> 2_u8, pb >> 2_u8);
    assert_eq!(a & 0xff, pa & 0xff);
    assert_eq!(a | b, pa | pb);
    assert_eq!(a ^ b, pa ^ pb);
    assert_eq!(!a, !pa);
    assert_eq!(-b, -pb);
    assert_eq!(b.abs(), pb.abs());
    assert_eq!(b.unsigned_abs(), pb.unsigned_abs());
    assert_eq!(SafeInt::new(i32::MIN).unsigned_abs(), i32::MIN.unsigned_abs());
    assert_eq!(1 + a, 1 + pa);
    assert_eq!(1 - a, 1 - pa);
    assert_eq!(2 * a, 2 * pa);

    let (mut c, mut pc) = (a, pa);
    c += b;
    pc += pb;
    c -= 1;
    pc -= 1;
    c *= 2;
    pc *= 2;
    c <<= 1;
    pc <<= 1;
    c >>= 2_usize;
    pc >>= 2_usize;
    c &= 0xfff;
    pc &= 0xfff;
    c |= 1;
    pc |= 1;
    c ^= b;
    pc ^= pb;
    c /= 3;
    pc /= 3;
    c %= 100;
    pc %= 100;
    assert_eq!(c, pc);

    assert!(a > 0);
    assert!(b < 0);
    assert!(a == 1000);
    assert!(a > b);

    let x = SafeInt::new(60000_u16);
    assert_eq!(x + 5535, u16::MAX);
    assert_eq!(x - 60000, 0);

    let p: i32 = a.into();
    assert_eq!(p, pa);
    assert_eq!(SafeInt::from(pa), a);
    assert_eq!(a.cast::<u16>(), 1000_u16);
    assert_eq!(format!("{a} {b:?}"), "1000 -37");
  }

  #[test]
  fn explicit_wrapping_ops() {
    crate::init_test_logger();
    assert_eq!(SafeInt::new(i32::MAX).wrapping_add(1), i32::MIN);
    assert_eq!(SafeInt::new(0_u16).wrapping_sub(SafeInt::new(1)), u16::MAX);
    assert_eq!(SafeInt::new(0x10000_i32).wrapping_mul(0x10000), 0);
    assert_eq!(SafeInt::new(0x4000_0000_i32).wrapping_shl(2), 0);
    assert_eq!(SafeInt::new(-1_i32).wrapping_cast::<u16>(), 0xffff_u16);
    assert_eq!(SafeInt::new(0x1_2345_u32).wrapping_cast::<u16>(), 0x2345_u16);
  }

  #[test]
  fn range_checks_pass() {
    crate::init_test_logger();
    SafeInt::new(-65536_i32).assert_bits(17);
    SafeInt::new(65535_i32).assert_bits(17);
    SafeInt::new(131071_u32).assert_bits(17);
    SafeInt::new(i32::MIN).assert_bits(32);
    SafeInt::new(u8::MAX).assert_bits(100);
    SafeInt::new(0_i32).assert_range(0..=65535);
    SafeInt::new(65535_i32).assert_range(0..=65535);
    SafeInt::new(-5_i32).assert_range(..0);
  }

  #[cfg(any(feature = "safeint-checks", all(debug_assertions, not(fuzzing))))]
  mod checked {
    use super::*;

    #[test]
    #[should_panic(expected = "SafeInt overflow: 2147483647 + 1")]
    fn add_overflow_panics() {
      let _ = SafeInt::new(i32::MAX) + 1;
    }

    #[test]
    #[should_panic(expected = "SafeInt overflow: 0 - 1")]
    fn sub_underflow_panics() {
      let _ = SafeInt::new(0_u16) - 1;
    }

    #[test]
    #[should_panic(expected = "SafeInt overflow: 65536 * 65536")]
    fn mul_overflow_panics() {
      let _ = SafeInt::new(0x10000_i32) * 0x10000;
    }

    #[test]
    #[should_panic(expected = "SafeInt overflow: -(-2147483648)")]
    fn neg_overflow_panics() {
      let _ = -SafeInt::new(i32::MIN);
    }

    #[test]
    #[should_panic(expected = "SafeInt overflow: abs(-2147483648)")]
    fn abs_overflow_panics() {
      let _ = SafeInt::new(i32::MIN).abs();
    }

    #[test]
    #[should_panic(expected = "SafeInt overflow: 1073741824 << 2")]
    fn shl_lossy_panics() {
      let _ = SafeInt::new(0x4000_0000_i32) << 2;
    }

    #[test]
    #[should_panic(expected = "SafeInt overflow: 1 << 16")]
    fn shl_amount_panics() {
      let _ = SafeInt::new(1_u16) << 16;
    }

    #[test]
    #[should_panic(expected = "SafeInt overflow: 1 >> -1")]
    fn shr_amount_panics() {
      let _ = SafeInt::new(1_i32) >> -1;
    }

    #[test]
    #[should_panic(expected = "SafeInt cast overflow: -1 does not fit into u16")]
    fn cast_out_of_range_panics() {
      let _ = SafeInt::new(-1_i32).cast::<u16>();
    }

    #[test]
    #[should_panic(expected = "SafeInt range violation: 65536 does not fit into 17 bits")]
    fn assert_bits_panics() {
      SafeInt::new(65536_i32).assert_bits(17);
    }

    #[test]
    #[should_panic(expected = "SafeInt range violation: -65537 does not fit into 17 bits")]
    fn assert_bits_negative_panics() {
      SafeInt::new(-65537_i32).assert_bits(17);
    }

    #[test]
    #[should_panic(expected = "SafeInt assert_bits() needs at least 1 bit")]
    fn assert_bits_zero_panics() {
      SafeInt::new(0_u32).assert_bits(0);
    }

    #[test]
    #[should_panic(expected = "SafeInt range violation: 65536 is out of 0..=65535")]
    fn assert_range_panics() {
      SafeInt::new(65536_i32).assert_range(0..=65535);
    }
  }

  #[cfg(not(any(feature = "safeint-checks", all(debug_assertions, not(fuzzing)))))]
  mod unchecked {
    use super::*;

    #[test]
    fn ops_wrap_when_unchecked() {
      assert_eq!(SafeInt::new(i32::MAX) + 1, i32::MIN);
      assert_eq!(SafeInt::new(0_u16) - 1, u16::MAX);
      assert_eq!(SafeInt::new(0x10000_i32) * 0x10000, 0);
      assert_eq!(-SafeInt::new(i32::MIN), i32::MIN);
      assert_eq!(SafeInt::new(i32::MIN).abs(), i32::MIN);
      assert_eq!(SafeInt::new(0x4000_0000_i32) << 2, 0);
      assert_eq!(SafeInt::new(1_u16) << 17, 2);
      assert_eq!(SafeInt::new(-1_i32).cast::<u16>(), 0xffff_u16);
    }

    #[test]
    fn range_checks_are_noops_when_unchecked() {
      SafeInt::new(65536_i32).assert_bits(17);
      SafeInt::new(65536_i32).assert_range(0..=65535);
    }
  }
}
