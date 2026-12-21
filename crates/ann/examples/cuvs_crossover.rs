//! Where exact search on the GPU (cuVS) starts to pay against the CPU's int8 scan, per
//! query as the dense channel runs it: candidates for `4 × pool`, then the host f16
//! rescore. The GPU side includes building and sending the admitted-rows bitmap when
//! a filter is in force. Synthetic unit rows (the scan's cost does not depend on them).
//!
//! `cargo run --release -p vorpal-ann --example cuvs_crossover -- [rows,...] [threads,...]`
//! with `VORPAL_CUVS_LIB_DIR` set; prints one line per (rows, threads, filter, backend):
//! median and p90 of one query, and queries per second over all threads.

use std::sync::Arc;
use std::time::Instant;

use vorpal_ann::cuvs::DeviceMatrix;
use vorpal_ann::dense::{quantize_row, rescore_f16, row_to_f16, scan_i8};

const DIM: usize = 768;
const POOL: usize = 50;
const TAKE: usize = POOL * 4;

fn unit_rows(n: usize, seed: u64) -> Vec<f32> {
  let mut s = seed | 1;
  let mut out = Vec::with_capacity(n * DIM);
  for _ in 0..n {
    let row: Vec<f32> = (0..DIM)
      .map(|_| {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        ((s >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
      })
      .collect();
    let norm = row.iter().map(|v| v * v).sum::<f32>().sqrt();
    out.extend(row.iter().map(|v| v / norm));
  }
  out
}

struct Data {
  codes: Vec<i8>,
  scales: Vec<f32>,
  halves: Vec<u16>,
  n: usize,
}

fn prepare(n: usize) -> Data {
  let rows = unit_rows(n, 7);
  let (mut codes, mut scales, mut halves) = (vec![0i8; n * DIM], vec![0f32; n], vec![0u16; n * DIM]);
  for r in 0..n {
    scales[r] = quantize_row(&rows[r * DIM..(r + 1) * DIM], &mut codes[r * DIM..(r + 1) * DIM]);
    row_to_f16(&rows[r * DIM..(r + 1) * DIM], &mut halves[r * DIM..(r + 1) * DIM]);
  }
  Data { codes, scales, halves, n }
}

fn cpu(d: &Data, q: &[f32], filtered: bool) -> usize {
  let mut qc = vec![0i8; DIM];
  let qs = quantize_row(q, &mut qc);
  let cands = scan_i8(&d.codes, &d.scales, DIM, &qc, qs, TAKE, |row| !filtered || row % 5 != 0);
  rescore_f16(&d.halves, DIM, q, &cands).len()
}

fn gpu(d: &Data, m: &DeviceMatrix, q: &[f32], filtered: bool) -> usize {
  let bits = filtered.then(|| {
    let mut bits = vec![0u32; d.n.div_ceil(32)];
    for row in (0..d.n).filter(|r| r % 5 != 0) {
      bits[row / 32] |= 1 << (row % 32);
    }
    bits
  });
  let cands = m.search(q, TAKE, bits.as_deref()).expect("search");
  rescore_f16(&d.halves, DIM, q, &cands).len()
}

fn main() {
  let args: Vec<String> = std::env::args().collect();
  let sizes: Vec<usize> = args
    .get(1)
    .map_or("3000,10000,25000,100000,250000".into(), |s| s.clone())
    .split(',')
    .map(|v| v.parse().unwrap())
    .collect();
  let threads: Vec<usize> = args.get(2).map_or("1,16".into(), |s| s.clone()).split(',').map(|v| v.parse().unwrap()).collect();
  let queries = unit_rows(64, 99);
  println!("rows threads filter backend p50_ms p90_ms qps");
  for &n in &sizes {
    let d = Arc::new(prepare(n));
    let t = Instant::now();
    let m = Arc::new(DeviceMatrix::upload(&d.halves, DIM).expect("upload"));
    println!("# rows {n}: upload {:.1} ms, {} MB on the device", t.elapsed().as_secs_f64() * 1e3, m.bytes() >> 20);
    for &th in &threads {
      for filtered in [false, true] {
        for backend in ["cpu", "gpu"] {
          let per = 48usize;
          // warm-up
          for q in queries.chunks(DIM).take(4) {
            if backend == "cpu" { cpu(&d, q, filtered); } else { gpu(&d, &m, q, filtered); }
          }
          let wall = Instant::now();
          let mut lat: Vec<f64> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..th)
              .map(|i| {
                let (d, m, queries) = (&d, &m, &queries);
                s.spawn(move || {
                  (0..per)
                    .map(|j| {
                      let q = &queries[((i + j) % 64) * DIM..((i + j) % 64 + 1) * DIM];
                      let t = Instant::now();
                      if backend == "cpu" { cpu(d, q, filtered); } else { gpu(d, m, q, filtered); }
                      t.elapsed().as_secs_f64() * 1e3
                    })
                    .collect::<Vec<f64>>()
                })
              })
              .collect();
            hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
          });
          let secs = wall.elapsed().as_secs_f64();
          lat.sort_by(|a, b| a.total_cmp(b));
          let p = |f: f64| lat[((lat.len() as f64 * f) as usize).min(lat.len() - 1)];
          println!("{n} {th} {} {backend} {:.2} {:.2} {:.0}", if filtered { "80%" } else { "all" }, p(0.5), p(0.9), lat.len() as f64 / secs);
        }
      }
    }
  }
}
