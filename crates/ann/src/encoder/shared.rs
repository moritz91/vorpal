//! One query encoder on the GPU for every Vorpal process on the machine.
//!
//! Each process that embeds queries on the device opens its own CUDA context and keeps
//! its own copy of the model there (about 820 MiB on an RTX 3080), so six agents would
//! hold six copies. Instead, `vorpal serve-encoder` holds the one copy and answers
//! over a Unix socket; a process with `VORPAL_QUERY_ENCODER=shared` sends its query text
//! there and gets the vector back. Queries from all clients meet in the server's
//! combiner ([`crate::gpu`]), so concurrent agents share one forward.
//!
//! The socket: `VORPAL_ENCODER_SOCKET`, else `$VORPAL_HOME/encoder.sock`, else
//! `~/.vorpal/encoder.sock`; created owner-only. A request names the client's model
//! ([`CodeEncoder::model_identity`]); a server holding another model refuses it, so a
//! vector always comes from the model the index was built with. Whenever the server
//! cannot answer (not running, other model, timeout), the client embeds the query
//! itself, fixed-order on the CPU, and says so once on stderr.
//!
//! The same switch sends document fills (the dense sidecar's rows, embedded by
//! `__warm-ann` children and other builders) to the server in batches, so they no longer
//! open the device for themselves ([`super::DocSide`]); a fill whose server stops
//! answering continues on its own rung.
//!
//! Wire format, little-endian, one request per connection, each answer starting with a
//! status `u8` (0 = answer, 1 = refusal followed by length `u32` and that many bytes of
//! UTF-8 reason):
//! - query: `"VQE1"`, identity `u128`, text length `u32`, the query's UTF-8 (without the
//!   model's task prefix); answer length `u32`, then that many f32.
//! - documents: `"VDE1"`, identity `u128`, count `u32`, then per text its length `u32`
//!   and UTF-8; answer the server's rung label (length `u32`, UTF-8), count `u32`, width
//!   `u32`, then count × width f32. A count of 0 asks only for the label.

use std::io::{Read, Write};
use std::path::PathBuf;

const MAGIC: &[u8; 4] = b"VQE1";
const DOCUMENTS: &[u8; 4] = b"VDE1";
/// Longest text accepted; the model reads far fewer tokens anyway.
const MAX_TEXT: usize = 64 * 1024;
/// Longest answer accepted (a vector of this many f32, or a reason of this many bytes).
const MAX_ANSWER: usize = 64 * 1024;
/// Most documents in one request (a fill sends 256 at a time).
const MAX_DOCUMENTS: usize = 4096;
/// Most bytes of document text in one request.
const MAX_DOCUMENT_BYTES: usize = 64 << 20;

/// What a client asks.
#[derive(Debug)]
pub(crate) enum Request {
  Query { identity: u128, text: String },
  Documents { identity: u128, texts: Vec<String> },
}

impl Request {
  fn identity(&self) -> u128 {
    match self {
      Request::Query { identity, .. } | Request::Documents { identity, .. } => *identity,
    }
  }
}

/// The server's rows for a batch of documents, and the rung that computed them.
#[derive(Debug, PartialEq)]
pub(crate) struct DocumentRows {
  pub(crate) label: String,
  pub(crate) rows: Vec<Vec<f32>>,
}

/// Where the shared encoder listens (module doc).
pub fn socket_path() -> Option<PathBuf> {
  if let Some(path) = std::env::var_os("VORPAL_ENCODER_SOCKET") {
    return Some(PathBuf::from(path));
  }
  if let Some(home) = std::env::var_os("VORPAL_HOME") {
    return Some(PathBuf::from(home).join("encoder.sock"));
  }
  #[cfg(windows)]
  let user_home = std::env::var_os("USERPROFILE");
  #[cfg(not(windows))]
  let user_home = std::env::var_os("HOME");
  user_home.map(|home| PathBuf::from(home).join(".vorpal").join("encoder.sock"))
}

pub(crate) fn write_request(out: &mut impl Write, identity: u128, query: &str) -> std::io::Result<()> {
  let mut frame = Vec::with_capacity(24 + query.len());
  frame.extend_from_slice(MAGIC);
  frame.extend_from_slice(&identity.to_le_bytes());
  frame.extend_from_slice(&(query.len() as u32).to_le_bytes());
  frame.extend_from_slice(query.as_bytes());
  out.write_all(&frame)
}

