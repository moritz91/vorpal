//! cuVS exact search against the host's exact answer. Runs only where cuVS loads
//! (`VORPAL_CUVS_LIB_DIR`, an NVIDIA GPU); elsewhere each test reports the skip and passes.

use vorpal_ann::cuvs::{DeviceMatrix, available};
use vorpal_ann::encoder::{f16_bits_to_f32, f32_to_f16_bits};

fn skip() -> bool {
  match available() {
    Ok(()) => false,
    Err(e) => {
      eprintln!("cuVS not available, skipped: {e}");
      true
    }
  }
}

/// Deterministic unit rows (xorshift), stored as f16 bits.
fn rows(n: usize, dim: usize, seed: u64) -> Vec<u16> {
  let mut s = seed;
  let mut next = || {
    s ^= s << 13;
    s ^= s >> 7;
    s ^= s << 17;
    (s >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
  };
  let mut out = Vec::with_capacity(n * dim);
  for _ in 0..n {
    let row: Vec<f64> = (0..dim).map(|_| next()).collect();
    let norm = row.iter().map(|v| v * v).sum::<f64>().sqrt();
    out.extend(row.iter().map(|v| f32_to_f16_bits((v / norm) as f32)));
  }
  out
}

/// The host's exact top `take`: f64 dot of each admitted f16 row with the f16 query.
fn host_top(halves: &[u16], dim: usize, query: &[f32], take: usize, admit: impl Fn(usize) -> bool) -> Vec<(usize, f64)> {
  let q: Vec<f64> = query.iter().map(|&v| f16_bits_to_f32(f32_to_f16_bits(v)) as f64).collect();
  let mut all: Vec<(usize, f64)> = (0..halves.len() / dim)
    .filter(|&r| admit(r))
    .map(|r| {
      let dot = halves[r * dim..(r + 1) * dim].iter().zip(&q).map(|(&h, &v)| f16_bits_to_f32(h) as f64 * v).sum();
      (r, dot)
    })
    .collect();
  all.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
  all.truncate(take);
  all
}

/// Every device answer is a host answer, except rows tied with the host's last kept
/// score within f16 rounding of the device's arithmetic.
fn assert_same(device: &[(usize, f32)], host: &[(usize, f64)]) {
  assert_eq!(device.len(), host.len(), "answer length");
  let cut = host.last().map_or(0.0, |h| h.1);
  let want: std::collections::HashSet<usize> = host.iter().map(|h| h.0).collect();
  for &(row, d) in device {
    assert!(want.contains(&row) || (d as f64 - cut).abs() < 2e-3, "row {row} ({d}) is not in the exact top (cut {cut})");
  }
  for (&(_, d), &(_, h)) in device.iter().zip(host) {
    assert!((d as f64 - h).abs() < 2e-3, "score {d} vs exact {h}");
  }
}

#[test]
fn the_device_finds_the_exact_top_rows() {
  if skip() {
    return;
  }
  let (n, dim) = (20_000, 768);
  let halves = rows(n, dim, 7);
  let matrix = DeviceMatrix::upload(&halves, dim).expect("upload");
  assert_eq!(matrix.len(), n);
  for seed in [1u64, 2, 3] {
    let query: Vec<f32> = rows(1, dim, seed).iter().map(|&h| f16_bits_to_f32(h)).collect();
    let device = matrix.search(&query, 200, None).expect("search");
    assert_same(&device, &host_top(&halves, dim, &query, 200, |_| true));
  }
}

#[test]
fn a_bitmap_admits_only_its_rows() {
  if skip() {
    return;
  }
  let (n, dim) = (5_003, 768);
  let halves = rows(n, dim, 11);
  let matrix = DeviceMatrix::upload(&halves, dim).expect("upload");
  let admit = |r: usize| r % 3 == 1;
  let mut bits = vec![0u32; n.div_ceil(32)];
  for r in (0..n).filter(|&r| admit(r)) {
    bits[r / 32] |= 1 << (r % 32);
  }
  let query: Vec<f32> = rows(1, dim, 5).iter().map(|&h| f16_bits_to_f32(h)).collect();
  let device = matrix.search(&query, 100, Some(&bits)).expect("search");
  assert!(device.iter().all(|&(r, _)| admit(r)), "a row outside the bitmap came back");
  assert_same(&device, &host_top(&halves, dim, &query, 100, admit));
}

#[test]
fn fewer_admitted_rows_than_asked_returns_them_all() {
  if skip() {
    return;
  }
  let (n, dim) = (1_000, 64);
  let halves = rows(n, dim, 13);
  let matrix = DeviceMatrix::upload(&halves, dim).expect("upload");
  let mut bits = vec![0u32; n.div_ceil(32)];
  for r in [3usize, 500, 999] {
    bits[r / 32] |= 1 << (r % 32);
  }
  let query: Vec<f32> = rows(1, dim, 2).iter().map(|&h| f16_bits_to_f32(h)).collect();
  let mut got: Vec<usize> = matrix.search(&query, 50, Some(&bits)).expect("search").into_iter().map(|r| r.0).collect();
  got.sort();
  assert_eq!(got, vec![3, 500, 999]);
}

#[test]
fn concurrent_queries_each_get_their_own_answer() {
  if skip() {
    return;
  }
  // Rows not a multiple of 32, so a batch's bitmap rows start mid-word.
  let (n, dim) = (3_001, 128);
  let halves = rows(n, dim, 17);
  let matrix = DeviceMatrix::upload(&halves, dim).expect("upload");
  std::thread::scope(|s| {
    for t in 0..24u64 {
      let (matrix, halves) = (&matrix, &halves);
      s.spawn(move || {
        let modulus = 2 + (t as usize % 5);
        let admit = |r: usize| t % 3 == 0 || r % modulus != 0;
        let mut bits = vec![0u32; n.div_ceil(32)];
        for r in (0..n).filter(|&r| admit(r)) {
          bits[r / 32] |= 1 << (r % 32);
        }
        for j in 0..8u64 {
          let query: Vec<f32> = rows(1, dim, 100 + t * 10 + j).iter().map(|&h| f16_bits_to_f32(h)).collect();
          let take = 10 + (t as usize % 4) * 20;
          let filter = (t % 3 != 0).then_some(&bits[..]);
          let device = matrix.search(&query, take, filter).expect("search");
          assert!(device.iter().all(|&(r, _)| admit(r)), "thread {t}: a row outside its bitmap");
          assert_same(&device, &host_top(halves, dim, &query, take, admit));
        }
      });
    }
  });
}
