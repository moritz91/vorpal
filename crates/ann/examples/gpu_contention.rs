//! Does exact search on the GPU (cuVS) slow the CUDA query encoder when both run at once?
//! `gpu_contention MODEL_DIR ROWS` with `VORPAL_QUERY_ENCODER=device`, `VORPAL_CUDA_LIB_DIR`
//! and `VORPAL_CUVS_LIB_DIR`: query embeddings alone, then with threads searching a
//! `ROWS × 768` device matrix in a loop (`PAUSE_US` microseconds between searches).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use vorpal_ann::cuvs::DeviceMatrix;
use vorpal_ann::encoder::{CodeEncoder, f32_to_f16_bits};

fn main() {
  let args: Vec<String> = std::env::args().collect();
  let encoder = CodeEncoder::open(std::path::Path::new(&args[1])).unwrap();
  let rows: usize = args[2].parse().unwrap();
  let searchers: Vec<usize> = args.get(3).map_or("0,1,4".into(), |s| s.clone()).split(',').map(|v| v.parse().unwrap()).collect();
  let halves: Vec<u16> = (0..rows * 768).map(|i| f32_to_f16_bits(((i * 2654435761) % 1000) as f32 / 1000.0 - 0.5)).collect();
  let matrix = DeviceMatrix::upload(&halves, 768).unwrap();
  let query: Vec<f32> = (0..768).map(|i| (i as f32).sin()).collect();
  encoder.embed_query_serving("warm up the device").unwrap();
  for &n in &searchers {
    let stop = AtomicBool::new(false);
    let (lat, searches) = std::thread::scope(|s| {
      let hs: Vec<_> = (0..n)
        .map(|_| {
          let (matrix, query, stop) = (&matrix, &query, &stop);
          s.spawn(move || {
            let mut count = 0usize;
            while !stop.load(Ordering::Relaxed) {
              matrix.search(query, 200, None).unwrap();
              count += 1;
              if let Some(us) = std::env::var("PAUSE_US").ok().and_then(|v| v.parse::<u64>().ok()) {
                std::thread::sleep(std::time::Duration::from_micros(us));
              }
            }
            count
          })
        })
        .collect();
      let mut lat: Vec<f64> = (0..200)
        .map(|i| {
          let t = Instant::now();
          encoder.embed_query_serving(&format!("find the code that parses query number {i}")).unwrap();
          t.elapsed().as_secs_f64() * 1e3
        })
        .collect();
      stop.store(true, Ordering::Relaxed);
      let searches: usize = hs.into_iter().map(|h| h.join().unwrap()).sum();
      lat.sort_by(|a, b| a.total_cmp(b));
      (lat, searches)
    });
    println!("searching threads {n}: query embedding p50 {:.2} ms p90 {:.2} ms ({searches} searches meanwhile)", lat[100], lat[180]);
  }
}
