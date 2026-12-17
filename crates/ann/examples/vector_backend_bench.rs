//! CPU side of the vector-backend comparison (docs/wip/SEMANTIC_ENGINE.md milestone 5): the
//! production dense path (`scan_i8` + `rescore_f16`) over raw little-endian f32 matrices.
//!   vector_backend_bench BASE.f32 QUERIES.f32 DIM ROWS[,ROWS..] TAKE TRUTH_OUT
//! Prints, per row count: one query alone (the scan is parallel inside), and 64 and 256
//! queries in flight at once. Writes the top-10 ids of every query (u32) per row count.
//! The cuVS side is evals/cuvs_bench.py.
use std::time::Instant;

use rayon::prelude::*;
use vorpal_ann::dense::{quantize_row, rescore_f16, row_to_f16, scan_i8};

fn floats(path: &str, limit: usize) -> Vec<f32> {
  use std::io::Read;
  let mut bytes = Vec::new();
  std::fs::File::open(path).unwrap().take(limit as u64 * 4).read_to_end(&mut bytes).unwrap();
  bytes.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
}

fn main() {
  let a: Vec<String> = std::env::args().collect();
  let (dim, take): (usize, usize) = (a[3].parse().unwrap(), a[5].parse().unwrap());
  let queries = floats(&a[2], usize::MAX / 8);
  let queries: Vec<&[f32]> = queries.chunks_exact(dim).collect();
  for rows in a[4].split(',').map(|r| r.parse::<usize>().unwrap()) {
    let base = floats(&a[1], rows * dim);
    let (mut codes, mut halves, mut scales) = (vec![0i8; rows * dim], vec![0u16; rows * dim], vec![0f32; rows]);
    codes
      .par_chunks_exact_mut(dim)
      .zip(halves.par_chunks_exact_mut(dim))
      .zip(scales.par_iter_mut())
      .zip(base.par_chunks_exact(dim))
      .for_each(|(((c, h), s), row)| {
        *s = quantize_row(row, c);
        row_to_f16(row, h);
      });
    drop(base);
    let one = |q: &[f32]| {
      let mut code = vec![0i8; dim];
      let scale = quantize_row(q, &mut code);
      let pool = scan_i8(&codes, &scales, dim, &code, scale, take * 4, |_| true);
      rescore_f16(&halves, dim, q, &pool)
    };
    for q in queries.iter().take(20) {
      one(q);
    }
    let mut alone: Vec<f64> = queries
      .iter()
      .take(200)
      .map(|q| {
        let t = Instant::now();
        std::hint::black_box(one(q));
        t.elapsed().as_secs_f64() * 1e3
      })
      .collect();
    alone.sort_by(f64::total_cmp);
    print!("cpu rows {rows}: alone p50 {:.2} ms p99 {:.2} ms", alone[100], alone[198]);
    for flight in [64usize, 256] {
      let t = Instant::now();
      let mut n = 0;
      for batch in queries.chunks(flight).take(4) {
        n += batch.par_iter().map(|q| one(q).len().min(1)).sum::<usize>();
      }
      let s = t.elapsed().as_secs_f64();
      print!("; {flight} in flight {:.0} q/s ({:.1} ms/wave)", n as f64 / s, s * 1e3 * flight as f64 / n as f64);
    }
    println!();
    let top: Vec<u8> = queries
      .iter()
      .flat_map(|q| one(q).into_iter().take(10).flat_map(|(id, _)| (id as u32).to_le_bytes()).collect::<Vec<u8>>())
      .collect();
    std::fs::write(format!("{}.{rows}", a[6]), top).unwrap();
  }
}
