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
      // A method shows as such: `method walk` beside a function `walk`.
      let name = if format!("{:?}", to.kind) == "Method" { format!("method {}", to.name) } else { to.name.to_string() };
      found.push((from, name, rel(to.path), vorpal_ingest::ResolveReason::from_tag(row.reason).label().to_string()));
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

#[test]
fn each_require_form_binds_its_calls_to_what_the_module_exports() {
  let got = calls("require", &[
    ("lib/util.js", "function helper() {}\nfunction inner() {}\nconst arrow = () => 1;\nmodule.exports = { helper, renamed: inner, arrow };\n"),
    ("lib/props.js", "function one() {}\nfunction two() {}\nexports.one = one;\nmodule.exports.second = two;\n"),
    ("lib/main.js", "function createApp() {}\nmodule.exports = createApp;\n"),
    ("lib/class.js", "class Walker {\n  static walk() {}\n}\nmodule.exports = Walker;\n"),
    ("lib/pass.js", "const { helper } = require('./util');\nexports.helper = helper;\n"),
    ("other.js", "function helper() {}\nfunction one() {}\nfunction createApp() {}\n"),
    ("app.js", "const util = require('./lib/util');\nconst { one, second: two2 } = require('./lib/props.js');\nconst app = require('./lib/main');\nconst picked = require('./lib/util').renamed;\nconst Walker = require('./lib/class');\nconst pass = require('./lib/pass');\nfunction run() { util.helper(); util.arrow(); one(); two2(); app(); picked(); Walker.walk(); pass.helper(); }\nmodule.exports = { run };\n"),
  ]);
  for want in [
    bound("app.js", "helper", "lib/util.js"),
    bound("app.js", "arrow", "lib/util.js"),
    bound("app.js", "one", "lib/props.js"),
    bound("app.js", "two", "lib/props.js"),
    bound("app.js", "createApp", "lib/main.js"),
    bound("app.js", "inner", "lib/util.js"),
    bound("app.js", "method walk", "lib/class.js"),
  ] {
    assert!(got.contains(&want), "missing {want:?} in {got:#?}");
  }
  assert!(!got.iter().any(|c| c.0 == "app.js" && (c.2 == "other.js" || c.2 == "app.js")), "the module, not a namesake or the require line: {got:#?}");
}

#[test]
fn each_dynamic_import_form_binds_like_its_static_import() {
  let got = calls("dynamic", &[
    ("lib/util.js", "export function helper() {}\nexport function inner() {}\nexport function later() {}\n"),
    ("lib/more.ts", "export function extra(): void {}\nexport function last(): void {}\n"),
    ("other.js", "export function helper() {}\nexport function inner() {}\nexport function extra() {}\nexport function later() {}\nexport function last() {}\nexport function whole() {}\n"),
    ("lib/whole.js", "export function whole() {}\n"),
    ("app.js", "export async function run() {\n  const { helper, inner: in2 } = await import('./lib/util.js');\n  const w = await import('./lib/whole');\n  const ex = (await import('./lib/more')).extra;\n  helper(); in2(); w.whole(); ex();\n  import('./lib/util.js').then(({ later }) => later());\n}\n"),
    ("page.ts", "export function go(): void {\n  import('./lib/more').then(({ last }: { last: () => void }) => last());\n}\n"),
    // A classic script may load a module and stays a script: its other names keep the page's.
    ("paint.js", "export function draw() {}\n"),
    ("legacy.js", "async function boot() {\n  const { helper } = await import('./lib/util.js');\n  helper(); draw();\n}\n"),
    // A package outside the tree binds nothing: in a module its name stays unguessed.
    ("tools.js", "export function readFile() {}\n"),
    ("wasm.js", "export async function load(url) {\n  const { readFile } = await import('node:fs/promises');\n  return readFile(url);\n}\n"),
    // Two spellings of one file are one source, not two.
    ("lib/foo.js", "export default function foo() {}\n"),
    ("inline.js", "import foo from './lib/foo';\nexport async function both() {\n  const { default: foo2 } = await import('./lib/foo.js');\n  foo(); foo2();\n}\n"),
    // Several loaded at once: each element of the pattern takes the import in its place.
    ("lib/a.js", "export function fromA() {}\n"),
    ("lib/b.js", "export function fromB() {}\n"),
    ("lib/c.js", "export function fromC() {}\n"),
    ("all.js", "export async function go() {\n  const [{ fromA }, b, , { fromC } = {}] = await Promise.all([import('./lib/a.js'), import('./lib/b.js'), load(), import('./lib/c.js')]);\n  fromA(); b.fromB(); fromC();\n}\n"),
    ("then.js", "export function go() {\n  Promise.all([import('./lib/b.js')]).then(([{ fromB: viaThen }]) => viaThen());\n}\n"),
  ]);
  for want in [
    bound("app.js", "helper", "lib/util.js"),
    bound("app.js", "inner", "lib/util.js"),
    bound("app.js", "whole", "lib/whole.js"),
    bound("app.js", "extra", "lib/more.ts"),
    bound("app.js", "later", "lib/util.js"),
    bound("page.ts", "last", "lib/more.ts"),
    bound("legacy.js", "helper", "lib/util.js"),
    bound("inline.js", "foo", "lib/foo.js"),
    bound("all.js", "fromA", "lib/a.js"),
    bound("all.js", "fromB", "lib/b.js"),
    bound("all.js", "fromC", "lib/c.js"),
    bound("then.js", "fromB", "lib/b.js"),
  ] {
    assert!(got.contains(&want), "missing {want:?} in {got:#?}");
  }
  assert!(!got.iter().any(|c| c.2 == "other.js"), "the imported module, not a namesake: {got:#?}");
  assert!(got.iter().any(|c| c.0 == "legacy.js" && c.1 == "draw" && c.2 == "paint.js"), "{got:#?}");
  assert!(!got.iter().any(|c| c.0 == "wasm.js"), "{got:#?}");
}

