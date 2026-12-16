//! The revision contracts of docs/wip/SEMANTIC_ENGINE.md §5: an answer names the revision
//! its generation was built from or says nothing; a pin refuses, it never substitutes;
//! concurrent workspaces never see each other's uncommitted code; a superseded definition
//! is never returned as current, warm tiers or not.

use std::fs;
use std::path::{Path, PathBuf};

use vorpal_index::source::{SourcePin, SourceRecord, sources_of};
use vorpal_index::{
  CacheMode, SearchFilter, WarmOptions, build_index, build_index_from, context_pack_pinned, search_report_pinned,
  seed_index_root, warm_ann_with,
};

fn scratch(tag: &str) -> PathBuf {
  let base = std::env::temp_dir().join(format!("vorpal-revision-{tag}-{}", std::process::id()));
  let _ = fs::remove_dir_all(&base);
  fs::create_dir_all(&base).unwrap();
  base
}

fn write_tree(src: &Path) {
  fs::create_dir_all(src).unwrap();
  for i in 0..24 {
    fs::write(src.join(format!("f{i:02}.rs")), format!("/// Common filler number {i}.\npub fn filler_{i:02}() -> i32 {{\n    {i}\n}}\n")).unwrap();
  }
}

fn at(revision: &str, workspace: Option<&str>, dirty: bool) -> SourceRecord {
  SourceRecord { revision: revision.into(), workspace: workspace.map(str::to_string), dirty }
}

fn index(src: &Path, out: &Path, source: &SourceRecord) -> String {
  build_index_from(src, out, CacheMode::default(), Default::default(), &Default::default(), source).unwrap().generation
}

fn warm(out: &Path) {
  warm_ann_with(out, WarmOptions { dense_budget_secs: None, text_index: true }).unwrap();
}

fn pin_revision(revision: &str) -> SourcePin {
  SourcePin { revision: Some(revision.into()), ..Default::default() }
}

fn names(out: &Path, query: &str) -> Vec<String> {
  let (_, report) = search_report_pinned(out, query, 50, &SearchFilter::default(), &SourcePin::default()).unwrap();
  report.hits.into_iter().map(|hit| hit.node.name).collect()
}

#[test]
fn labels_follow_the_generation_and_pins_refuse() {
  let base = scratch("pin");
  let (src, out) = (base.join("src"), base.join("index"));
  write_tree(&src);
  let filter = SearchFilter::default();
  let ask = |pin: &SourcePin| context_pack_pinned(&out, "common filler", 1000, &filter, pin);

  let first = index(&src, &out, &at("r1", None, false));
  let pack = ask(&pin_revision("r1")).unwrap();
  assert_eq!((pack.generation.as_str(), pack.source), (first.as_str(), Some(at("r1", None, false))));
  let refused = ask(&pin_revision("r2")).unwrap_err().to_string();
  assert!(refused.contains("r2 was required") && refused.contains("r1"), "{refused}");
  ask(&SourcePin { generation: Some(first.clone()), revision: None }).unwrap();

  // The same tree reached by another revision (a revert): one generation, both names hold.
  assert_eq!(index(&src, &out, &at("r3", None, false)), first);
  ask(&pin_revision("r1")).unwrap();
  ask(&pin_revision("r3")).unwrap();

  // Uncommitted changes on r3 are not r3.
  fs::write(src.join("f00.rs"), "pub fn edited_definition() -> i32 {\n    0\n}\n").unwrap();
  let second = index(&src, &out, &at("r3", Some("agent-1"), true));
  assert_ne!(second, first);
  let refused = ask(&pin_revision("r3")).unwrap_err().to_string();
  assert!(refused.contains("uncommitted changes"), "{refused}");
  ask(&SourcePin { generation: Some(first), revision: None }).unwrap_err();

  // A rebuild nobody labelled answers "unknown", not the previous label.
  fs::write(src.join("f01.rs"), "pub fn edited_again() -> i32 {\n    1\n}\n").unwrap();
  let third = build_index(&src, &out).unwrap().generation;
  assert!(sources_of(&out, &third).is_empty());
  assert_eq!(ask(&SourcePin::default()).unwrap().source, None);
  let refused = ask(&pin_revision("r3")).unwrap_err().to_string();
  assert!(refused.contains("an unrecorded revision"), "{refused}");
  let _ = fs::remove_dir_all(&base);
}

