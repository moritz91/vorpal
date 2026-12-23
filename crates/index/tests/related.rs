//! Definitions that resemble one another with nothing linking them.

use std::fs;

use vorpal_index::context::ContextFocus;
use vorpal_index::records::{Selected, resembling_records};
use vorpal_index::source::SourcePin;
use vorpal_index::{GraphTarget, SearchFilter, WarmOptions, build_index, context_pack_for, warm_ann_with};

const RUST: &str = "/// The folder where a running daemon leaves its port and token.\npub fn runtime_dir() -> String {\n    let home = std::env::var(\"XDG_RUNTIME_DIR\").unwrap_or_default();\n    announce(&home);\n    format!(\"{home}/daemon/run\")\n}\n\nfn announce(home: &str) {\n    println!(\"runtime dir of the running daemon: {home}\");\n}\n";
const SCRIPT: &str = "// The folder where a running daemon leaves its port and token.\nfunction runtimeDir() {\n  const home = process.env.XDG_RUNTIME_DIR || '';\n  return home + '/daemon/run';\n}\n";
const CALLER: &str = "use crate::discovery::runtime_dir;\n\npub fn find_daemon() -> String {\n    // the runtime dir of the running daemon, its port and token\n    runtime_dir()\n}\n";
const OTHER: &str = "/// Mixes two colours of the palette.\npub fn blend(left: u32, right: u32) -> u32 {\n    (left + right) / 2\n}\n";

fn target(name: &str) -> GraphTarget {
  GraphTarget { name: name.to_string(), ..GraphTarget::default() }
}

#[test]
fn a_counterpart_in_another_language_is_found_and_never_called_a_link() {
  let base = std::env::temp_dir().join(format!("vorpal-related-{}", std::process::id()));
  let _ = fs::remove_dir_all(&base);
  let (src, out) = (base.join("src"), base.join("index"));
  // Its twin among the tests and in vendored code is no answer.
  for (path, text) in [
    ("daemon/discovery.rs", RUST),
    ("daemon/find.rs", CALLER),
    ("daemon/paint.rs", OTHER),
    ("scripts/start.js", SCRIPT),
    ("tests/start.test.js", SCRIPT),
    ("vendor/start.js", SCRIPT),
  ] {
    let file = src.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, text).unwrap();
  }
  build_index(&src, &out).unwrap();
  let names = |name: &str| match resembling_records(&out, &target(name), 10).unwrap() {
    Selected::Hits(hits) => hits.iter().map(|hit| (hit.node.name.clone(), hit.node.path.clone())).collect::<Vec<_>>(),
    _ => panic!("{name} should be one definition"),
  };
  // Without the text tier it says so instead of answering "nothing".
  let Err(cold) = resembling_records(&out, &target("runtime_dir"), 10) else { panic!("no text tier yet") };
  assert!(cold.contains("no definition-text tier"), "{cold}");
  warm_ann_with(&out, WarmOptions::default()).unwrap();

  // The script's function; not the caller (linked), the same file's, the test's or the vendored one.
  let found = names("runtime_dir");
  assert_eq!(found.len(), 1, "{found:?}");
  assert!(found[0].0 == "runtimeDir" && found[0].1.ends_with("scripts/start.js"), "{found:?}");
  // What has no counterpart gets none, rather than its nearest stranger.
  assert_eq!(names("blend"), []);
  assert!(matches!(resembling_records(&out, &target("no_such_name"), 10), Ok(Selected::NoMatch)));

  // In a context: after what is linked, as a signature, with no grade.
  let eid = |name: &str| {
    let kg = vorpal_kg::Kg::load(&vorpal_kg::resolve_index_dir(&out)).unwrap();
    (0..kg.node_count() as u64)
      .filter_map(|id| vorpal_index::records::node_record(&kg, vorpal_kg::NodeId::new(id)))
      .find(|node| node.name == name)
      .and_then(|node| node.external_id)
      .unwrap()
  };
  let ask = |focus: ContextFocus| context_pack_for(&out, &focus, 2000, &SearchFilter::default(), &SourcePin::default()).unwrap();
  let pack = ask(ContextFocus { definitions: vec![eid("runtime_dir")], ..Default::default() });
  let roles: Vec<_> = pack.items.iter().map(|item| (item.node.name.as_str(), item.role)).collect();
  assert_eq!(roles.last(), Some(&("runtimeDir", "related")), "{roles:?}");
  assert!(roles.contains(&("find_daemon", "caller")) && roles.contains(&("announce", "callee")), "{roles:?}");
  let item = pack.items.last().unwrap();
  assert!(item.grade.is_none() && item.source.is_none() && item.lines.is_some());
  assert_eq!(item.why, "similar to runtime_dir, but nothing links them");
  // A question in words names no definition: search already ranks by resemblance.
  let words = ask(ContextFocus::text("runtime_dir"));
  assert!(words.items.iter().all(|item| item.role != "related"));
  // Changed since it was indexed: its text is no longer what the graph describes.
  fs::write(src.join("daemon/discovery.rs"), RUST.replace("port", "address")).unwrap();
  assert!(resembling_records(&out, &target("runtime_dir"), 10).is_err_and(|err| err.contains("changed since it was indexed")));
  let _ = fs::remove_dir_all(&base);
}
