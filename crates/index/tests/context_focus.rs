//! A context asked for by definitions and files, not only in words.

use std::fs;

use vorpal_index::context::{ContextFocus, ContextPack};
use vorpal_index::source::SourcePin;
use vorpal_index::{SearchFilter, WarmOptions, build_index, context_pack, context_pack_for, warm_ann_with};

#[test]
fn named_definitions_and_files_anchor_the_context() {
  let base = std::env::temp_dir().join(format!("vorpal-context-focus-{}", std::process::id()));
  let _ = fs::remove_dir_all(&base);
  let (src, out) = (base.join("src"), base.join("index"));
  fs::create_dir_all(&src).unwrap();
  fs::write(src.join("retry.rs"), "/// How long to wait before the next attempt.\npub fn backoff(n: u32) -> u32 {\n    base_delay() << n\n}\n\nfn base_delay() -> u32 {\n    50\n}\n").unwrap();
  fs::write(src.join("client.rs"), "use crate::retry::backoff;\n\npub fn fetch() -> u32 {\n    backoff(3)\n}\n").unwrap();
  fs::write(src.join("paint.rs"), "/// Colours of the window frame.\npub fn frame_colour() -> u32 {\n    7\n}\n").unwrap();
  build_index(&src, &out).unwrap();
  warm_ann_with(&out, WarmOptions::default()).unwrap();
  let ask = |focus: &ContextFocus| -> ContextPack {
    context_pack_for(&out, focus, 2000, &SearchFilter::default(), &SourcePin::default()).unwrap()
  };
  let roles = |pack: &ContextPack| -> Vec<(String, &'static str)> {
    pack.items.iter().map(|item| (item.node.name.clone(), item.role)).collect()
  };

  // Words alone answer as before.
  let words = "how long to wait before the next attempt";
  let by_text = ask(&ContextFocus::text(words));
  let before = context_pack(&out, words, 2000, &SearchFilter::default()).unwrap();
  assert_eq!(serde_json::to_string(&by_text).unwrap(), serde_json::to_string(&before).unwrap());
  let backoff = by_text.items.iter().find(|item| item.node.name == "backoff").unwrap().node.external_id.clone().unwrap();

  // A definition: itself first, then what the graph connects to it, and nothing unconnected.
  let pack = ask(&ContextFocus { definitions: vec![backoff], ..Default::default() });
  let found = roles(&pack);
  assert_eq!(found[0], ("backoff".to_string(), "anchor"));
  assert!(found.contains(&("base_delay".to_string(), "callee")), "{found:?}");
  assert!(found.contains(&("fetch".to_string(), "caller")), "{found:?}");
  assert!(!found.iter().any(|(name, _)| name == "frame_colour"), "{found:?}");
  assert!(pack.items[0].source.as_deref().is_some_and(|text| text.contains("base_delay() << n")));

  // A file: its own definitions are the anchors.
  let file = src.canonicalize().unwrap().join("paint.rs").to_string_lossy().into_owned();
  assert_eq!(roles(&ask(&ContextFocus { paths: vec![file], ..Default::default() })), [("frame_colour".to_string(), "anchor")]);

  // A long file gives its most used definitions, and counts the others.
  let long: String = (0..27).map(|i| format!("pub fn step_{i}() {{}}\n")).collect();
  fs::write(src.join("long.rs"), long).unwrap();
  build_index(&src, &out).unwrap();
  warm_ann_with(&out, WarmOptions::default()).unwrap();
  let file = src.canonicalize().unwrap().join("long.rs").to_string_lossy().into_owned();
  let pack = ask(&ContextFocus { paths: vec![file], ..Default::default() });
  assert_eq!((pack.items.len(), pack.omitted), (20, 7));

  // What isn't in this tree is said, not guessed.
  let gone = ["eid:00000000000000000000000000000001".to_string(), "/no/such/file.rs".to_string()];
  let pack = ask(&ContextFocus { text: String::new(), definitions: vec![gone[0].clone()], paths: vec![gone[1].clone()] });
  assert!(pack.items.is_empty());
  assert_eq!(pack.unresolved, gone);
  let _ = fs::remove_dir_all(&base);
}
