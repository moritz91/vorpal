//! Per-workspace index roots (docs/wip/SEMANTIC_ENGINE.md §4.3, milestone 4): a copy of a
//! tree — every mtime new, one file edited — indexed into a root SEEDED from the original
//! tree's index reuses every unchanged file's extraction by CONTENT (no re-parse), lands on
//! exactly the generation a scratch build of the copy produces (bit-reproducible), and
//! leaves the seed's index untouched.

use std::fs;
use std::path::Path;

use vorpal_index::{build_index, seed_index_root};

fn write_tree(src: &Path) {
  for i in 0..40 {
    let path = src.join(format!("m{}/f{i:02}.rs", i % 4));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("pub fn f{i:02}() -> i32 {{\n    helper_{i:02}() + {i}\n}}\n\nfn helper_{i:02}() -> i32 {{\n    {i}\n}}\n")).unwrap();
  }
}

fn copy_tree(from: &Path, to: &Path) {
  for entry in fs::read_dir(from).unwrap().flatten() {
    let dst = to.join(entry.file_name());
    if entry.file_type().unwrap().is_dir() {
      fs::create_dir_all(&dst).unwrap();
      copy_tree(&entry.path(), &dst);
    } else {
      // fs::copy gives the copy a new mtime: exactly a fresh workspace checkout.
      fs::copy(entry.path(), &dst).unwrap();
    }
  }
}

fn snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
  let mut out = Vec::new();
  let mut stack = vec![dir.to_path_buf()];
  while let Some(d) = stack.pop() {
    for entry in fs::read_dir(&d).unwrap().flatten() {
      if entry.file_type().unwrap().is_dir() {
        stack.push(entry.path());
      } else {
        out.push((entry.path().to_string_lossy().into_owned(), fs::read(entry.path()).unwrap()));
      }
    }
  }
  out.sort();
  out
}

#[test]
fn a_seeded_workspace_reuses_by_content_converges_and_leaves_the_seed_alone() {
  let base = std::env::temp_dir().join(format!("vorpal-workspace-seed-{}", std::process::id()));
  let _ = fs::remove_dir_all(&base);
  let (main_src, main_idx) = (base.join("main"), base.join("main-index"));
  write_tree(&main_src);
  build_index(&main_src, &main_idx).unwrap();
  let before = snapshot(&main_idx);

  // The workspace: a copy (new mtimes everywhere) with one real edit.
  std::thread::sleep(std::time::Duration::from_millis(20));
  let ws_src = base.join("ws");
  fs::create_dir_all(&ws_src).unwrap();
  copy_tree(&main_src, &ws_src);
  fs::write(ws_src.join("m0/f00.rs"), "pub fn f00() -> i32 {\n    7\n}\n").unwrap();

  let ws_idx = base.join("ws-index");
  seed_index_root(&main_idx, &ws_idx).unwrap();
  assert!(seed_index_root(&main_idx, &ws_idx).is_err(), "seeding an existing index is refused");
  let report = build_index(&ws_src, &ws_idx).unwrap();
  assert_eq!(report.indexed, 1, "only the edited file is parsed");
  assert_eq!(report.skipped, 39, "every unchanged file is reused by content");

  let scratch_idx = base.join("scratch-index");
  build_index(&ws_src, &scratch_idx).unwrap();
  assert_eq!(
    fs::read_to_string(ws_idx.join("CURRENT")).unwrap(),
    fs::read_to_string(scratch_idx.join("CURRENT")).unwrap(),
    "the seeded build converges to the scratch build's generation"
  );
  assert_eq!(snapshot(&main_idx), before, "the seed's index is never changed through the workspace");
  let _ = fs::remove_dir_all(&base);
}
