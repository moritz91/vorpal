//! A file git tracks is indexed though a `.gitignore` pattern matches it (git ignores only
//! untracked files); an untracked ignored file stays out. Needs `git` on the PATH.

use std::fs;
use std::process::Command;

use vorpal_index::build_index;
use vorpal_kg::{Kg, NodeId};

#[test]
fn a_tracked_file_a_pattern_matches_is_indexed() {
  let base = std::env::temp_dir().join(format!("vorpal-tracked-ignored-{}", std::process::id()));
  let _ = fs::remove_dir_all(&base);
  let (src, out) = (base.join("src"), base.join("index"));
  fs::create_dir_all(src.join("pkg")).unwrap();
  fs::write(src.join(".gitignore"), "kept.js\nloose.js\n").unwrap();
  fs::write(src.join("pkg/.gitignore"), "**/package.json\n").unwrap();
  fs::write(src.join("main.js"), "export function plain() {}\n").unwrap();
  fs::write(src.join("kept.js"), "export function trackedAnyway() {}\n").unwrap();
  fs::write(src.join("loose.js"), "export function untrackedIgnored() {}\n").unwrap();
  fs::write(src.join("pkg/package.json"), "{\"name\": \"pkg\", \"main\": \"index.js\"}\n").unwrap();
  let git = |args: &[&str]| Command::new("git").args(args).current_dir(&src).output();
  match git(&["init", "-q"]) {
    Ok(o) if o.status.success() => {}
    _ => {
      eprintln!("skipped: no git");
      return;
    }
  }
  assert!(git(&["add", "-f", "main.js", "kept.js", "pkg/package.json", ".gitignore"]).unwrap().status.success());
  build_index(&src, &out).unwrap();
  let kg = Kg::load(&vorpal_kg::resolve_index_dir(&out)).unwrap();
  let names: Vec<String> = (0..kg.node_count() as u64).filter_map(|n| kg.node(NodeId::new(n)).map(|v| v.name.to_string())).collect();
  let paths: Vec<String> = (0..kg.node_count() as u64).filter_map(|n| kg.node(NodeId::new(n)).map(|v| v.path.to_string())).collect();
  assert!(names.iter().any(|n| n == "plain"), "{names:?}");
  assert!(names.iter().any(|n| n == "trackedAnyway"), "tracked, so indexed: {names:?}");
  assert!(!names.iter().any(|n| n == "untrackedIgnored"), "untracked and ignored: {names:?}");
  assert!(paths.iter().any(|p| p.ends_with("package.json")), "the tracked manifest is read: {paths:?}");
  let _ = fs::remove_dir_all(&base);
}