#[test]
fn a_package_stays_unbound_and_a_class_module_means_its_member() {
  let got = calls("require-none", &[
    ("lib/walker.js", "function walk() {}\nclass Walker {\n  static walk() { return walk(); }\n}\nmodule.exports = Walker;\n"),
    ("other.js", "function join() {}\n"),
    ("app.js", "const W = require('./lib/walker');\nconst { join } = require('path');\nfunction run() { W.walk(); join(); }\n"),
  ]);
  assert!(!got.iter().any(|c| c.0 == "app.js" && c.1 == "join"), "a package's name is no file of the project: {got:#?}");
  assert!(got.contains(&bound("app.js", "method walk", "lib/walker.js")), "the class's member, not the helper: {got:#?}");
  assert!(!got.iter().any(|c| c.0 == "app.js" && c.1 == "walk"), "{got:#?}");
}

#[test]
fn functions_built_into_the_exports_are_definitions_a_require_reaches() {
  let got = calls("built-in-place", &[
    ("lib/props.js", "exports.one = function () {};\nmodule.exports.two = () => 2;\nexports.three = function named() {};\n"),
    ("lib/object.js", "module.exports = {\n  first() {},\n  second: function () {},\n  third: () => 3,\n  data: { nested() {} },\n};\n"),
    ("lib/whole.js", "module.exports = function createApp() {};\n"),
    ("other.js", "function first() {}\nfunction one() {}\nfunction nested() {}\n"),
    ("app.js", "const p = require('./lib/props');\nconst { first, second } = require('./lib/object');\nconst o = require('./lib/object.js');\nconst app = require('./lib/whole');\nfunction run() { p.one(); p.two(); p.three(); first(); second(); o.third(); app(); o.data.nested(); }\n"),
    ("guess.js", "function go() { one(); first(); }\n"),
  ]);
  for want in [
    bound("app.js", "one", "lib/props.js"),
    bound("app.js", "two", "lib/props.js"),
    bound("app.js", "three", "lib/props.js"),
    bound("app.js", "first", "lib/object.js"),
    bound("app.js", "second", "lib/object.js"),
    bound("app.js", "third", "lib/object.js"),
    bound("app.js", "createApp", "lib/whole.js"),
  ] {
    assert!(got.contains(&want), "missing {want:?} in {got:#?}");
  }
  // Only what the object itself holds is the module's: `data.nested` is no definition of it.
  assert!(!got.iter().any(|c| c.1 == "nested" && c.2 == "lib/object.js"), "{got:#?}");
  // Nor are they found by their name alone, which stays with the definitions it had.
  assert!(!got.iter().any(|c| c.0 == "guess.js" && c.2.starts_with("lib/")), "{got:#?}");
}

#[test]
fn new_binds_by_the_file_and_its_imports_and_never_by_the_name_alone() {
  let got = calls("new", &[
    ("shapes.js", "class Square {}\nmodule.exports = { Square };\n"),
    ("widget.ts", "export class Widget {}\nexport class Error {}\nexport class Local {}\n"),
    ("app.js", "const { Square } = require('./shapes');\nimport { Widget } from './widget';\nclass Own {}\nfunction make() { new Own(); new Square(); new Widget(); new Error('x'); }\nfunction local() { let Local = pick(); return new Local(); }\n"),
  ]);
  for want in [
    ("app.js".to_string(), "Own".to_string(), "app.js".to_string(), "same-file".to_string()),
    bound("app.js", "Square", "shapes.js"),
    bound("app.js", "Widget", "widget.ts"),
  ] {
    assert!(got.contains(&want), "missing {want:?} in {got:#?}");
  }
  // `Error` is the global and `Local` a local: an exported namesake elsewhere is no evidence.
  assert!(!got.iter().any(|c| c.0 == "app.js" && (c.1 == "Error" || c.1 == "Local")), "{got:#?}");
}

