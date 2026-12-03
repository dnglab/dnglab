// SPDX-License-Identifier: LGPL-2.1
// Copyright 2021 Daniel Vogelbacher <daniel@chaospixel.com>

pub mod balance;
pub mod blacklevel;
pub mod calibration;
pub mod chromatic_adaption;
pub mod cielab;
pub mod color;
pub mod darkframe;
pub mod denoise;
pub mod develop;
pub mod exposure;
pub mod gamma;
pub mod highlights;
pub mod hsv;
pub mod icc;
pub mod luma;
pub mod math;
pub mod matrix;
pub mod raw;
pub mod render;
pub mod scale;
pub mod sensor;
pub mod sharpen;
pub mod spline;
pub mod srgb;
pub mod stagger;
pub mod xyz;
pub mod yuv;

use multiversion::multiversion;
use serde::{Deserialize, Serialize};

use crate::{formats::tiff::IFD, tags::DngTag};

pub type Result<T> = std::result::Result<T, String>;

/*
macro_rules! max {
  ($x: expr) => ($x);
  ($x: expr, $($z: expr),+) => {{
      let y = max!($($z),*);
      if $x > y {
          $x
      } else {
          y
      }
  }}
}

macro_rules! min {
  ($x: expr) => ($x);
  ($x: expr, $($z: expr),+) => {{
      let y = min!($($z),*);
      if $x < y {
          $x
      } else {
          y
      }
  }}
}
 */

/// Descriptor of a two-dimensional area
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Dim2 {
  pub w: usize,
  pub h: usize,
}

impl Dim2 {
  pub fn new(w: usize, h: usize) -> Self {
    Self { w, h }
  }

  /// The area has no pixels: its width or height is zero
  pub fn is_empty(&self) -> bool {
    self.w == 0 || self.h == 0
  }

  /// Areas of the tiles of size `tile` that cover this dimension, row by row
  /// from the top-left. Tiles at the right and bottom edge are clipped to it.
  ///
  /// # Panics
  /// Panics if the width or height of `tile` is zero.
  pub fn tile_areas(&self, tile: Dim2) -> Vec<Rect> {
    assert!(!tile.is_empty(), "Tile size {:?} has no pixels", tile);
    (0..self.h)
      .step_by(tile.h)
      .flat_map(|y| {
        (0..self.w)
          .step_by(tile.w)
          .map(move |x| Rect::new(Point::new(x, y), Dim2::new(tile.w.min(self.w - x), tile.h.min(self.h - y))))
      })
      .collect()
  }

  /// Areas of the tiles of size `tile` that cover this dimension, see
  /// [`Self::tile_areas`], all of exactly the size `tile`
  ///
  /// `None` if the dimension is not a multiple of `tile`, so that tiles at the
  /// edges would be clipped, or if the width or height of `tile` is zero.
  pub fn tile_areas_exact(&self, tile: Dim2) -> Option<Vec<Rect>> {
    (!tile.is_empty() && self.w.is_multiple_of(tile.w) && self.h.is_multiple_of(tile.h)).then(|| self.tile_areas(tile))
  }
}

/// Clip a value with min/max value
#[allow(clippy::if_same_then_else)]
pub fn clip(p: f32, min: f32, max: f32) -> f32 {
  if p > max {
    max
  } else if p < min {
    min
  } else if p.is_nan() {
    min
  } else {
    p
  }
}

/// A simple x/y point
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Point {
  pub x: usize,
  pub y: usize,
}

impl Point {
  pub fn new(x: usize, y: usize) -> Self {
    Self { x, y }
  }

  pub fn zero() -> Self {
    Self { x: 0, y: 0 }
  }
}

/// Rectangle by a point and dimension
#[derive(Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Rect {
  pub p: Point,
  pub d: Dim2,
}

impl std::fmt::Debug for Rect {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    //f.debug_struct("Rect").field("p", &self.p).field("d", &self.d).finish()?;
    f.write_fmt(format_args!(
      "Rect{{{}:{}, {}x{}, LTRB=[{}, {}, {}, {}]}}",
      self.p.x,
      self.p.y,
      self.d.w,
      self.d.h,
      self.p.x,
      self.p.y,
      self.p.x + self.d.w,
      self.p.y + self.d.h
    ))
  }
}

impl Rect {
  pub fn new(p: Point, d: Dim2) -> Self {
    Self { p, d }
  }

  /// Position of the center of pixel (`x`, `y`) relative to the rectangle,
  /// in fractions of its width and height: 0.0 is the left or top edge, 1.0
  /// the right or bottom edge, positions outside of the rectangle are below
  /// 0.0 or above 1.0
  #[inline]
  pub fn relative_position(&self, x: usize, y: usize) -> (f32, f32) {
    (
      (x as f32 + 0.5 - self.p.x as f32) / self.d.w.max(1) as f32,
      (y as f32 + 0.5 - self.p.y as f32) / self.d.h.max(1) as f32,
    )
  }