pub(crate) fn write_documents(out: &mut impl Write, identity: u128, texts: &[&str]) -> std::io::Result<()> {
  let mut frame = Vec::with_capacity(24 + texts.iter().map(|t| 4 + t.len()).sum::<usize>());
  frame.extend_from_slice(DOCUMENTS);
  frame.extend_from_slice(&identity.to_le_bytes());
  frame.extend_from_slice(&(texts.len() as u32).to_le_bytes());
  for text in texts {
    frame.extend_from_slice(&(text.len() as u32).to_le_bytes());
    frame.extend_from_slice(text.as_bytes());
  }
  out.write_all(&frame)
}

fn read_u32(input: &mut impl Read, what: &str) -> Result<usize, String> {
  let mut bytes = [0u8; 4];
  input.read_exact(&mut bytes).map_err(|e| format!("{what}: {e}"))?;
  Ok(u32::from_le_bytes(bytes) as usize)
}

fn read_text(input: &mut impl Read, len: usize, what: &str) -> Result<String, String> {
  let mut text = vec![0u8; len];
  input.read_exact(&mut text).map_err(|e| format!("{what}: {e}"))?;
  String::from_utf8(text).map_err(|_| format!("{what}: not UTF-8"))
}

fn read_f32s(input: &mut impl Read, count: usize, what: &str) -> Result<Vec<f32>, String> {
  let mut bytes = vec![0u8; count * 4];
  input.read_exact(&mut bytes).map_err(|e| format!("{what}: {e}"))?;
  Ok(bytes.chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect())
}

pub(crate) fn read_request(input: &mut impl Read) -> Result<Request, String> {
  let mut head = [0u8; 20];
  input.read_exact(&mut head).map_err(|e| format!("request: {e}"))?;
  let identity = u128::from_le_bytes(head[4..20].try_into().unwrap());
  if &head[..4] == MAGIC {
    let len = read_u32(input, "request")?;
    if len > MAX_TEXT {
      return Err(format!("request: query of {len} bytes, more than {MAX_TEXT}"));
    }
    return Ok(Request::Query { identity, text: read_text(input, len, "request")? });
  }
  if &head[..4] != DOCUMENTS {
    return Err("request: not a Vorpal query-encoder request".to_string());
  }
  let count = read_u32(input, "request")?;
  if count > MAX_DOCUMENTS {
    return Err(format!("request: {count} documents, more than {MAX_DOCUMENTS}"));
  }
  let (mut texts, mut total) = (Vec::with_capacity(count), 0usize);
  for _ in 0..count {
    let len = read_u32(input, "request")?;
    total += len;
    if len > MAX_TEXT || total > MAX_DOCUMENT_BYTES {
      return Err(format!("request: document text past the limits ({MAX_TEXT} bytes each, {MAX_DOCUMENT_BYTES} in all)"));
    }
    texts.push(read_text(input, len, "request")?);
  }
  Ok(Request::Documents { identity, texts })
}

fn write_refusal(frame: &mut Vec<u8>, reason: &str) {
  frame.push(1);
  frame.extend_from_slice(&(reason.len() as u32).to_le_bytes());
  frame.extend_from_slice(reason.as_bytes());
}

pub(crate) fn write_document_rows(out: &mut impl Write, answer: &Result<DocumentRows, String>) -> std::io::Result<()> {
  let mut frame = Vec::new();
  match answer {
    Ok(DocumentRows { label, rows }) => {
      let width = rows.first().map_or(0, Vec::len);
      if rows.iter().any(|row| row.len() != width) {
        write_refusal(&mut frame, "ragged rows (invariant)");
      } else {
        frame.push(0);
        frame.extend_from_slice(&(label.len() as u32).to_le_bytes());
        frame.extend_from_slice(label.as_bytes());
        frame.extend_from_slice(&(rows.len() as u32).to_le_bytes());
        frame.extend_from_slice(&(width as u32).to_le_bytes());
        rows.iter().flatten().for_each(|v| frame.extend_from_slice(&v.to_le_bytes()));
      }
    }
    Err(reason) => write_refusal(&mut frame, reason),
  }
  out.write_all(&frame)
}