#[test]
fn a_module_calls_no_other_file_by_a_name_it_does_not_import() {
  let got = calls("unimported", &[
    ("util.js", "export function helper() {}\nexport function render() {}\nexport function draw() {}\n"),
    ("globals.d.ts", "declare function $state<T>(initial: T): T;\ninterface Suite { it: () => void }\n"),
    ("app.js", "import { render } from 'some-package';\nexport function go(done) { helper(); render(); done(); it(); $state(1); }\n"),
    ("script.js", "function legacy() { helper(); }\n"),
    ("node.cjs", "const { draw } = require('some-package');\nfunction go() { draw(); helper(); }\nmodule.exports = { go };\n"),
  ]);
  // A package's `require` names its names as `import` does.
  assert!(got.iter().any(|c| c.0 == "node.cjs" && c.1 == "draw" && c.2 == "util.js"), "{got:#?}");
  assert!(!got.iter().any(|c| c.0 == "node.cjs" && c.1 == "helper"), "{got:#?}");
  // Not imported: a local, a parameter or a global, never util.js's or an interface's field.
  assert!(!got.iter().any(|c| c.0 == "app.js" && (c.1 == "helper" || c.1 == "it" || c.1 == "done")), "{got:#?}");
  // Named by an import that names no file of the tree: the name's guess stays.
  assert!(got.iter().any(|c| c.0 == "app.js" && c.1 == "render" && c.2 == "util.js"), "{got:#?}");
  // A function a declaration file declares is how a global is declared.
  assert!(got.iter().any(|c| c.0 == "app.js" && c.1 == "$state" && c.2 == "globals.d.ts"), "{got:#?}");
  // A script (no import, require or export) shares one scope with the page's other scripts.
  assert!(got.iter().any(|c| c.0 == "script.js" && c.1 == "helper" && c.2 == "util.js"), "{got:#?}");
}

#[test]
fn a_file_that_only_exports_declarations_is_a_module() {
  let got = calls("export-only", &[
    ("util.js", "export function helper() {}\nexport function draw() {}\n"),
    ("only.js", "export function go(cb) { helper(); cb(); }\n"),
    ("consts.ts", "export const run = (): void => { draw(); }, other = 1;\n"),
    ("klass.ts", "export class Box { open(): void { helper(); } }\n"),
    ("script.js", "function legacy() { helper(); }\n"),
    ("use.js", "import { go } from './only.js';\nimport { run as r2 } from './consts';\nimport { Box } from './klass';\nexport function main() { go(); r2(); new Box(); }\n"),
  ]);
  // `export function`, `export const` and `export class` make a module: bare names stay its own.
  for file in ["only.js", "consts.ts", "klass.ts"] {
    assert!(!got.iter().any(|c| c.0 == file && c.2 == "util.js"), "{file}: {got:#?}");
  }
  // Their importers still bind to them, and a script keeps the guess.
  assert!(got.contains(&bound("use.js", "go", "only.js")), "{got:#?}");
  assert!(got.contains(&bound("use.js", "run", "consts.ts")), "{got:#?}");
  assert!(got.iter().any(|c| c.0 == "script.js" && c.1 == "helper" && c.2 == "util.js"), "{got:#?}");
}

#[test]
fn each_script_of_a_page_binds_a_name_to_its_own_import() {
  let got = calls("page", &[
    ("a.js", "export function read() {}\nexport function only() {}\n"),
    ("b.js", "export function read() {}\n"),
    ("page.html", "<html><body>\n<script type=\"module\">\nimport { read, only } from './a.js';\nread(); only();\n</script>\n<script type=\"module\">\nimport { read } from './b.js';\nread();\n</script>\n</body></html>\n"),
  ]);
  // Each script is its own module: `read` means a.js's in one and b.js's in the other.
  assert!(got.contains(&bound("page.html", "read", "a.js")), "{got:#?}");
  assert!(got.contains(&bound("page.html", "read", "b.js")), "{got:#?}");
  // A name only one script imports still binds.
  assert!(got.contains(&bound("page.html", "only", "a.js")), "{got:#?}");
}

