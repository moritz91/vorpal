//! The shared query encoder (`vorpal_ann::encoder::shared`) end to end: a client with
//! `VORPAL_QUERY_ENCODER=shared` embeds on the CPU while no server answers, then gets the
//! server's device vectors, concurrently, matching a lone device query; a client whose
//! model differs is refused and falls back; a document fill goes through the server. Gated: runs where `VORPAL_CODERANK_DIR`
//! names the model and the CUDA rung opens. Its own binary, because the switch is read
//! once per process.

#![cfg(unix)]

use std::sync::Arc;

use vorpal_ann::encoder::{CodeEncoder, shared};

fn cosine(a: &[f32], b: &[f32]) -> f64 {
  a.iter().zip(b).map(|(x, y)| f64::from(*x) * f64::from(*y)).sum()
}

#[test]
fn clients_share_one_device_encoder_and_fall_back_to_the_cpu() {
  let Some(dir) = std::env::var_os("VORPAL_CODERANK_DIR") else {
    eprintln!("skipped: VORPAL_CODERANK_DIR unset");
    return;
  };
  let scratch = std::env::temp_dir().join(format!("vorpal-shared-encoder-{}", std::process::id()));
  std::fs::create_dir_all(&scratch).unwrap();
  let socket = scratch.join("encoder.sock");
  // SAFETY: the only test in this binary, before any thread starts.
  unsafe {
    std::env::set_var("VORPAL_QUERY_ENCODER", "shared");
    std::env::set_var("VORPAL_ENCODER_SOCKET", &socket);
  }
  let dir = std::path::PathBuf::from(dir);
  // The client: its own handle, as an agent's process has. Nothing serves yet, so the
  // query embeds here, bit for bit the fixed-order CPU path.
  let client = Arc::new(CodeEncoder::open(&dir).unwrap());
  let query = "where are dense sidecar rows rescored";
  assert_eq!(client.embed_query_serving(query).unwrap(), client.embed_query(query).unwrap());

  let server = CodeEncoder::open_shared(&dir).unwrap();
  let Some(lone) = server.embed_query_on_device(query) else {
    eprintln!("skipped: no CUDA rung ({})", server.doc_side_rung().label());
    return;
  };
  let lone = lone.unwrap();
  let (sender, receiver) = std::sync::mpsc::channel();
  {
    let (server, socket) = (server.clone(), socket.clone());
    std::thread::spawn(move || {
      let result = shared::serve(server, &socket, |_| sender.send(()).unwrap());
      panic!("the server returned: {result:?}");
    });
  }
  receiver.recv_timeout(std::time::Duration::from_secs(120)).expect("server ready");
  // A second server on the same socket is refused while the first answers.
  let refused = shared::serve(server.clone(), &socket, |_| panic!("a second server must not start"));
  assert!(refused.unwrap_err().contains("already serves"));

  let served = client.embed_query_serving(query).unwrap();
  assert_eq!(served, lone, "the server's vector is its device vector");

  // A client that only ever asks the server never converts the model into its memory.
  let thin = CodeEncoder::open(&dir).unwrap();
  assert_eq!(thin.embed_query_serving(query).unwrap(), lone);
  assert!(!thin.weights_resident(), "a served client holds no converted weights");
  assert!(client.weights_resident(), "the client that fell back to the CPU did convert");

  // A document fill through the server: the server's own rows for the batch, its rung
  // named, and still nothing converted (nor any device opened) in the client.
  let documents = [
    "fn parse(input: &str) -> Result<Ast, Error>",
    "struct Router { routes: Vec<Route> }",
    "impl Drop for DeviceMatrix { fn drop(&mut self) {} }",
  ];
  let side = thin.doc_side();
  assert!(side.label().starts_with("shared cuda"), "label {}", side.label());
  assert_eq!(side.family(), "cuda-forward");
  let rows = side.embed(&documents).unwrap();
  let local = server.embed_batch_with(&documents, server.doc_side_rung().path()).unwrap();
  assert_eq!(rows, local, "served rows are the server's rows");
  assert!(!thin.weights_resident(), "a fill through the server converts nothing here");

  let queries: Vec<String> = (0..64).map(|i| format!("find handler number {i} for the request router")).collect();
  let threads: Vec<_> = (0..16)
    .map(|t| {
      let (client, queries) = (client.clone(), queries.clone());
      std::thread::spawn(move || {
        (t..queries.len()).step_by(16).map(|i| (i, client.embed_query_serving(&queries[i]).unwrap())).collect::<Vec<_>>()
      })
    })
    .collect();
  let mut worst = 1.0f64;
  for thread in threads {
    for (i, row) in thread.join().unwrap() {
      worst = worst.min(cosine(&row, &client.embed_query(&queries[i]).unwrap()));
    }
  }
  eprintln!("shared encoder, 16 clients: min cosine to the CPU path {worst:.7}");
  assert!(worst >= 0.9999, "shared vectors drifted: {worst}");

  // A request naming another model is refused.
  let mut stream = std::os::unix::net::UnixStream::connect(&socket).unwrap();
  let mut frame = b"VQE1".to_vec();
  frame.extend_from_slice(&(server.model_identity() ^ 1).to_le_bytes());
  frame.extend_from_slice(&1u32.to_le_bytes());
  frame.push(b'x');
  std::io::Write::write_all(&mut stream, &frame).unwrap();
  let mut answer = Vec::new();
  std::io::Read::read_to_end(&mut stream, &mut answer).unwrap();
  assert_eq!(answer[0], 1, "another model's request is refused");
  assert!(String::from_utf8_lossy(&answer[5..]).contains("holds model"));
  let _ = std::fs::remove_dir_all(&scratch);
}