#[test]
fn concurrent_workspaces_never_see_each_other() {
  let base = scratch("isolation");
  let (main_src, main_out) = (base.join("main"), base.join("main-index"));
  write_tree(&main_src);
  index(&main_src, &main_out, &at("r1", None, false));
  warm(&main_out);

  const AGENTS: usize = 6;
  std::thread::scope(|scope| {
    for agent in 0..AGENTS {
      let (base, main_out) = (&base, &main_out);
      scope.spawn(move || {
        let (src, out) = (base.join(format!("ws{agent}")), base.join(format!("ws{agent}-index")));
        write_tree(&src);
        seed_index_root(main_out, &out).unwrap();
        for round in 0..4 {
          // Same words in every workspace, so only isolation keeps the others out.
          fs::write(
            src.join("secret.rs"),
            format!("/// Uncommitted secret sauce.\npub fn secret_sauce_agent{agent}_round{round}() -> i32 {{\n    {round}\n}}\n"),
          )
          .unwrap();
          index(&src, &out, &at("r1", Some(&format!("ws{agent}")), true));
          warm(&out);
          let mine = format!("secret_sauce_agent{agent}_round{round}");
          let found: Vec<String> =
            names(&out, "uncommitted secret sauce").into_iter().filter(|n| n.starts_with("secret_sauce")).collect();
          assert_eq!(found, std::slice::from_ref(&mine), "search in workspace {agent}, round {round}");
          let pack =
            context_pack_pinned(&out, "uncommitted secret sauce", 4000, &SearchFilter::default(), &SourcePin::default()).unwrap();
          assert_eq!(pack.source.unwrap().workspace.as_deref(), Some(format!("ws{agent}").as_str()));
          let packed: Vec<&str> =
            pack.items.iter().map(|i| i.node.name.as_str()).filter(|n| n.starts_with("secret_sauce")).collect();
          assert_eq!(packed, [mine.as_str()], "context in workspace {agent}, round {round}");
        }
      });
    }
  });
  assert!(names(&main_out, "uncommitted secret sauce").iter().all(|n| !n.starts_with("secret_sauce")), "main stays clean");
  let _ = fs::remove_dir_all(&base);
}

#[test]
fn deleted_and_renamed_definitions_are_never_current() {
  let base = scratch("superseded");
  let (src, out) = (base.join("src"), base.join("index"));
  write_tree(&src);
  fs::write(src.join("a.rs"), "/// Drains the torn journal tail.\npub fn drain_torn_tail() -> i32 {\n    1\n}\n").unwrap();
  fs::write(src.join("b.rs"), "/// Seals the torn journal tail.\npub fn seal_torn_tail() -> i32 {\n    2\n}\n").unwrap();
  build_index(&src, &out).unwrap();
  warm(&out);
  let before = names(&out, "torn journal tail");
  assert!(before.iter().any(|n| n == "drain_torn_tail") && before.iter().any(|n| n == "seal_torn_tail"), "{before:?}");

  fs::remove_file(src.join("a.rs")).unwrap(); // deleted
  fs::remove_file(src.join("b.rs")).unwrap(); // moved to another file and renamed
  fs::write(src.join("c.rs"), "/// Seals the torn journal tail.\npub fn close_torn_tail() -> i32 {\n    2\n}\n").unwrap();
  build_index(&src, &out).unwrap();
  // Before the tiers are warm again (the prior generation's are carried) and after.
  for phase in ["cold", "warm"] {
    let now = names(&out, "torn journal tail");
    assert!(now.iter().any(|n| n == "close_torn_tail"), "{phase}: {now:?}");
    assert!(!now.iter().any(|n| n == "drain_torn_tail" || n == "seal_torn_tail"), "{phase}: {now:?}");
    warm(&out);
  }
  let _ = fs::remove_dir_all(&base);
}