fn read_refusal(input: &mut impl Read) -> String {
  let reason = read_u32(input, "answer")
    .and_then(|len| if len > MAX_ANSWER { Err("overlong".to_string()) } else { read_text(input, len, "answer") });
  match reason {
    Ok(reason) => format!("refused: {reason}"),
    Err(e) => format!("refused, reason unreadable ({e})"),
  }
}

pub(crate) fn read_document_rows(input: &mut impl Read) -> Result<DocumentRows, String> {
  let mut status = [0u8; 1];
  input.read_exact(&mut status).map_err(|e| format!("answer: {e}"))?;
  match status[0] {
    0 => {}
    1 => return Err(read_refusal(input)),
    other => return Err(format!("answer: unknown status {other}")),
  }
  let len = read_u32(input, "answer")?;
  if len > MAX_ANSWER {
    return Err("answer: overlong label".to_string());
  }
  let label = read_text(input, len, "answer")?;
  let (count, width) = (read_u32(input, "answer")?, read_u32(input, "answer")?);
  if count > MAX_DOCUMENTS || width > MAX_ANSWER {
    return Err(format!("answer: {count} rows of {width}, past the limits"));
  }
  let flat = read_f32s(input, count * width, "answer")?;
  let rows = if width == 0 { vec![Vec::new(); count] } else { flat.chunks_exact(width).map(<[f32]>::to_vec).collect() };
  Ok(DocumentRows { label, rows })
}

pub(crate) fn write_answer(out: &mut impl Write, answer: &Result<Vec<f32>, String>) -> std::io::Result<()> {
  let mut frame = Vec::new();
  match answer {
    Ok(row) => {
      frame.push(0);
      frame.extend_from_slice(&(row.len() as u32).to_le_bytes());
      row.iter().for_each(|v| frame.extend_from_slice(&v.to_le_bytes()));
    }
    Err(reason) => {
      frame.push(1);
      frame.extend_from_slice(&(reason.len() as u32).to_le_bytes());
      frame.extend_from_slice(reason.as_bytes());
    }
  }
  out.write_all(&frame)
}

/// The server's answer: the vector, or its refusal as `Err`. An I/O or framing failure is
/// also `Err`.
pub(crate) fn read_answer(input: &mut impl Read) -> Result<Vec<f32>, String> {
  let mut status = [0u8; 1];
  input.read_exact(&mut status).map_err(|e| format!("answer: {e}"))?;
  match status[0] {
    0 => {
      let len = read_u32(input, "answer")?;
      if len > MAX_ANSWER {
        return Err(format!("answer: {len} elements, more than {MAX_ANSWER}"));
      }
      read_f32s(input, len, "answer")
    }
    1 => Err(read_refusal(input)),
    other => Err(format!("answer: unknown status {other}")),
  }
}

#[cfg(unix)]
mod unix {
  use std::os::unix::net::{UnixListener, UnixStream};
  use std::path::Path;
  use std::sync::Arc;
  use std::sync::atomic::{AtomicUsize, Ordering};
  use std::time::Duration;

  use super::{
    DocumentRows, Request, read_answer, read_document_rows, read_request, write_answer, write_document_rows,
    write_documents, write_request,
  };
  use crate::encoder::{CodeEncoder, GemmPath};

  /// How long a client waits for its vector before embedding the query itself.
  const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
  /// How long a fill waits for a batch's rows (they queue behind other fills' parts).
  const DOCUMENTS_TIMEOUT: Duration = Duration::from_secs(300);
  /// Connections served at once; beyond, a client is turned away and embeds itself.
  const MAX_CLIENTS: usize = 256;

  /// Ask the server at `path` for the embedding of `query` under `identity`.
  pub(crate) fn ask(path: &Path, identity: u128, query: &str) -> Result<Vec<f32>, String> {
    let mut stream = UnixStream::connect(path).map_err(|e| format!("{}: {e}", path.display()))?;
    stream.set_read_timeout(Some(ANSWER_TIMEOUT)).map_err(|e| e.to_string())?;
    stream.set_write_timeout(Some(ANSWER_TIMEOUT)).map_err(|e| e.to_string())?;
    write_request(&mut stream, identity, query).map_err(|e| format!("request: {e}"))?;
    read_answer(&mut stream)
  }

