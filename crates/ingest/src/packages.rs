//! A `package.json`'s entry points as reference facts, so a JavaScript or TypeScript import of a
//! package by its own name (`import * as z from "zod/v4"`, `from 'preact'`) can reach the
//! package's source in the same tree (docs/CALL_EVIDENCE.md, "A package's own name").
//!
//! Each fact is an import reference from the manifest's file: `name` the package name, `qualifier`
//! [`vorpal_resolve::PACKAGE_FACT`] + the subpath (`.`, `./v4`, `./*`), `alias` one target as
//! written (relative to the manifest). A subpath's targets come in priority order: every target of
//! its `exports` entry in the order written (conditions included), then for `.` the `source`,
//! `module`, `main` and `types` fields. Without `exports`, `./*` stands for the package's own files.
//! The resolver takes the first target that is a file of the tree; built output (`dist/`) usually
//! isn't, so the source a project's tests and bundler alias to is what remains.

use std::borrow::Cow;

use crate::product::RefParts;

/// JSON as written: objects keep their keys' order, which `exports` conditions depend on (the
/// workspace's `serde_json::Map` may sort them, depending on which crates the build includes).
enum Json {
  Str(String),
  List(Vec<Json>),
  Object(Vec<(String, Json)>),
  Other,
}

impl<'de> serde::Deserialize<'de> for Json {
  fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Json, D::Error> {
    struct Visit;
    impl<'de> serde::de::Visitor<'de> for Visit {
      type Value = Json;
      fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JSON")
      }
      fn visit_str<E>(self, v: &str) -> Result<Json, E> {
        Ok(Json::Str(v.to_string()))
      }
      fn visit_bool<E>(self, _: bool) -> Result<Json, E> {
        Ok(Json::Other)
      }
      fn visit_i64<E>(self, _: i64) -> Result<Json, E> {
        Ok(Json::Other)
      }
      fn visit_u64<E>(self, _: u64) -> Result<Json, E> {
        Ok(Json::Other)
      }
      fn visit_f64<E>(self, _: f64) -> Result<Json, E> {
        Ok(Json::Other)
      }
      fn visit_unit<E>(self) -> Result<Json, E> {
        Ok(Json::Other)
      }
      fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Json, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
          items.push(item);
        }
        Ok(Json::List(items))
      }
      fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Json, A::Error> {
        let mut entries = Vec::new();
        while let Some((key, value)) = map.next_entry::<String, Json>()? {
          entries.push((key, value));
        }
        Ok(Json::Object(entries))
      }
    }
    deserializer.deserialize_any(Visit)
  }
}

impl Json {
  fn get(&self, key: &str) -> Option<&Json> {
    match self {
      Json::Object(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
      _ => None,
    }
  }

  fn as_str(&self) -> Option<&str> {
    match self {
      Json::Str(s) => Some(s),
      _ => None,
    }
  }
}

/// Whether `path` is a package manifest whose entry points are captured (not one installed under
/// `node_modules`).
pub(crate) fn is_package_manifest(path: &str) -> bool {
  let mut parts = path.rsplit(['/', '\\']);
  parts.next() == Some("package.json") && !parts.any(|part| part == "node_modules")
}

/// `(subpath, target)` pairs of a manifest, in priority order; empty without a `name`.
pub(crate) fn entry_points(source: &str) -> (String, Vec<(String, String)>) {
  let Ok(manifest) = serde_json::from_str::<Json>(source) else { return (String::new(), Vec::new()) };
  let Some(name) = manifest.get("name").and_then(Json::as_str).filter(|n| !n.is_empty()) else {
    return (String::new(), Vec::new());
  };
  let mut out = Vec::new();
  let targets = |subpath: &str, value: &Json, out: &mut Vec<(String, String)>| {
    let mut found = Vec::new();
    flatten(value, &mut found);
    out.extend(found.into_iter().map(|t| (subpath.to_string(), t)));
  };
  match manifest.get("exports") {
    Some(Json::Object(map)) if map.iter().any(|(k, _)| k.starts_with('.')) => {
      for (subpath, value) in map {
        if subpath.starts_with('.') {
          targets(subpath, value, &mut out);
        }
      }
    }
    Some(value @ (Json::Str(_) | Json::Object(_) | Json::List(_))) => targets(".", value, &mut out),
    _ => out.push(("./*".to_string(), "./*".to_string())),
  }
  for field in ["source", "module", "main", "types", "typings"] {
    if let Some(target) = manifest.get(field).and_then(Json::as_str) {
      out.push((".".to_string(), target.to_string()));
    }
  }
  (name.to_string(), out)
}

/// Every string target under an `exports` value, in the order written.
fn flatten(value: &Json, out: &mut Vec<String>) {
  match value {
    Json::Str(target) => out.push(target.clone()),
    Json::List(items) => items.iter().for_each(|item| flatten(item, out)),
    Json::Object(conditions) => conditions.iter().for_each(|(_, item)| flatten(item, out)),
    Json::Other => {}
  }
}

/// Whether `path` is a Cargo manifest (`Cargo.toml`), whose library crate's name and root are
/// captured.
pub(crate) fn is_cargo_manifest(path: &str) -> bool {
  path.rsplit(['/', '\\']).next() == Some("Cargo.toml")
}

/// `(crate name as code spells it, root file as written)` of a manifest's library: `[lib] name`
/// or `[package] name` with `-` as `_`, and `[lib] path` or `src/lib.rs`. `None` without a
/// `[package]` (a workspace's own manifest). Read line by line: `[section]` headers and
/// `key = "value"` lines, which is how manifests write these keys.
pub(crate) fn crate_root(source: &str) -> Option<(String, String)> {
  let (mut section, mut package, mut lib_name, mut lib_path) = (String::new(), None, None, None);
  for line in source.lines() {
    let line = line.trim();
    if let Some(header) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
      section = header.trim().to_string();
      continue;
    }
    let Some((key, value)) = line.split_once('=') else { continue };
    let value = value.trim();
    let Some(value) = value.strip_prefix('"').and_then(|v| v.split('"').next()) else { continue };
    match (section.as_str(), key.trim()) {
      ("package", "name") => package = Some(value.to_string()),
      ("lib", "name") => lib_name = Some(value.to_string()),
      ("lib", "path") => lib_path = Some(value.to_string()),
      _ => {}
    }
  }
  let name = lib_name.or(package)?.replace('-', "_");
  Some((name, lib_path.unwrap_or_else(|| "src/lib.rs".to_string())))
}

