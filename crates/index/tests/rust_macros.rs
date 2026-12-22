//! Calls inside the arguments of Rust's expression macros (`assert_eq!(f(x), 1)`) are calls:
//! the grammar gives a macro's arguments as unparsed tokens, so they are parsed again as
//! expressions, at their places in the file.

use std::fs;

use vorpal_index::build_index;
use vorpal_index::tests_for::tests_for;
use vorpal_kg::{EdgeType, EvidenceOutcome, Kg, NodeId};

const LIB: &str = "pub fn test_counts(lines: &[&str]) -> u32 { lines.len() as u32 }\npub fn helper() -> u32 { 1 }\npub fn render() -> String { String::new() }\npub enum Kind { Big(u32), Small }\npub fn classify(n: u32) -> Kind { if n > 0 { Kind::Big(n) } else { Kind::Small } }\n\n#[cfg(test)]\nmod tests {\n    use super::test_counts;\n\n    #[test]\n    fn counts() {\n        assert_eq!(test_counts(&[\"a\"]), 1);\n        assert!(helper() > 0, \"helper was {}\", render());\n        let v = vec![helper(); 3];\n        assert_eq!(format!(\"{}\", render()), String::new(), \"{:?}\", v);\n        assert!(matches!(classify(1), Kind::Big(_) if helper() > 0));\n    }\n}\n";

#[test]
fn calls_in_expression_macro_arguments_bind_at_their_places() {
  let base = std::env::temp_dir().join(format!("vorpal-rust-macros-{}", std::process::id()));
  let _ = fs::remove_dir_all(&base);
  let (src, out) = (base.join("src"), base.join("index"));
  fs::create_dir_all(src.join("src")).unwrap();
  fs::write(src.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n").unwrap();
  fs::write(src.join("src/lib.rs"), LIB).unwrap();
  build_index(&src, &out).unwrap();
  let kg = Kg::load(&vorpal_kg::resolve_index_dir(&out)).unwrap();
  // Every bound call from `counts`, with the text at its recorded span.
  let mut found = Vec::new();
  for id in 0..kg.node_count() as u64 {
    for row in kg.evidence_from(NodeId::new(id)) {
      if row.outcome != EvidenceOutcome::Edge || EdgeType(row.etype).base() != EdgeType::CALLS {
        continue;
      }
      let (from, to) = (kg.node(NodeId::new(row.from.into())).unwrap(), kg.node(NodeId::new(row.to.into())).unwrap());
      if from.name == "counts" {
        found.push((to.name.to_string(), LIB[row.span_start as usize..row.span_end as usize].to_string()));
      }
    }
  }
  found.sort();
  found.dedup();
  for want in [
    ("test_counts", "test_counts(&[\"a\"])"),
    ("helper", "helper()"),
    ("render", "render()"),
    ("classify", "classify(1)"),
  ] {
    assert!(found.contains(&(want.0.to_string(), want.1.to_string())), "missing {want:?} in {found:?}");
  }
  assert!(found.iter().all(|(name, _)| !name.starts_with("__")), "{found:?}");
  // `matches!`'s pattern is a pattern: its variant is no call.
  assert!(found.iter().all(|(name, _)| name != "Big"), "{found:?}");
  // The test now reaches what it asserts on.
  let target = (0..kg.node_count() as u64).map(NodeId::new).find(|&n| kg.node(n).is_some_and(|v| v.name == "test_counts")).unwrap();
  let tests: Vec<String> = tests_for(&kg, target, 3, 10).iter().map(|h| kg.node(NodeId::new(h.test)).unwrap().name.to_string()).collect();
  assert_eq!(tests, vec!["counts".to_string()]);
  let _ = fs::remove_dir_all(&base);
}

const USER: &str = "macro_rules! check { ($e:expr) => { assert!($e) }; }\nmacro_rules! route { ($($t:tt)*) => {}; }\npub fn helper() -> bool { true }\npub fn render() -> String { String::new() }\npub fn any(_: bool) -> bool { true }\npub fn handler() {}\npub fn quoted() {}\n\npub fn run() {\n    check!(helper());\n    log::info!(\"{}\", render());\n    let _ = cfg!(any(unix));\n    let _ = stringify!(quoted());\n    route!(GET / => handler());\n}\n";

#[test]
fn calls_in_other_macros_bind_when_their_arguments_are_expressions() {
  let base = std::env::temp_dir().join(format!("vorpal-rust-user-macros-{}", std::process::id()));
  let _ = fs::remove_dir_all(&base);
  let (src, out) = (base.join("src"), base.join("index"));
  fs::create_dir_all(src.join("src")).unwrap();
  fs::write(src.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n").unwrap();
  fs::write(src.join("src/lib.rs"), USER).unwrap();
  build_index(&src, &out).unwrap();
  let kg = Kg::load(&vorpal_kg::resolve_index_dir(&out)).unwrap();
  let mut found = Vec::new();
  for id in 0..kg.node_count() as u64 {
    for row in kg.evidence_from(NodeId::new(id)) {
      if row.outcome != EvidenceOutcome::Edge || EdgeType(row.etype).base() != EdgeType::CALLS {
        continue;
      }
      let (from, to) = (kg.node(NodeId::new(row.from.into())).unwrap(), kg.node(NodeId::new(row.to.into())).unwrap());
      if from.name == "run" {
        found.push((to.name.to_string(), USER[row.span_start as usize..row.span_end as usize].to_string()));
      }
    }
  }
  found.sort();
  found.dedup();
  // A user macro's and a crate's macro's expression arguments call.
  for want in [("helper", "helper()"), ("render", "render()")] {
    assert!(found.contains(&(want.0.to_string(), want.1.to_string())), "missing {want:?} in {found:?}");
  }
  // A `cfg` predicate and `stringify!` evaluate nothing; a macro's own syntax stays unparsed.
  for name in ["any", "quoted", "handler"] {
    assert!(found.iter().all(|(n, _)| n != name), "{name}: {found:?}");
  }
  let _ = fs::remove_dir_all(&base);
}
