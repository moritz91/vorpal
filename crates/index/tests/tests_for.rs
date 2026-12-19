//! The tests of a definition: its callers walked back to test code, nearest first, with test
//! helpers walked through rather than reported (vorpal_index::tests_for, docs/TEST_LINKS.md).

use std::fs;

use vorpal_index::build_index;
use vorpal_index::tests_for::{is_test_code, tests_for};
use vorpal_kg::{Kg, NodeId};

const FILES: &[(&str, &str)] = &[
  ("Cargo.toml", "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n"),
  (
    "src/lib.rs",
    "pub fn target() {}\npub fn mid() { target(); }\npub fn user() { mid(); }\n\n#[cfg(test)]\nmod tests {\n  use super::*;\n  fn helper() { mid(); }\n  #[test]\n  fn through_a_helper() { helper(); }\n  #[test]\n  fn calls_it() { target(); }\n}\n",
  ),
  ("tests/integration.rs", "use demo::mid;\n\n#[test]\nfn integration() { mid(); }\n"),
  ("lib/math.js", "function add(a, b) { return a + b; }\nmodule.exports = { add };\n"),
  ("test/math.test.cjs", "const { add } = require('../lib/math');\nit('adds', () => add(1, 2));\n"),
  ("test/helpers.cjs", "const { add } = require('../lib/math');\nfunction twice(x) { return add(x, x); }\nmodule.exports = { twice };\n"),
  ("test/twice.test.cjs", "const { twice } = require('./helpers.cjs');\nit('doubles', () => twice(2));\n"),
];

/// `(test name, its file, calls between, names it goes through)` for `name`, nearest first.
fn tests_of(kg: &Kg, root: &str, name: &str, depth: u8) -> Vec<(String, String, u8, Vec<String>)> {
  let id = (0..kg.node_count() as u64)
    .map(NodeId::new)
    .find(|&n| kg.node(n).is_some_and(|v| v.name == name && !is_test_code(kg, n) && v.span.1 > v.span.0))
    .unwrap_or_else(|| panic!("no definition {name}"));
  tests_for(kg, id, depth, 50)
    .into_iter()
    .map(|hit| {
      let test = kg.node(NodeId::new(hit.test)).unwrap();
      let file = test.path.strip_prefix(root).unwrap_or(test.path).trim_start_matches('/').to_string();
      let through = hit.via.iter().map(|&v| kg.node(NodeId::new(v)).unwrap().name.to_string()).collect();
      let name = if file.ends_with(".cjs") { "<file>".to_string() } else { test.name.to_string() };
      (name, file, hit.depth, through)
    })
    .collect()
}

fn hit(name: &str, file: &str, depth: u8, through: &[&str]) -> (String, String, u8, Vec<String>) {
  (name.into(), file.into(), depth, through.iter().map(|s| s.to_string()).collect())
}

#[test]
fn tests_are_found_through_callers_nearest_first_and_helpers_are_walked_through() {
  let base = std::env::temp_dir().join(format!("vorpal-tests-for-{}", std::process::id()));
  let _ = fs::remove_dir_all(&base);
  let (src, out) = (base.join("src"), base.join("index"));
  for (path, text) in FILES {
    let file = src.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, text).unwrap();
  }
  build_index(&src, &out).unwrap();
  let kg = Kg::load(&vorpal_kg::resolve_index_dir(&out)).unwrap();
  let root = src.canonicalize().unwrap().to_string_lossy().into_owned();

  // A unit test calling it, the integration test through `mid`, the helper-using unit test
  // through `helper` and `mid`; `user` calls `mid` too but is no test, so it is not reported.
  assert_eq!(tests_of(&kg, &root, "target", 3), vec![
    hit("calls_it", "src/lib.rs", 1, &[]),
    hit("integration", "tests/integration.rs", 2, &["mid"]),
    hit("through_a_helper", "src/lib.rs", 3, &["helper", "mid"]),
  ]);
  // The walk stops at the depth asked for.
  assert_eq!(tests_of(&kg, &root, "target", 1), vec![hit("calls_it", "src/lib.rs", 1, &[])]);
  // JavaScript: a test file's top-level `it(...)` calls belong to the file, which is the test;
  // the helper file's `twice` is test code that tests call, so it is walked through.
  assert_eq!(tests_of(&kg, &root, "add", 3), vec![
    hit("<file>", "test/math.test.cjs", 1, &[]),
    hit("<file>", "test/twice.test.cjs", 2, &["twice"]),
  ]);
  let _ = fs::remove_dir_all(&base);
}
