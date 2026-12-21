//! One client process's query latency: `query_client MODEL_DIR QUERIES` embeds `QUERIES`
//! distinct queries through `embed_query_serving` (so `VORPAL_QUERY_ENCODER` picks the
//! path) and prints p50 / p90 in ms. Run several at once to see processes share, or not,
//! the device (`vorpal serve-encoder` for `shared`).

fn main() {
  let args: Vec<String> = std::env::args().collect();
  let encoder = vorpal_ann::encoder::CodeEncoder::open(std::path::Path::new(&args[1])).unwrap();
  let n: usize = args[2].parse().unwrap();
  let pid = std::process::id();
  encoder.embed_query_serving("warm up").unwrap();
  let mut ms: Vec<f64> = (0..n)
    .map(|i| {
      let started = std::time::Instant::now();
      encoder.embed_query_serving(&format!("find the handler {pid} number {i} that parses requests")).unwrap();
      started.elapsed().as_secs_f64() * 1e3
    })
    .collect();
  ms.sort_by(f64::total_cmp);
  println!("p50 {:.1} ms p90 {:.1} ms", ms[n / 2], ms[n * 9 / 10]);
}