  /// Ask the server at `path` for the rows of `texts` under `identity`.
  pub(crate) fn ask_documents(path: &Path, identity: u128, texts: &[&str]) -> Result<DocumentRows, String> {
    let mut stream = UnixStream::connect(path).map_err(|e| format!("{}: {e}", path.display()))?;
    stream.set_read_timeout(Some(DOCUMENTS_TIMEOUT)).map_err(|e| e.to_string())?;
    stream.set_write_timeout(Some(DOCUMENTS_TIMEOUT)).map_err(|e| e.to_string())?;
    write_documents(&mut stream, identity, texts).map_err(|e| format!("request: {e}"))?;
    read_document_rows(&mut stream)
  }

  /// The server's rows for a fill's batch: the same normalized rows the doc side computes
  /// on this rung in-process.
  fn documents(encoder: &CodeEncoder, texts: &[String]) -> Result<DocumentRows, String> {
    let rung = encoder.doc_side_rung();
    let path = rung.path();
    if !matches!(path, GemmPath::Cuda(_)) {
      return Err("the device rung was retired".to_string());
    }
    let borrowed: Vec<&str> = texts.iter().map(String::as_str).collect();
    let rows = if borrowed.is_empty() { Vec::new() } else { encoder.embed_batch_with(&borrowed, path)? };
    Ok(DocumentRows { label: rung.label(), rows })
  }

