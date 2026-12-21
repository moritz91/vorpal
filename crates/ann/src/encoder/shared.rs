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
//! Wire format, little-endian, one request per connection:
//! request `"VQE1"`, identity `u128`, text length `u32`, the query's UTF-8 (without the
//! model's task prefix); answer status `u8` (0 = vector, 1 = refusal), length `u32`,
//! then `length` f32 or `length` bytes of UTF-8 reason.

use std::io::{Read, Write};
use std::path::PathBuf;

const MAGIC: &[u8; 4] = b"VQE1";
/// Longest query text accepted; the model reads far fewer tokens anyway.
const MAX_TEXT: usize = 64 * 1024;
/// Longest answer accepted (a vector of this many f32, or a reason of this many bytes).
const MAX_ANSWER: usize = 64 * 1024;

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

pub(crate) fn read_request(input: &mut impl Read) -> Result<(u128, String), String> {
  let mut head = [0u8; 24];
  input.read_exact(&mut head).map_err(|e| format!("request: {e}"))?;
  if &head[..4] != MAGIC {
    return Err("request: not a Vorpal query-encoder request".to_string());
  }
  let identity = u128::from_le_bytes(head[4..20].try_into().unwrap());
  let len = u32::from_le_bytes(head[20..24].try_into().unwrap()) as usize;
  if len > MAX_TEXT {
    return Err(format!("request: query of {len} bytes, more than {MAX_TEXT}"));
  }
  let mut text = vec![0u8; len];
  input.read_exact(&mut text).map_err(|e| format!("request: {e}"))?;
  let text = String::from_utf8(text).map_err(|_| "request: query is not UTF-8".to_string())?;
  Ok((identity, text))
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
  let mut head = [0u8; 5];
  input.read_exact(&mut head).map_err(|e| format!("answer: {e}"))?;
  let len = u32::from_le_bytes(head[1..5].try_into().unwrap()) as usize;
  if len > MAX_ANSWER {
    return Err(format!("answer: {len} elements, more than {MAX_ANSWER}"));
  }
  match head[0] {
    0 => {
      let mut bytes = vec![0u8; len * 4];
      input.read_exact(&mut bytes).map_err(|e| format!("answer: {e}"))?;
      Ok(bytes.chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect())
    }
    1 => {
      let mut bytes = vec![0u8; len];
      input.read_exact(&mut bytes).map_err(|e| format!("answer: {e}"))?;
      Err(format!("refused: {}", String::from_utf8_lossy(&bytes)))
    }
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

  use super::{read_answer, read_request, write_answer, write_request};
  use crate::encoder::CodeEncoder;

  /// How long a client waits for its vector before embedding the query itself.
  const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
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
        let _ = stream.set_read_timeout(Some(ANSWER_TIMEOUT));
        let answer = match read_request(&mut stream) {
          Ok((asked, _)) if asked != identity => {
            Err(format!("this server holds model {identity:032x}, the request names {asked:032x}"))
          }
          Ok((_, query)) => encoder
            .embed_query_on_device(&query)
            .unwrap_or_else(|| Err("the device rung was retired".to_string())),
          Err(e) => Err(e),
        };
        let _ = write_answer(&mut stream, &answer);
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

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn frames_round_trip() {
    let mut wire = Vec::new();
    write_request(&mut wire, 0x0123_4567_89ab_cdef_0011_2233_4455_6677, "find the parser ✓").unwrap();
    let (identity, text) = read_request(&mut wire.as_slice()).unwrap();
    assert_eq!((identity, text.as_str()), (0x0123_4567_89ab_cdef_0011_2233_4455_6677, "find the parser ✓"));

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
  }
}
