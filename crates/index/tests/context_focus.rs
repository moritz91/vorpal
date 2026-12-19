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

/// A named definition has its source before anything around it has, cut when it must be.
#[test]
fn named_definitions_have_their_source_first() {
  let base = std::env::temp_dir().join(format!("vorpal-context-named-{}", std::process::id()));
  let _ = fs::remove_dir_all(&base);
  let (src, out) = (base.join("src"), base.join("index"));
  fs::create_dir_all(&src).unwrap();
  // One long function (about 2 000 bytes, with two-byte letters) calling small ones.
  let steps: String = (0..40).map(|i| format!("    small_{}(); // Schritt über {i} hinaus, ausführlich\n", i % 4)).collect();
  let small: String = (0..4).map(|i| format!("fn small_{i}() {{\n    let _ = {i};\n}}\n")).collect();
  fs::write(src.join("a.rs"), format!("pub fn long_one() {{\n{steps}}}\n\npub fn second() {{\n    long_one()\n}}\n\n{small}")).unwrap();
  build_index(&src, &out).unwrap();
  warm_ann_with(&out, WarmOptions::default()).unwrap();
  let pack = |definitions: Vec<String>, budget: usize| {
    let focus = ContextFocus { definitions, ..Default::default() };
    let pack = context_pack_for(&out, &focus, budget, &SearchFilter::default(), &SourcePin::default()).unwrap();
    assert!(pack.used_tokens <= budget, "{} of {budget}", pack.used_tokens);
    assert_eq!(pack.used_tokens, pack.items.iter().map(|item| item.tokens).sum::<usize>());
    pack
  };
  let all = context_pack(&out, "long_one second", 4000, &SearchFilter::default()).unwrap();
  let eid = |name: &str| all.items.iter().find(|item| item.node.name == name).unwrap().node.external_id.clone().unwrap();
  let source = |pack: &ContextPack, name: &str| pack.items.iter().find(|item| item.node.name == name).and_then(|item| item.source.clone());

  // Room for all of it: whole, with its neighbours.
  let whole = pack(vec![eid("long_one")], 2000);
  assert!(source(&whole, "long_one").unwrap().ends_with('}'));
  assert!(source(&whole, "small_0").is_some());
  // Not enough: cut at a line, where it was a signature beside its neighbours' sources.
  let tight = source(&pack(vec![eid("long_one")], 300), "long_one").expect("source, cut");
  assert!(tight.starts_with("pub fn long_one()") && tight.ends_with("ausführlich\n…"), "{tight}");
  // Two named: the short one whole, the long one gets the rest, in either order.
  for names in [["long_one", "second"], ["second", "long_one"]] {
    let both = pack(names.map(eid).to_vec(), 400);
    assert!(source(&both, "second").unwrap().ends_with('}'));
    assert!(source(&both, "long_one").unwrap().len() > 400);
  }
  // No room for a useful piece: the signature.
  let least = pack(vec![eid("long_one")], 40);
  assert_eq!((least.items[0].node.name.as_str(), source(&least, "long_one")), ("long_one", None));
  let _ = fs::remove_dir_all(&base);
}

/// A JavaScript test is its file (its `it(...)` calls belong to the file): a pack lists the file
/// as a test of what it reaches, at the line of its call toward it.
#[test]
fn a_javascript_test_file_is_a_test_item_at_its_calls_line() {
  let base = std::env::temp_dir().join(format!("vorpal-context-js-tests-{}", std::process::id()));
  let _ = fs::remove_dir_all(&base);
  let (src, out) = (base.join("src"), base.join("index"));
  for (path, text) in [
    ("lib/math.js", "function add(a, b) { return a + b; }\nfunction twice(x) { return add(x, x); }\nmodule.exports = { add, twice };\n"),
    ("test/math.test.cjs", "const { add } = require('../lib/math');\n\nit('adds', () => {\n  if (add(1, 2) !== 3) throw new Error('sum');\n});\n"),
    ("test/twice.test.cjs", "const { twice } = require('../lib/math');\nit('doubles', () => twice(2));\n"),
  ] {
    let file = src.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, text).unwrap();
  }
  build_index(&src, &out).unwrap();
  let kg = vorpal_kg::Kg::load(&vorpal_kg::resolve_index_dir(&out)).unwrap();
  let add = (0..kg.node_count() as u64)
    .map(vorpal_kg::NodeId::new)
    .find(|&n| kg.node(n).is_some_and(|v| v.name == "add" && v.path.ends_with("math.js")))
    .and_then(|n| vorpal_index::records::node_record(&kg, n))
    .and_then(|r| r.external_id)
    .unwrap();
  let pack = context_pack_for(&out, &ContextFocus { definitions: vec![add], ..Default::default() }, 2000, &SearchFilter::default(), &SourcePin::default()).unwrap();
  let tests: Vec<_> = pack.items.iter().filter(|item| item.role == "test").collect();
  let direct = tests.iter().find(|item| item.node.path.ends_with("test/math.test.cjs")).unwrap_or_else(|| panic!("{:?}", pack.items));
  assert_eq!(direct.lines, Some([4, 4]));
  assert!(direct.source.as_deref().is_some_and(|s| s.contains("add(1, 2)")), "{:?}", direct.source);
  let through = tests.iter().find(|item| item.node.path.ends_with("test/twice.test.cjs")).unwrap_or_else(|| panic!("{:?}", pack.items));
  assert!(through.why.contains("through twice"), "{}", through.why);
  let _ = fs::remove_dir_all(&base);
}