#[test]
fn a_package_of_the_tree_imported_by_its_name_binds_to_its_source() {
  let got = calls("packages", &[
    // exports with conditions: the first target that is a file here (built output is not).
    ("packages/zed/package.json", r#"{"name": "zed", "exports": {".": {"@zed/source": "./src/index.ts", "import": "./dist/index.js"}, "./v4": {"@zed/source": "./src/v4/index.ts", "import": "./dist/v4.js"}}}"#),
    ("packages/zed/src/index.ts", "export function top(): void {}\n"),
    ("packages/zed/src/v4/index.ts", "export function string(): void {}\nexport function object(): void {}\n"),
    // types-only exports: the declaration stands for the implementation beside it.
    ("pre/package.json", r#"{"name": "pre", "source": "src/index.js", "exports": {".": {"types": "./src/index.d.ts", "default": "./dist/pre.mjs"}}}"#),
    ("pre/src/index.js", "export function render() {}\n"),
    ("pre/src/index.d.ts", "export declare function render(): void;\n"),
    // no exports: the package's own files, by path.
    ("plain/package.json", r#"{"name": "@scope/plain", "main": "lib/main.js"}"#),
    ("plain/lib/util.js", "export function helper() {}\n"),
    // two manifests claim one name: which one is meant is not provable.
    ("a/package.json", r#"{"name": "twice", "main": "index.js"}"#),
    ("a/index.js", "export function dup() {}\n"),
    ("b/package.json", r#"{"name": "twice", "main": "index.js"}"#),
    ("b/index.js", "export function dup() {}\n"),
    ("test/use.test.ts", "import * as z from 'zed/v4';\nimport { top } from 'zed';\nimport { render } from 'pre';\nimport { helper } from '@scope/plain/lib/util';\nimport { dup } from 'twice';\nimport { other } from 'lodash';\nexport function run(): void { z.string(); z.object(); top(); render(); helper(); dup(); other(); }\n"),
  ]);
  let from_test: Vec<_> = got.iter().filter(|r| r.0 == "test/use.test.ts").cloned().collect();
  for want in [
    bound("test/use.test.ts", "string", "packages/zed/src/v4/index.ts"),
    bound("test/use.test.ts", "object", "packages/zed/src/v4/index.ts"),
    bound("test/use.test.ts", "top", "packages/zed/src/index.ts"),
    bound("test/use.test.ts", "render", "pre/src/index.js"),
    bound("test/use.test.ts", "helper", "plain/lib/util.js"),
  ] {
    assert!(from_test.contains(&want), "missing {want:?} in {from_test:?}");
  }
  // A name two manifests claim stays what an outside package is: at most a guess.
  assert!(from_test.iter().all(|r| r.1 != "dup" || r.3 != "import-bound"), "{from_test:?}");
  assert!(from_test.iter().all(|r| r.1 != "other"), "{from_test:?}");
}

/// A constant or function exported under another name (`export { stringType as string }`), reached
/// through `export *` chains and a namespace import, binds to the definition it renames.
#[test]
fn a_renamed_export_binds_through_star_exports_and_namespaces() {
  let got = calls("renamed", &[
    ("types.ts", "class ZodString { static create(): ZodString { return new ZodString(); } }\nconst stringType = ZodString.create;\nfunction numberFn(): void {}\nexport { stringType as string, numberFn as number };\n"),
    ("external.ts", "export * from './errors.js';\nexport * from './types.js';\n"),
    ("errors.ts", "export function setErrorMap(): void {}\n"),
    ("index.ts", "import * as z from './external.js';\nexport * from './external.js';\nexport { z };\nexport default z;\n"),
    ("tests/use.test.ts", "import * as z from '../index';\nexport function run(): void { z.string(); z.number(); }\n"),
  ]);
  for want in [bound("tests/use.test.ts", "stringType", "types.ts"), bound("tests/use.test.ts", "numberFn", "types.ts")] {
    assert!(got.contains(&want), "missing {want:?} in {got:?}");
  }
}

#[test]
fn a_call_on_a_built_in_object_is_no_project_function() {
  let got = calls("builtins", &[
    ("helpers.js", "export function all() {}\nexport function from() {}\nexport function create() {}\nexport function helper() {}\n"),
    ("page.js", "function go(xs) {\n  Promise.all(xs); Array.from(xs); Object.create(null); new Intl.NumberFormat();\n  window.helper();\n}\n"),
    // A polyfill: the file defines the name, so its own member is what the call means.
    ("polyfill.js", "class Promise {\n  static all(xs) { return xs; }\n}\nfunction run(xs) { return Promise.all(xs); }\n"),
  ]);
  assert!(!got.iter().any(|c| c.0 == "page.js" && c.2 == "helpers.js" && c.1 != "helper"), "{got:#?}");
  // Through `window.` a page calls its own globals.
  assert!(got.iter().any(|c| c.0 == "page.js" && c.1 == "helper" && c.2 == "helpers.js"), "{got:#?}");
  assert!(got.iter().any(|c| c.0 == "polyfill.js" && c.1 == "method all" && c.2 == "polyfill.js"), "{got:#?}");
}
