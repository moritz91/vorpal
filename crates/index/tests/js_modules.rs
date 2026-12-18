//! JavaScript and TypeScript calls bind through the module statements that name their target:
//! `import`, `export … from` and `export *`, whole-module imports, and default exports.

use std::fs;

use vorpal_index::build_index;
use vorpal_kg::{EdgeType, EvidenceOutcome, Kg, NodeId};

/// Every bound call as `(calling file, called name, its file, resolver reason)`.
fn calls(tag: &str, files: &[(&str, &str)]) -> Vec<(String, String, String, String)> {
  let base = std::env::temp_dir().join(format!("vorpal-js-modules-{}-{tag}", std::process::id()));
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

fn bound(from: &str, name: &str, file: &str) -> (String, String, String, String) {
  (from.into(), name.into(), file.into(), "import-bound".into())
}

#[test]
fn each_import_form_binds_its_calls_to_the_named_file() {
  let got = calls("forms", &[
    ("lib/util.js", "export function helper() {}\nexport const arrow = () => 1\nfunction inner() {}\nexport { inner as renamed };\nexport default function main() {}\n"),
    ("lib/index.ts", "export { helper } from './util.js';\nexport * from './more';\nexport * as U from './util';\n"),
    ("lib/more.ts", "export function extra(): void {}\nfunction hidden(): void {}\n"),
    ("other.js", "export function helper() {}\nexport function extra() {}\nexport function hidden() {}\n"),
    ("app.js", "import main, { helper, arrow as a2, renamed } from './lib/util.js';\nimport * as M from './lib/util';\nexport function run() { helper(); a2(); renamed(); main(); M.helper(); }\n"),
    ("barrel.ts", "import { helper, extra, U } from './lib';\nexport function viaBarrel(): void { helper(); extra(); U.arrow(); }\n"),
  ]);
  for want in [
    bound("app.js", "helper", "lib/util.js"),
    bound("app.js", "arrow", "lib/util.js"),
    bound("app.js", "inner", "lib/util.js"),
    bound("app.js", "main", "lib/util.js"),
    bound("barrel.ts", "helper", "lib/util.js"),
    bound("barrel.ts", "extra", "lib/more.ts"),
    bound("barrel.ts", "arrow", "lib/util.js"),
  ] {
    assert!(got.contains(&want), "missing {want:?} in {got:#?}");
  }
  assert!(!got.iter().any(|c| c.2 == "other.js"), "a namesake elsewhere is never the target: {got:#?}");
}

#[test]
fn what_a_module_does_not_export_stays_unbound() {
  let got = calls("exports", &[
    ("a.ts", "export * from './b';\nexport * from './c';\n"),
    ("b.ts", "export const both = () => 1;\nfunction hidden() {}\n"),
    ("c.ts", "export function both() {}\nexport function hidden() {}\n"),
    ("use.ts", "import { both, hidden } from './a';\nexport function go() { both(); hidden(); }\n"),
  ]);
  assert!(!got.iter().any(|c| c.1 == "both" && c.3 == "import-bound"), "two modules give `both`: no answer, {got:#?}");
  assert!(got.contains(&bound("use.ts", "hidden", "c.ts")), "only c.ts exports `hidden`: {got:#?}");
}

#[test]
fn a_method_of_the_file_does_not_hide_an_import_and_a_value_wins_over_its_type() {
  let got = calls("shadow", &[
    ("runtime.js", "export function get(s) { return s; }\n"),
    ("map.js", "import { get } from './runtime.js';\nexport class Box {\n  get(k) { return get(k); }\n}\n"),
    ("core.ts", "export interface make { x: number }\nexport function make(): void {}\n"),
    ("use.ts", "import * as core from './core';\nexport function go() { core.make(); }\n"),
  ]);
  assert!(got.contains(&bound("map.js", "get", "runtime.js")), "{got:#?}");
  assert!(got.contains(&bound("use.ts", "make", "core.ts")), "{got:#?}");
}