  // left, top, right, bottom
  pub fn new_with_points(p1: Point, p2: Point) -> Self {
    assert!(p1.x <= p2.x);
    assert!(p1.y <= p2.y);
    Self {
      p: p1,
      d: Dim2 {
        w: p2.x - p1.x,
        h: p2.y - p1.y,
      },
    }
  }

  /// Area of `dim` inside of `borders` (left, top, right, bottom), `None` if
  /// the borders don't fit into `dim`
  pub fn new_with_borders(dim: Dim2, borders: &[usize; 4]) -> Option<Self> {
    let right = dim.w.checked_sub(borders[2])?;
    let bottom = dim.h.checked_sub(borders[3])?;
    (borders[0] <= right && borders[1] <= bottom).then(|| Self::new_with_points(Point::new(borders[0], borders[1]), Point::new(right, bottom)))
  }

  /// DNG used top-left-bottom-right for all rectangles, `None` if the bottom
  /// is above the top or the right is left of the left
  pub fn new_with_dng(rect: &[usize; 4]) -> Option<Rect> {
    let [top, left, bottom, right] = *rect;
    (top <= bottom && left <= right).then(|| Self::new_with_points(Point::new(left, top), Point::new(right, bottom)))
  }

  /// The rectangle has no pixels: its width or height is zero
  pub fn is_empty(&self) -> bool {
    self.d.is_empty()
  }

  /// Return in LTRB coordinates
  pub fn as_ltrb(&self) -> [usize; 4] {
    [self.p.x, self.p.y, self.p.x + self.d.w, self.p.y + self.d.h]
  }

  /// Return in TLBR
  pub fn as_tlbr(&self) -> [usize; 4] {
    [self.p.y, self.p.x, self.p.y + self.d.h, self.p.x + self.d.w]
  }

  /// Return as offsets from each side (LTRB) of an area of `width` x
  /// `height`, `None` if the rectangle exceeds it
  pub fn as_ltrb_offsets(&self, width: usize, height: usize) -> Option<[usize; 4]> {
    let right = width.checked_sub(self.p.x.checked_add(self.d.w)?)?;
    let bottom = height.checked_sub(self.p.y.checked_add(self.d.h)?)?;
    Some([self.p.x, self.p.y, right, bottom])
  }

  /// Return as offsets from each side (TLBR) of an area of `width` x
  /// `height`, `None` if the rectangle exceeds it
  pub fn as_tlbr_offsets(&self, width: usize, height: usize) -> Option<[usize; 4]> {
    let [left, top, right, bottom] = self.as_ltrb_offsets(width, height)?;
    Some([top, left, bottom, right])
  }

  // Read Crop params from IFD
  pub fn from_tiff(ifd: &IFD) -> Option<Self> {
    if let Some(crop) = ifd.get_entry(DngTag::DefaultCropOrigin) {
      if let Some(dim) = ifd.get_entry(DngTag::DefaultCropSize) {
        let p = Point::new(crop.force_usize(0), crop.force_usize(1));
        let d = Dim2::new(dim.force_usize(0), dim.force_usize(1));
        return Some(Self::new(p, d));
      }
    }
    None
  }

  pub fn width(&self) -> usize {
    self.d.w
  }

  pub fn height(&self) -> usize {
    self.d.h
  }

  pub fn x(&self) -> usize {
    self.p.x
  }

  pub fn y(&self) -> usize {
    self.p.y
  }

  /// Intersection of two rectangles, `None` if they don't overlap
  pub fn intersect(&self, other: &Self) -> Option<Self> {
    let left = self.x().max(other.x());
    let top = self.y().max(other.y());
    let right = (self.x() + self.width()).min(other.x() + other.width());
    let bottom = (self.y() + self.height()).min(other.y() + other.height());
    (left < right && top < bottom).then(|| Self::new_with_points(Point::new(left, top), Point::new(right, bottom)))
  }

  /// Rectangle relative to the origin of `area`, clipped to it.
  /// `None` if they don't overlap.
  pub fn rebase(&self, area: &Self) -> Option<Self> {
    self
      .intersect(area)
      .map(|rect| Self::new(Point::new(rect.p.x - area.p.x, rect.p.y - area.p.y), rect.d))
  }

  /// Rectangle moved by `offset`. For a rectangle relative to the origin of
  /// an area, `offset` is the position of the area: the inverse of
  /// [`Self::rebase`], without clipping.
  pub fn translate(&self, offset: Point) -> Self {
    Self::new(Point::new(self.p.x + offset.x, self.p.y + offset.y), self.d)
  }

