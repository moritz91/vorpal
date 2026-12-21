//! Several agents searching at once, each in its own index root, end to end: the
//! production ranking (`Searcher::records`, as `vorpal search` and MCP `search` run it)
//! with the encoder. Every agent's root is seeded from one base root, as Loom seeds an
//! agent's copy, so their dense rows are the same bytes (one device copy on the GPU).
//!
//! `agents_bench BASE WORK QUERIES AGENTS ROUNDS`
//! - BASE: an index root whose dense sidecar is filled (`encoder.dir`, `semantic.tier`).
//! - WORK: where the agents' roots go (`WORK/agent-N`, made once, kept for reruns).
//! - QUERIES: one query per line.
//!
//! Run it once per backend (`VORPAL_VECTOR_BACKEND=cpu|cuvs|auto`); prints p50/p90 of one
//! query and queries per second over all agents.

use std::path::{Path, PathBuf};
use std::time::Instant;

use vorpal_index::{SearchFilter, Searcher, seed_index_root};

fn main() {
  let args: Vec<String> = std::env::args().collect();
  if args.len() != 6 {
    eprintln!("usage: agents_bench BASE WORK QUERIES AGENTS ROUNDS");
    std::process::exit(2);
  }
  let base = PathBuf::from(&args[1]);
  let work = PathBuf::from(&args[2]);
  let queries: Vec<String> =
    std::fs::read_to_string(&args[3]).unwrap().lines().filter(|l| !l.trim().is_empty()).map(String::from).collect();
  let agents: usize = args[4].parse().unwrap();
  let rounds: usize = args[5].parse().unwrap();

  // Fill BASE's dense sidecar first when it is not (a warm, as the daemon's would).
  if !Searcher::open(&base).ok().and_then(|s| s.dense_status()).is_some_and(|(_, filled)| filled) {
    let t = Instant::now();
    vorpal_index::warm_ann(&base).unwrap();
    eprintln!("filled {} in {:.1} s", base.display(), t.elapsed().as_secs_f64());
  }
  let roots: Vec<PathBuf> = (0..agents)
    .map(|i| {
      let root = work.join(format!("agent-{i}"));
      if !root.join("CURRENT").exists() {
        std::fs::create_dir_all(&root).unwrap();
        seed_index_root(&base, &root).unwrap();
      }
      for file in ["encoder.dir", "semantic.tier"] {
        if base.join(file).exists() {
          std::fs::copy(base.join(file), root.join(file)).unwrap();
        }
      }
      root
    })
    .collect();

  let open = |root: &Path| {
    let s = Searcher::open(root).unwrap();
    let (rows, filled) = s.dense_status().expect("no dense sidecar: fill BASE first");
    assert!(filled, "dense sidecar not filled");
    (s, rows)
  };
  // One warm query per agent: opens the model and, on the GPU, uploads the rows once.
  let searchers: Vec<Searcher> = roots
    .iter()
    .map(|r| {
      let (s, rows) = open(r);
      let t = Instant::now();
      s.records(&queries[0], 20, &SearchFilter::default()).unwrap();
      eprintln!("{}: {rows} dense rows, first query {:.0} ms", r.display(), t.elapsed().as_secs_f64() * 1e3);
      s
    })
    .collect();

  let wall = Instant::now();
  let mut lat: Vec<f64> = std::thread::scope(|scope| {
    let handles: Vec<_> = searchers
      .iter()
      .enumerate()
      .map(|(i, s)| {
        let queries = &queries;
        scope.spawn(move || {
          let mut out = Vec::new();
          for r in 0..rounds {
            let q = &queries[(i * 7 + r) % queries.len()];
            let t = Instant::now();
            s.records(q, 20, &SearchFilter::default()).unwrap();
            out.push(t.elapsed().as_secs_f64() * 1e3);
          }
          out
        })
      })
      .collect();
    handles.into_iter().flat_map(|h| h.join().unwrap()).collect()
  });
  let secs = wall.elapsed().as_secs_f64();
  lat.sort_by(|a, b| a.total_cmp(b));
  let p = |f: f64| lat[((lat.len() as f64 * f) as usize).min(lat.len() - 1)];
  println!(
    "backend {} agents {agents} queries {} p50 {:.1} ms p90 {:.1} ms max {:.1} ms qps {:.1}",
    std::env::var("VORPAL_VECTOR_BACKEND").unwrap_or_else(|_| "cpu".into()),
    lat.len(),
    p(0.5),
    p(0.9),
    lat[lat.len() - 1],
    lat.len() as f64 / secs
  );
}
