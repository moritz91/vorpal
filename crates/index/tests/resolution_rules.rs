//! An index linked by other resolution rules is linked again, though no file changed.

use std::fs;

use vorpal_index::build_index;
use vorpal_ingest::Manifest;

#[test]
fn an_index_of_other_rules_is_linked_again_from_its_extractions() {
  let base = std::env::temp_dir().join(format!("vorpal-resolution-rules-{}", std::process::id()));
  let _ = fs::remove_dir_all(&base);
  let (src, out) = (base.join("src"), base.join("index"));
  fs::create_dir_all(&src).unwrap();
  fs::write(src.join("a.rs"), "pub struct Log;\nimpl Log {\n    pub fn len(&self) -> usize { 0 }\n}\n").unwrap();
  fs::write(src.join("b.rs"), "pub fn count(rows: &[u8]) -> usize { rows.len() }\n").unwrap();
  build_index(&src, &out).unwrap();
  assert!(build_index(&src, &out).unwrap().reused, "the same rules: nothing to do");

  // As a program with other rules would have left it: another manifest, so another generation.
  let generation = fs::read_to_string(out.join("CURRENT")).unwrap();
  let theirs = out.join("gen/00000000000000000000000000000000");
  fs::rename(out.join(generation.trim()), &theirs).unwrap();
  fs::write(out.join("CURRENT"), "gen/00000000000000000000000000000000\n").unwrap();
  let mut manifest = Manifest::load(&theirs.join("manifest.bin")).unwrap();
  manifest.set_grammar_stamp(manifest.grammar_stamp() ^ 1);
  manifest.save(&theirs.join("manifest.bin")).unwrap();
  let again = build_index(&src, &out).unwrap();
  assert!(!again.reused, "linked again");
  assert_eq!(again.indexed, 0, "from the cached extractions");
  assert_eq!(format!("gen/{}", again.generation), generation.trim(), "to what these rules make of it");
  assert!(build_index(&src, &out).unwrap().reused);
  let _ = fs::remove_dir_all(&base);
}