  pub fn adapt(&self, master: &Self) -> Self {
    assert!(self.p.x >= master.p.x);
    assert!(self.p.y >= master.p.y);
    assert!(self.d.w <= master.d.w);
    assert!(self.d.h <= master.d.h);
    Self {
      p: Point::new(self.p.x - master.p.x, self.p.y - master.p.y),
      d: self.d,
    }
  }

  pub fn scale(&mut self, scale: f32) {
    self.d.w = ((self.d.w as f32) * scale) as usize;
    self.d.h = ((self.d.h as f32) * scale) as usize;
    self.p.x = ((self.p.x as f32) * scale) as usize;
    self.p.y = ((self.p.y as f32) * scale) as usize;
  }
}

pub fn scale_u16_to_double(x: u16) -> f32 {
  x as f32 / u16::MAX as f32
}

pub fn scale_double_to_u16(x: f32) -> u16 {
  (x.abs() * u16::MAX as f32) as u16
}

pub fn scale_u8_to_double(x: u8) -> f32 {
  x as f32 / u8::MAX as f32
}

pub fn scale_double_to_u8(x: f32) -> u8 {
  (x.abs() * u8::MAX as f32) as u8
}

/*
/// Rescale to u16 value
#[multiversion]
#[clone(target = "[x86|x86_64]+avx+avx2")]
#[clone(target = "x86+sse")]
pub fn rescale_f32_to_u16(input: &[f32], black: u16, white: u16) -> Vec<u16> {
  if black == 0 {
    input.par_iter().map(|p| (p * white as f32) as u16).collect()
  } else {
    input.par_iter().map(|p| (p * (white - black) as f32) as u16 + black).collect()
  }
}

/// Rescale to u8 value
#[multiversion]
#[clone(target = "[x86|x86_64]+avx+avx2")]
#[clone(target = "x86+sse")]
pub fn rescale_f32_to_u8(input: &[f32], black: u8, white: u8) -> Vec<u8> {
  if black == 0 {
    input.par_iter().map(|p| (p * white as f32) as u8).collect()
  } else {
    input.par_iter().map(|p| (p * (white - black) as f32) as u8 + black).collect()
  }
}
 */

#[multiversion(targets("x86_64+avx+avx2", "x86+sse", "aarch64+neon"))]
pub fn convert_to_f32_unscaled<T>(pix: &[T]) -> Vec<f32>
where
  T: Copy,
  f32: From<T>,
{
  pix.iter().copied().map(f32::from).collect()
}

#[multiversion(targets("x86_64+avx+avx2", "x86+sse", "aarch64+neon"))]
pub fn convert_to_f32_scaled<T>(pix: &[T], black: T, white: T) -> Vec<f32>
where
  T: Copy + Eq + PartialEq + Default + std::ops::Sub<T, Output = T>,
  f32: From<T>,
{
  if black == T::default() {
    pix.iter().copied().map(f32::from).map(|x| x / f32::from(white)).collect()
  } else {
    pix
      .iter()
      .copied()
      .map(|x| x - black)
      .map(f32::from)
      .map(|x| x / f32::from(white - black))
      .collect()
  }
}

#[multiversion(targets("x86_64+avx+avx2", "x86+sse", "aarch64+neon"))]
pub fn convert_from_f32_unscaled_u16(pix: &[f32]) -> Vec<u16> {
  pix.iter().copied().map(|x| x as u16).collect()
}