  /// Serve query embeddings for `encoder` at `path` until the process ends. Refuses to
  /// start without a device rung (a CPU server would only add a socket hop), or while
  /// another server answers at `path`; a socket file nobody answers on is replaced.
  pub fn serve(encoder: Arc<CodeEncoder>, path: &Path, ready: impl FnOnce(&str)) -> Result<(), String> {
    if encoder.embed_query_on_device("warm up the device").is_none() {
      let rung = encoder.doc_side_rung();
      let why = rung.refusal().map(|r| format!(": {r}")).unwrap_or_default();
      return Err(format!("no CUDA device for the encoder ({}){why}", rung.label()));
    }
    if UnixStream::connect(path).is_ok() {
      return Err(format!("another encoder already serves at {}", path.display()));
    }
    if let Some(dir) = path.parent() {
      std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    match std::fs::remove_file(path) {
      Ok(()) => {}
      Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
      Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    let listener = UnixListener::bind(path).map_err(|e| format!("{}: {e}", path.display()))?;
    {
      use std::os::unix::fs::PermissionsExt;
      std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    ready(&encoder.doc_side_rung().label());
    let identity = encoder.model_identity();
    let clients = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
      let Ok(mut stream) = stream else { continue };
      if clients.fetch_add(1, Ordering::AcqRel) >= MAX_CLIENTS {
        clients.fetch_sub(1, Ordering::AcqRel);
        let _ = write_answer(&mut stream, &Err("busy".to_string()));
        continue;
      }
      let (encoder, clients) = (encoder.clone(), clients.clone());
      std::thread::spawn(move || {
        let _ = stream.set_read_timeout(Some(DOCUMENTS_TIMEOUT));
        let other = |asked: u128| format!("this server holds model {identity:032x}, the request names {asked:032x}");
        // A refusal has one form for every kind of request.
        let _ = match read_request(&mut stream) {
          Ok(request) if request.identity() != identity => write_answer(&mut stream, &Err(other(request.identity()))),
          Ok(Request::Query { text, .. }) => {
            let answer =
              encoder.embed_query_on_device(&text).unwrap_or_else(|| Err("the device rung was retired".to_string()));
            write_answer(&mut stream, &answer)
          }
          Ok(Request::Documents { texts, .. }) => write_document_rows(&mut stream, &documents(&encoder, &texts)),
          Err(e) => write_answer(&mut stream, &Err(e)),
        };
        clients.fetch_sub(1, Ordering::AcqRel);
      });
    }
    Ok(())
  }
}

#[cfg(unix)]
pub use unix::serve;

/// The shared server's vector for `query`, or why there is none.
pub(crate) fn ask(identity: u128, query: &str) -> Result<Vec<f32>, String> {
  let path = socket_path().ok_or_else(|| "no socket path (set VORPAL_ENCODER_SOCKET)".to_string())?;
  #[cfg(unix)]
  return unix::ask(&path, identity, query);
  #[cfg(not(unix))]
  {
    let _ = (identity, query);
    Err(format!("{}: a shared encoder needs Unix sockets", path.display()))
  }
}

/// The shared server's rows for `texts` (none: only its rung label), or why there are
/// none.
pub(crate) fn ask_documents(identity: u128, texts: &[&str]) -> Result<DocumentRows, String> {
  let path = socket_path().ok_or_else(|| "no socket path (set VORPAL_ENCODER_SOCKET)".to_string())?;
  #[cfg(unix)]
  return unix::ask_documents(&path, identity, texts);
  #[cfg(not(unix))]
  {
    let _ = (identity, texts);
    Err(format!("{}: a shared encoder needs Unix sockets", path.display()))
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn frames_round_trip() {
    let mut wire = Vec::new();
    write_request(&mut wire, 0x0123_4567_89ab_cdef_0011_2233_4455_6677, "find the parser ✓").unwrap();
    let Request::Query { identity, text } = read_request(&mut wire.as_slice()).unwrap() else { panic!("a query") };
    assert_eq!((identity, text.as_str()), (0x0123_4567_89ab_cdef_0011_2233_4455_6677, "find the parser ✓"));

    let mut wire = Vec::new();
    write_documents(&mut wire, 7, &["fn a() {}", "", "struct ✓;"]).unwrap();
    let Request::Documents { identity, texts } = read_request(&mut wire.as_slice()).unwrap() else { panic!("documents") };
    assert_eq!((identity, texts), (7, vec!["fn a() {}".to_string(), String::new(), "struct ✓;".to_string()]));

    for rows in [vec![vec![1.0f32, -0.5], vec![0.25, 2.0]], Vec::new()] {
      let answer = DocumentRows { label: "cuda-forward".to_string(), rows };
      let mut wire = Vec::new();
      write_document_rows(&mut wire, &Ok(DocumentRows { label: answer.label.clone(), rows: answer.rows.clone() })).unwrap();
      assert_eq!(read_document_rows(&mut wire.as_slice()).unwrap(), answer);
    }
    let mut wire = Vec::new();
    write_answer(&mut wire, &Err("other model".to_string())).unwrap();
    assert_eq!(read_document_rows(&mut wire.as_slice()).unwrap_err(), "refused: other model", "one refusal form");

    let mut wire = Vec::new();
    write_answer(&mut wire, &Ok(vec![0.5, -1.25, f32::MIN_POSITIVE])).unwrap();
    assert_eq!(read_answer(&mut wire.as_slice()).unwrap(), vec![0.5, -1.25, f32::MIN_POSITIVE]);

    let mut wire = Vec::new();
    write_answer(&mut wire, &Err("other model".to_string())).unwrap();
    assert_eq!(read_answer(&mut wire.as_slice()).unwrap_err(), "refused: other model");
  }

  #[test]
  fn malformed_frames_are_refused() {
    assert!(read_request(&mut &b"HTTP/1.1 GET"[..]).is_err());
    let mut wire = Vec::new();
    write_request(&mut wire, 1, "x").unwrap();
    wire[20..24].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(read_request(&mut wire.as_slice()).unwrap_err().contains("more than"));
    assert!(read_answer(&mut &[7u8, 0, 0, 0, 0][..]).unwrap_err().contains("unknown status"));
    assert!(read_answer(&mut &[0u8, 2, 0][..]).is_err(), "a truncated answer is an error");
    let mut wire = Vec::new();
    write_documents(&mut wire, 1, &["x"]).unwrap();
    wire[20..24].copy_from_slice(&(5000u32).to_le_bytes());
    assert!(read_request(&mut wire.as_slice()).unwrap_err().contains("documents, more than"));
    let ragged = Ok(DocumentRows { label: String::new(), rows: vec![vec![1.0], vec![1.0, 2.0]] });
    let mut wire = Vec::new();
    write_document_rows(&mut wire, &ragged).unwrap();
    assert!(read_document_rows(&mut wire.as_slice()).unwrap_err().contains("ragged"));
  }
}
