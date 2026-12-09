//! Durable ids are a function of the TREE, never its mount point (the spelling law of
//! `vorpal_kg::identity`): the same tree indexed in two folders has the same external ids.
//! Before, the id hashed the absolute path, so every clone and every mirror folder of a
//! repository gave its definitions other ids, and an id kept outside one index (a link, a
//! note, a statement in git) named nothing in another.

use std::fs;

use vorpal_index::build_index;
use vorpal_kg::{Kg, NodeId};

const FILES: &[(&str, &str)] = &[
  ("a.rs", "pub struct Store;\n\nimpl Store {\n    pub fn new() -> Self {\n        Store\n    }\n    pub fn open(&self) -> i32 {\n        helper()\n    }\n}\n\nfn helper() -> i32 {\n    1\n}\n"),
  ("nested/b.py", "class Queue:\n    def new(self):\n        return 0\n\ndef helper():\n    return 2\n"),
];

fn ids(base: &std::path::Path) -> Vec<(String, String, u128)> {
  let src = base.join("src");
  let out = base.join("index");
  let _ = fs::remove_dir_all(base);
  // Past one writer's share (16 files): the build fans out to per-file writers and shards,
  // each of which must hash under the same root.
  let generated: Vec<(String, String)> = (0..40)
    .map(|i| (format!("gen/f{i:02}.rs"), format!("pub fn run() -> i32 {{\n    {i}\n}}\n\npub fn f{i:02}() -> i32 {{\n    run()\n}}\n")))
    .collect();
  let all = FILES.iter().map(|(n, t)| (n.to_string(), t.to_string())).chain(generated);
  for (name, text) in all {
    let path = src.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
  }
  build_index(&src, &out).unwrap();
  let kg = Kg::load(&out).unwrap();
  let root = src.canonicalize().unwrap().to_string_lossy().into_owned();
  let mut ids: Vec<(String, String, u128)> = (0..kg.node_count() as u64)
    .filter_map(|i| kg.node(NodeId::new(i)))
    .filter_map(|n| {
      let rel = n.path.strip_prefix(&root).unwrap_or(&n.path).trim_start_matches('/').to_string();
      // A file node is named by its (absolute) path: a label, not part of the identity.
      let name = n.name.strip_prefix(&root).map_or(n.name.to_string(), |r| r.trim_start_matches('/').to_string());
      n.external_id.map(|e| (rel, name, e))
    })
    .collect();
  ids.sort();
  ids
}

#[test]
fn the_same_tree_in_two_folders_has_the_same_external_ids() {
  let tmp = std::env::temp_dir().join(format!("vorpal-eid-mount-{}", std::process::id()));
  let here = ids(&tmp.join("here"));
  let there = ids(&tmp.join("somewhere").join("else"));
  let _ = fs::remove_dir_all(&tmp);
  assert!(here.len() >= 7 + 80, "the fixture's definitions are indexed: {here:?}");
  // Same-named definitions (two `new`, two `helper`) stay apart within a tree.
  let distinct: std::collections::HashSet<u128> = here.iter().map(|(_, _, e)| *e).collect();
  assert_eq!(distinct.len(), here.len(), "{here:?}");
  assert_eq!(here, there, "the ids moved with the tree's folder");
}
