//! Queries embedded on the device in combined batches (`vorpal_ann::gpu`) answer as lone
//! queries do, within the doc side's parity bound. Gated: runs where
//! `VORPAL_CODERANK_DIR` names the model and the CUDA rung opens; states its skip
//! elsewhere. Its own test binary, because the device switch is read once per process.

use std::sync::Arc;

use vorpal_ann::encoder::{CodeEncoder, GemmPath};

fn cosine(a: &[f32], b: &[f32]) -> f64 {
  a.iter().zip(b).map(|(x, y)| f64::from(*x) * f64::from(*y)).sum()
}

#[test]
fn concurrent_device_queries_match_lone_ones() {
  let Some(dir) = std::env::var_os("VORPAL_CODERANK_DIR") else {
    eprintln!("skipped: VORPAL_CODERANK_DIR unset");
    return;
  };
  // SAFETY: the only test in this binary, before any thread starts.
  unsafe { std::env::set_var("VORPAL_QUERY_ENCODER", "device") };
  let encoder = Arc::new(CodeEncoder::open(std::path::Path::new(&dir)).unwrap());
  if !matches!(encoder.doc_side_rung().path(), GemmPath::Cuda(_)) {
    eprintln!("skipped: no CUDA rung ({})", encoder.doc_side_rung().label());
    return;
  }
  let queries: Vec<String> = (0..48)
    .map(|i| match i % 4 {
      0 => format!("where is request number {i} parsed"),
      1 => format!("retry with backoff after failure {i}"),
      2 => "open the vector store and drop the oldest entries".to_string(),
      _ => format!("fn handler_{i}"),
    })
    .collect();
  let lone: Vec<Vec<f32>> = queries.iter().map(|q| encoder.embed_query_serving(q).unwrap()).collect();
  let fixed: Vec<Vec<f32>> = queries.iter().map(|q| encoder.embed_query(q).unwrap()).collect();
  let threads: Vec<_> = (0..16)
    .map(|t| {
      let (encoder, queries) = (encoder.clone(), queries.clone());
      std::thread::spawn(move || {
        (t..queries.len()).step_by(16).map(|i| (i, encoder.embed_query_serving(&queries[i]).unwrap())).collect::<Vec<_>>()
      })
    })
    .collect();
  let mut worst = (1.0f64, 1.0f64);
  for thread in threads {
    for (i, row) in thread.join().unwrap() {
      assert_eq!(row.len(), lone[i].len());
      worst.0 = worst.0.min(cosine(&row, &lone[i]));
      worst.1 = worst.1.min(cosine(&row, &fixed[i]));
    }
  }
  eprintln!("batched vs lone device query: min cosine {:.7}; vs fixed-order CPU: {:.7}", worst.0, worst.1);
  assert!(worst.0 >= 0.9999 && worst.1 >= 0.9999, "batched queries drifted: {worst:?}");
}