/// Rescale to u16 value
#[multiversion(targets("x86_64+avx+avx2", "x86+sse", "aarch64+neon"))]
pub fn convert_from_f32_scaled_u16(input: &[f32], black: u16, white: u16) -> Vec<u16> {
  if black == u16::default() {
    input.iter().map(|p| (p * f32::from(white)) as u16).collect()
  } else {
    input.iter().map(|p| ((p * f32::from(white - black)) as u16) + black).collect()
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn tile_areas_are_clipped_at_the_edges() {
    let area = |x, y, w, h| Rect::new(Point::new(x, y), Dim2::new(w, h));
    let tile = Dim2::new(2, 2);
    #[rustfmt::skip]
    assert_eq!(Dim2::new(5, 3).tile_areas(tile), [
      area(0, 0, 2, 2), area(2, 0, 2, 2), area(4, 0, 1, 2),
      area(0, 2, 2, 1), area(2, 2, 2, 1), area(4, 2, 1, 1),
    ]);
    // An exact multiple needs no clipping
    assert_eq!(Dim2::new(4, 2).tile_areas(tile), [area(0, 0, 2, 2), area(2, 0, 2, 2)]);
    // A tile larger than the dimension
    assert_eq!(Dim2::new(3, 1).tile_areas(Dim2::new(8, 8)), [area(0, 0, 3, 1)]);
    // No pixels, no tiles
    assert!(Dim2::new(0, 3).tile_areas(tile).is_empty());
    assert!(Dim2::new(3, 0).tile_areas(tile).is_empty());
  }

  #[test]
  #[should_panic(expected = "has no pixels")]
  fn tile_areas_require_a_tile_with_pixels() {
    let _ = Dim2::new(4, 4).tile_areas(Dim2::new(0, 2));
  }

  #[test]
  fn tile_areas_exact_have_the_tile_size() {
    let (dim, tile) = (Dim2::new(6, 4), Dim2::new(2, 2));
    let areas = dim.tile_areas_exact(tile).expect("exact multiple");
    assert_eq!(areas, dim.tile_areas(tile));
    assert_eq!(areas.len(), 6);
    assert!(areas.iter().all(|area| area.d == tile));
    // A remainder in the width or height, a tile without pixels
    assert_eq!(Dim2::new(5, 4).tile_areas_exact(tile), None);
    assert_eq!(Dim2::new(6, 3).tile_areas_exact(tile), None);
    assert_eq!(dim.tile_areas_exact(Dim2::new(0, 2)), None);
    assert_eq!(dim.tile_areas_exact(Dim2::new(2, 0)), None);
    // No pixels, no tiles
    assert_eq!(Dim2::new(0, 4).tile_areas_exact(tile), Some(Vec::new()));
  }

  #[test]
  fn relative_position_in_rect() {
    let rect = Rect::new(Point::new(2, 1), Dim2::new(4, 2));
    assert_eq!(rect.relative_position(2, 1), (0.125, 0.25));
    assert_eq!(rect.relative_position(5, 2), (0.875, 0.75));
    // Pixels outside of the rectangle
    assert_eq!(rect.relative_position(0, 3), (-0.375, 1.25));
  }

  #[test]
  fn empty_rect() {
    assert!(Rect::new(Point::new(2, 1), Dim2::new(0, 0)).is_empty());
    assert!(Rect::new(Point::new(2, 1), Dim2::new(0, 3)).is_empty());
    assert!(Rect::new(Point::new(2, 1), Dim2::new(4, 0)).is_empty());
    assert!(!Rect::new(Point::new(2, 1), Dim2::new(1, 1)).is_empty());
  }

  #[test]
  fn rect_with_borders() {
    let dim = Dim2::new(10, 8);
    assert_eq!(Rect::new_with_borders(dim, &[1, 2, 3, 4]), Some(Rect::new(Point::new(1, 2), Dim2::new(6, 2))));
    // Borders that leave no pixels
    assert_eq!(Rect::new_with_borders(dim, &[4, 4, 6, 4]), Some(Rect::new(Point::new(4, 4), Dim2::new(0, 0))));
    // Borders that exceed the dimension
    assert_eq!(Rect::new_with_borders(dim, &[0, 0, 11, 0]), None);
    assert_eq!(Rect::new_with_borders(dim, &[0, 0, 0, 9]), None);
    assert_eq!(Rect::new_with_borders(dim, &[6, 0, 5, 0]), None);
    assert_eq!(Rect::new_with_borders(dim, &[0, 5, 0, 4]), None);
  }

  #[test]
  fn rect_offsets_inside_of_an_area() {
    let rect = Rect::new(Point::new(2, 1), Dim2::new(6, 4));
    assert_eq!(rect.as_ltrb_offsets(10, 8), Some([2, 1, 2, 3]));
    assert_eq!(rect.as_tlbr_offsets(10, 8), Some([1, 2, 3, 2]));
    assert_eq!(rect.as_ltrb_offsets(7, 8), None);
    assert_eq!(rect.as_ltrb_offsets(10, 4), None);
    assert_eq!(Rect::new(Point::new(usize::MAX, 0), Dim2::new(1, 1)).as_ltrb_offsets(10, 8), None);
    // DNG rectangles are top, left, bottom, right
    assert_eq!(Rect::new_with_dng(&[1, 2, 5, 8]), Some(rect));
    assert_eq!(Rect::new_with_dng(&[5, 2, 1, 8]), None);
    assert_eq!(Rect::new_with_dng(&[1, 8, 5, 2]), None);
  }

  #[test]
  fn rect_from_points() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let rect1 = Rect::new(Point::new(0, 0), Dim2::new(1, 1));
    let rect2 = Rect::new_with_points(Point::new(0, 0), Point::new(1, 1));
    assert_eq!(rect1, rect2);
    Ok(())
  }

  #[test]
  fn translate_is_inverse_of_rebase() {
    let area = Rect::new(Point::new(2, 1), Dim2::new(6, 4));
    let rect = Rect::new(Point::new(1, 3), Dim2::new(2, 1));
    assert_eq!(rect.translate(area.p), Rect::new(Point::new(3, 4), Dim2::new(2, 1)));
    assert_eq!(rect.translate(area.p).rebase(&area), Some(rect));
  }
}
