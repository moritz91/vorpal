//! A read-only server (`vorpal mcp --read-only`, and the `scout` and `analysis` profiles)
//! serves an index another process owns and never writes a byte of it.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use vorpal_mcp::{Profile, Server};

fn call_tool(server: &mut Server, id: u64, tool: &str, args: Value) -> (String, bool) {
  let line = json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": tool, "arguments": args}}).to_string();
  let response: Value = serde_json::from_str(&server.handle_line(&line).expect("a response")).unwrap();
  let result = &response["result"];
  (result["content"][0]["text"].as_str().unwrap_or_default().to_owned(), result["isError"].as_bool().unwrap_or(true))
}

/// Every file under `root` with its length and modification time.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, (u64, std::time::SystemTime)> {
  let mut out = BTreeMap::new();
  let mut stack = vec![root.to_path_buf()];
  while let Some(dir) = stack.pop() {
    for entry in fs::read_dir(&dir).unwrap().flatten() {
      let meta = entry.metadata().unwrap();
      if meta.is_dir() {
        stack.push(entry.path());
      } else {
        out.insert(entry.path(), (meta.len(), meta.modified().unwrap()));
      }
    }
  }
  out
}

// One test: the switch is process-wide, so the builds this test needs come first.
#[test]
fn a_read_only_server_writes_nothing_follows_current_and_builds_nothing() {
  let base = std::env::temp_dir().join(format!("vorpal-mcp-read-only-{}", std::process::id()));
  let _ = fs::remove_dir_all(&base);
  let (src, index) = (base.join("src"), base.join("index"));
  fs::create_dir_all(&src).unwrap();
  fs::write(src.join("a.py"), "def first_helper():\n    return 1\n\ndef caller():\n    return first_helper()\n").unwrap();
  vorpal_index::build_index(&src, &index).unwrap();
  let first = fs::read_to_string(index.join("CURRENT")).unwrap();
  fs::write(src.join("a.py"), "def second_helper():\n    return 2\n\ndef caller():\n    return second_helper()\n").unwrap();
  vorpal_index::build_index(&src, &index).unwrap();
  let second = fs::read_to_string(index.join("CURRENT")).unwrap();
  assert_ne!(first, second);
  let first_kept = index.join(first.trim()).join("nodes.vseg").exists() || index.join(first.trim()).is_dir();
  if first_kept {
    fs::write(index.join("CURRENT"), &first).unwrap();
  }

  // From here on this process is a reader, like an agent's server on its daemon's index.
  vorpal_index::set_read_only();
  let before = snapshot(&index);
  let mut server = Server::with_profile(index.clone(), Profile::Analysis);
  let mut id = 0;
  let mut ask = |server: &mut Server, tool: &str, args: Value| {
    id += 1;
    call_tool(server, id, tool, args)
  };
  let (text, error) = ask(&mut server, "search", json!({"query": "helper"}));
  assert!(!error, "search answers from the index as it is: {text}");
  for (tool, args) in [
    ("code_search", json!({"query": "helper"})),
    ("node", json!({"name": "caller"})),
    ("graph", json!({"name": "caller", "relation": "callees"})),
    ("health", json!({})),
    ("scope", json!({})),
    ("text_search", json!({"query": "return"})),
    ("architecture", json!({})),
  ] {
    let _ = ask(&mut server, tool, args);
  }
  if first_kept {
    let (text, _) = ask(&mut server, "node", json!({"name": "first_helper"}));
    assert!(text.contains("first_helper"), "serves the generation CURRENT names: {text}");
    // The owner commits a newer generation; the reader's next query follows it.
    fs::write(index.join("CURRENT"), &second).unwrap();
    let (text, _) = ask(&mut server, "node", json!({"name": "second_helper"}));
    assert!(text.contains("second_helper"), "follows CURRENT to the newer generation: {text}");
  }
  for _ in 0..8 {
    server.tick();
    std::thread::sleep(std::time::Duration::from_millis(50));
  }
  drop(server);
  let mut after = snapshot(&index);
  // The only byte this test wrote itself.
  if first_kept {
    after.remove(&index.join("CURRENT"));
    let mut before = before.clone();
    before.remove(&index.join("CURRENT"));
    assert_eq!(before, after, "a read-only server writes nothing");
  } else {
    assert_eq!(before, after, "a read-only server writes nothing");
  }

  // Nor does it build: the `index` tool refuses, and nothing appears.
  let fresh = base.join("fresh-index");
  let mut server = Server::with_profile(fresh.clone(), Profile::Full);
  let (text, error) = call_tool(&mut server, 1, "index", json!({"src": src}));
  assert!(error && text.contains("read"), "{text}");
  drop(server);
  assert!(!fresh.join("CURRENT").exists());
  let _ = fs::remove_dir_all(&base);
}