/// A Cargo manifest's library crate as one product reference from the file itself (entity 0):
/// `name` the crate, qualifier [`vorpal_resolve::CRATE_FACT`], `alias` its root as written.
pub(crate) fn crate_refs(source: &str) -> Vec<RefParts<'static>> {
  crate_root(source)
    .map(|(name, root)| RefParts {
      from_entity_index: 0,
      name: Cow::Owned(name),
      kind: crate::product::refkind_tag(vorpal_resolve::RefKind::Import),
      start: 0,
      end: 0,
      qualifier: Some(Cow::Borrowed(vorpal_resolve::CRATE_FACT)),
      form: crate::product::refform_tag(vorpal_resolve::RefForm::Bare),
      alias: Some(Cow::Owned(root)),
      receiver: None,
      receiver_type: None,
      receiver_type_origin: 0xFF,
      call_shape: 0,
      args: Vec::new(),
    })
    .into_iter()
    .collect()
}

/// The manifest's entry points as product references from the file itself (entity 0).
pub(crate) fn package_refs(source: &str) -> Vec<RefParts<'static>> {
  let (name, entries) = entry_points(source);
  entries
    .into_iter()
    .map(|(subpath, target)| RefParts {
      from_entity_index: 0,
      name: Cow::Owned(name.clone()),
      kind: crate::product::refkind_tag(vorpal_resolve::RefKind::Import),
      start: 0,
      end: 0,
      qualifier: Some(Cow::Owned(format!("{}{subpath}", vorpal_resolve::PACKAGE_FACT))),
      form: crate::product::refform_tag(vorpal_resolve::RefForm::Bare),
      alias: Some(Cow::Owned(target)),
      receiver: None,
      receiver_type: None,
      receiver_type_origin: 0xFF,
      call_shape: 0,
      args: Vec::new(),
    })
    .collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn exports_conditions_come_in_written_order_then_the_entry_fields() {
    let (name, entries) = entry_points(
      r#"{"name": "zod", "source": "src/index.ts",
          "exports": {".": {"@zod/source": "./src/index.ts", "types": "./index.d.cts", "import": "./index.js"},
                      "./v4": {"@zod/source": "./src/v4/index.ts", "import": "./v4/index.js"},
                      "./package.json": "./package.json"}}"#,
    );
    assert_eq!(name, "zod");
    let pairs: Vec<(&str, &str)> = entries.iter().map(|(s, t)| (s.as_str(), t.as_str())).collect();
    assert_eq!(pairs, vec![
      (".", "./src/index.ts"), (".", "./index.d.cts"), (".", "./index.js"),
      ("./v4", "./src/v4/index.ts"), ("./v4", "./v4/index.js"),
      ("./package.json", "./package.json"),
      (".", "src/index.ts"),
    ]);
  }

  #[test]
  fn a_cargo_manifest_names_its_library_crate_and_root() {
    assert_eq!(crate_root("[package]\nname = \"vorpal-index\"\nversion = \"0.1.0\"\n[dependencies]\nname = \"x\"\n"), Some(("vorpal_index".to_string(), "src/lib.rs".to_string())));
    assert_eq!(crate_root("[package]\nname = \"vorpal\"\n\n[lib]\nname = \"vorpal_cli\"\npath = \"src/lib.rs\"\n"), Some(("vorpal_cli".to_string(), "src/lib.rs".to_string())));
    assert_eq!(crate_root("[workspace]\nmembers = [\"crates/*\"]\n"), None);
    assert!(is_cargo_manifest("crates/kg/Cargo.toml") && !is_cargo_manifest("crates/kg/Cargo.lock"));
  }

  #[test]
  fn a_manifest_without_exports_opens_its_own_files_and_one_without_a_name_says_nothing() {
    let (_, entries) = entry_points(r#"{"name": "preact-hooks", "main": "dist/hooks.mjs", "source": "src/index.js"}"#);
    assert_eq!(entries[0], ("./*".to_string(), "./*".to_string()));
    assert_eq!(entries[1], (".".to_string(), "src/index.js".to_string()));
    assert!(entry_points(r#"{"private": true}"#).1.is_empty());
    assert!(entry_points("not json").1.is_empty());
    assert!(is_package_manifest("a/b/package.json") && !is_package_manifest("a/node_modules/x/package.json"));
    assert!(!is_package_manifest("a/package.json.bak"));
  }
}
