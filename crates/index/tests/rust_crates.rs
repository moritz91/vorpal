//! Rust calls written with a crate's name (`demo_lib::mid()`) bind to what the crate's root file
//! defines or re-exports under the name; the crate's name and root come from its `Cargo.toml`.

use std::fs;

use vorpal_index::build_index;
use vorpal_kg::{EdgeType, EvidenceOutcome, Kg, NodeId};

/// Every bound call as `(calling file, called name, its file, resolver reason)`.
fn calls(tag: &str, files: &[(&str, &str)]) -> Vec<(String, String, String, String)> {
  let base = std::env::temp_dir().join(format!("vorpal-rust-crates-{}-{tag}", std::process::id()));
  let _ = fs::remove_dir_all(&base);
  let (src, out) = (base.join("src"), base.join("index"));
  for (path, text) in files {
    let file = src.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, text).unwrap();
  }
  build_index(&src, &out).unwrap();
  let kg = Kg::load(&vorpal_kg::resolve_index_dir(&out)).unwrap();
  let root = src.canonicalize().unwrap().to_string_lossy().into_owned();
  let rel = |p: &str| p.strip_prefix(&root).unwrap_or(p).trim_start_matches('/').to_string();
  let mut found = Vec::new();
  for id in 0..kg.node_count() as u64 {
    for row in kg.evidence_from(NodeId::new(id)) {
      if row.outcome != EvidenceOutcome::Edge || EdgeType(row.etype).base() != EdgeType::CALLS {
        continue;
      }
      let to = kg.node(NodeId::new(row.to.into())).unwrap();
      let from = kg.evidence_paths(&row).first().map(|p| rel(p)).unwrap_or_default();
      found.push((from, to.name.to_string(), rel(to.path), vorpal_ingest::ResolveReason::from_tag(row.reason).label().to_string()));
    }
  }
  let _ = fs::remove_dir_all(&base);
  found.sort();
  found.dedup();
  found
}

fn row(from: &str, name: &str, file: &str, reason: &str) -> (String, String, String, String) {
  (from.into(), name.into(), file.into(), reason.into())
}

#[test]
fn a_call_through_a_crates_name_binds_in_the_crates_root() {
  let got = calls("root", &[
    ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n"),
    ("crates/demo/Cargo.toml", "[package]\nname = \"demo-lib\"\nversion = \"0.1.0\"\n"),
    ("crates/demo/src/lib.rs", "mod inner;\npub use inner::helper;\n\npub fn mid() {}\n"),
    ("crates/demo/src/inner.rs", "pub fn helper() {}\npub fn hidden() {}\n"),
    ("crates/demo/tests/it.rs", "#[test]\nfn integration() { demo_lib::mid(); demo_lib::helper(); }\n"),
    ("crates/app/Cargo.toml", "[package]\nname = \"app\"\nversion = \"0.1.0\"\n"),
    ("crates/app/src/main.rs", "fn main() { demo_lib::mid(); demo_lib::helper(); }\n"),
    // Another crate's function of the same name is not what `demo_lib::mid` means.
    ("crates/other/Cargo.toml", "[package]\nname = \"other\"\nversion = \"0.1.0\"\n"),
    ("crates/other/src/lib.rs", "pub fn mid() {}\npub fn helper() {}\n"),
  ]);
  for want in [
    row("crates/demo/tests/it.rs", "mid", "crates/demo/src/lib.rs", "qualifier-match"),
    row("crates/demo/tests/it.rs", "helper", "crates/demo/src/inner.rs", "qualifier-match"),
    row("crates/app/src/main.rs", "mid", "crates/demo/src/lib.rs", "qualifier-match"),
    row("crates/app/src/main.rs", "helper", "crates/demo/src/inner.rs", "qualifier-match"),
  ] {
    assert!(got.contains(&want), "missing {want:?} in {got:?}");
  }
  assert!(got.iter().all(|r| r.2 != "crates/other/src/lib.rs"), "{got:?}");
}

/// Grouped `use` lists bind each name, as single ones do: a crate's grouped `pub use` re-export,
/// a nested group, an alias in a group, and a bare call of a name imported in a group.
#[test]
fn grouped_use_lists_bind_each_name() {
  let got = calls("grouped", &[
    ("crates/kg/Cargo.toml", "[package]\nname = \"vk\"\nversion = \"0.1.0\"\n"),
    ("crates/kg/src/lib.rs", "mod kg;\nmod store;\npub use kg::{\n  Kg, resolve_index_dir,\n};\npub use store::{load as load_store, nested::{deep}};\n"),
    ("crates/kg/src/kg.rs", "pub struct Kg;\npub fn resolve_index_dir() {}\n"),
    ("crates/kg/src/store.rs", "pub fn load() {}\npub mod nested { pub fn deep() {} }\n"),
    ("crates/cli/Cargo.toml", "[package]\nname = \"cli\"\nversion = \"0.1.0\"\n"),
    // A module of the same name in another crate is not the one re-exported.
    ("crates/cli/src/kg.rs", "pub fn run() { vk::resolve_index_dir(); }\n"),
    ("crates/cli/src/main.rs", "mod kg;\nuse vk::{load_store, deep};\nfn main() { vk::resolve_index_dir(); load_store(); deep(); }\n"),
  ]);
  for want in [
    row("crates/cli/src/main.rs", "resolve_index_dir", "crates/kg/src/kg.rs", "qualifier-match"),
    row("crates/cli/src/kg.rs", "resolve_index_dir", "crates/kg/src/kg.rs", "qualifier-match"),
    row("crates/cli/src/main.rs", "load", "crates/kg/src/store.rs", "import-bound"),
    row("crates/cli/src/main.rs", "deep", "crates/kg/src/store.rs", "import-bound"),
  ] {
    assert!(got.contains(&want), "missing {want:?} in {got:?}");
  }
}
