#![allow(clippy::unwrap_used)]

use criterion::{Criterion, criterion_group, criterion_main};
use rawler::ljpeg92::LjpegCompressor;
use rawler::safeint::SafeInt;
use std::hint::black_box;

fn generate_data(w: usize, h: usize, ncomp: usize) -> Vec<u16> {
  let mut img = vec![0; w * h * ncomp];

  for (i, pix) in img.iter_mut().enumerate() {
    *pix = i as u16 % 4u16;
  }
  img
}

fn encode_ljpeg(img: &[u16], w: usize, h: usize, ncomp: usize) {
  let pred = 1;
  let bps = 16;

  let state = LjpegCompressor::new(img, w, h, ncomp, bps, pred, 0, 0).unwrap();
  let _result = state.encode().unwrap();
}

fn copy_data(img: &[u16], w: usize, h: usize) {
  let mut result = vec![0; w * h];
  for (dst, src) in result.chunks_exact_mut(w).zip(img.chunks_exact(w)) {
    dst.copy_from_slice(src);
  }
}

fn add_wrapping(a: &[i32], b: &[i32], out: &mut [u16]) {
  for ((o, a), b) in out.iter_mut().zip(a).zip(b) {
    *o = a.wrapping_add(*b) as u16;
  }
}

fn add_safeint(a: &[i32], b: &[i32], out: &mut [u16]) {
  for ((o, a), b) in out.iter_mut().zip(a).zip(b) {
    *o = (SafeInt::new(*a) + *b).wrapping_cast::<u16>().get();
  }
}

fn add_checked(a: &[i32], b: &[i32], out: &mut [u16]) {
  for ((o, a), b) in out.iter_mut().zip(a).zip(b) {
    *o = a.checked_add(*b).expect("overflow") as u16;
  }
}

fn safeint_benchmark(c: &mut Criterion) {
  let mut group = c.benchmark_group("safeint");
  group.significance_level(0.1).sample_size(20);

  let a: Vec<i32> = (0..256 * 256).map(|i| i % 4096).collect();
  let b: Vec<i32> = (0..256 * 256).map(|i| (i % 77) - 38).collect();
  let mut out = vec![0_u16; a.len()];

  group.bench_function("add_wrapping_256x256", |bench| {
    bench.iter(|| add_wrapping(black_box(&a), black_box(&b), black_box(&mut out)))
  });
  group.bench_function("add_safeint_256x256", |bench| {
    bench.iter(|| add_safeint(black_box(&a), black_box(&b), black_box(&mut out)))
  });
  group.bench_function("add_checked_256x256", |bench| {
    bench.iter(|| add_checked(black_box(&a), black_box(&b), black_box(&mut out)))
  });

  group.finish();
}

fn criterion_benchmark(c: &mut Criterion) {
  let mut group = c.benchmark_group("ljpeg-encoder");
  // Configure Criterion.rs to detect smaller differences and increase sample size to improve
  // precision and counteract the resulting noise.
  group.significance_level(0.1).sample_size(20); //.measurement_time(Duration::from_secs(10));

  let x = generate_data(3000, 2000, 1);

  group.bench_with_input("encode_3000x2000", &x, |b, data| {
    b.iter(|| encode_ljpeg(black_box(data), black_box(3000), black_box(2000), black_box(1)))
  });

  group.bench_with_input("copy_3000x2000", &x, |b, data| {
    b.iter(|| copy_data(black_box(data), black_box(3000), black_box(2000)))
  });

  group.finish();
}

criterion_group!(benches, criterion_benchmark, safeint_benchmark);
criterion_main!(benches);
