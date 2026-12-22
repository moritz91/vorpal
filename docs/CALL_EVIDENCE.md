# Fork: what a call says about its target

A call used to bind to the only visible definition of its name, whatever the call looked like, and
was graded *constrained*: `rows.len()` was `EventLog::len` if the project had one `len`. Judged by
eye, 31 of 50 such edges in one repository were wrong. Four rules now use what the call itself
says. They apply after everything that proves a target (a path, `self`, an import, the receiver's
type), so a proven edge is never lost to them.

1. **The form of the call rules targets out** (`Family::call_forms`). In Rust `x.f()` is only ever
   a method's, `f()` never one, and neither is a field's, whose value is called as `(x.f)()`. In
   Python and JavaScript a bare call is not another file's method; beside it, it may name a
   framework's handler.
2. **A name the language's own types have is no evidence on a value of unknown type.** `len`,
   `push`, `map` and, for Python, anything called on one of its modules (`os.pwrite`) stay unbound,
   and are counted as masked. The lists are generated from Rust's library, node and Python
   (`scripts/standard_methods.py`). A receiver named like the one type that defines the method
   (`store.get()`, `Store`) is a hint: reason `receiver-named`, graded *heuristic*.
3. **A wrapper doesn't call itself.** `fn depth(&self) { self.inner.depth() }` had itself as the
   unique target. A method that does calls `self.depth()`.
4. **Pages and data files have families.** `html` is JavaScript's (it was unknown, and bound to
   every language); the keys of `json`, `toml` and `yaml` are definitions, but no code's.

`RESOLUTION_RULES_VERSION` is part of every index's identity since: an index linked by other rules
is linked again from its cached extractions, without parsing a file (1.4 s for 9 487 definitions).
Before, unchanged files kept their old edges for good. Raise it with any change to these rules.

## Measured

All call edges of three repositories (`cargo run --example call_edges -- <src> <index>` lists them
with their evidence), before and after:

| | Loom | vcs-lab | this one |
|---|---|---|---|
| trusted (exact or constrained) | 10 545 → 7 200 | 22 990 → 19 839 | 27 032 → 20 068 |
| heuristic | 617 → 143 | 979 → 549 | 1 593 → 770 |

- **On edges judged by others before these rules existed** (Loom): of 31 wrong constrained ones
  none is left, of 19 right ones none is lost; of 25 exact ones 1 is lost (`ix.get("…")`).
- **What went,** 80 drawn at random from vcs-lab and this repository: 77 were wrong. The 3 right
  ones are `wait()` on an unwrapped result and `self.store.get(id)`.
- **What stayed** is mostly right in the samples read; the errors seen are a local closure named
  like a function elsewhere (`let build = |out| …; build(&out)`), and a method of a library's type
  that a project's type has too, under a name the standard types don't (`signature.to_bytes()`).
- **Search and context packs find the same code as before** (commit histories of Loom and vcs-lab,
  84 questions: every score within 0.03). What improves is what they say about it.

## JavaScript and TypeScript modules (2026-12-18)

Calls bind through the module statements that name their target, the way Python's `from x
import y` already did (reason `import-bound`):

- `import { f, g as h } from './m'`, the default import, and `import * as M` with `M.f()`;
- what a module passes on: `export { f } from`, `export * from`, `export * as N from`, and its
  own `export { f as g }` and `export default`. Chains of them are followed.
- A relative specifier finds its file as written, with an extension, `.js` standing for the `.ts`
  it compiles from, or a directory's `index`. Package names and path aliases bind nothing.
- Through `export *` only what a module exports passes. A type and a value of one name
  (`interface F`, `function F`) mean the value. A class's method never hides an import, since
  JavaScript can't call it by its bare name.

Calls of a function imported from another file of the project, in five repositories (Preact,
Svelte, three.js, Vite, Zod; a text search finds the calls, so the counts are approximate):

| | right target | another target | none |
|---|---|---|---|
| before | 63 % | 15 % | 22 % |
| after | 98 % | under 0.1 % | 2 % |

Before, every right one was found by a unique name; now they are proven by the import. Most of
the remaining 2 % are the count's own mistakes (`new X()`, which isn't a call, and private
`this.#f()`).

Found on the way: `export const f = () => …` without a semicolon was no definition at all
(the outline pattern required the `;`), in JavaScript, TypeScript and TSX.

Durable ids of existing definitions are unchanged; Loom, vcs-lab and this repository have the
same call edges as before.

## CommonJS: `require` and `module.exports` (2026-12-18)

Node's modules bind the same way (reason `import-bound`):

- `const m = require('./m')` binds the module as a whole, like `import * as m`; `m.f()` is what
  it exports as `f`, and `m()` is what it exports whole (`module.exports = createApp`).
- `const { f, g: h } = require('./m')` and `const h = require('./m').g` bind single names.
- What a module gives: `module.exports = { f, g: h }`, `module.exports = f`, `exports.g = h` and
  `module.exports.g = h`, and names it passes on after requiring them.
- A call on a module that is one class (`module.exports = Walker`; `W.walk()`) is that class's
  member, if one alone has the name.
- A package (`require('path')`) binds nothing, nor does a path built at run time.

A call on a whole module looks, in order, at what the module exports, the members of the class
it is, then any top-level function of the name: an object the module builds before exporting it
(`const api = { f }; module.exports = api`) isn't read. A call of something the module doesn't
export (which would fail when run) can therefore still be linked.

Functions built in place are definitions of their own (2026-12-18): `exports.f = function () {}`
and `module.exports.f = () => {}`, the functions an exported object holds (`module.exports = {
f() {}, g: function () {} }`, not deeper ones), and the named function a module is
(`module.exports = function createApp() {}`), all at the top of a file. They aren't marked
exported: a `require` binding reaches them, a guess by the name alone never does. Marked
exported, they made `Object.create(null)` a call of some `create` in the project.

Not bound: the methods of a class a module is (`module.exports = class TokenStore { … }`). As
definitions, they made thousands of calls that reach a method's typings (`.d.ts`) ambiguous
between the typings and the code (ESLint lost about 1,000 links), and letting the code win over
the typings changed links everywhere else. A module given a class by name (`module.exports =
TokenStore`) does give its members, as above.

Measured on the same Node projects: ESLint gained 341 call links (10 lost, all wrong:
`Object.create(null)` reaching a `create` of the typings), Mocha 108, Express 22; Loom, the game
project and the ES module projects are unchanged, as are all durable ids (the new definitions
add ids: 449, 51 and 28). A sample of 36 new or changed links: all right.

Calls through `require` of a function the module exports by name, in five projects (Loom,
Express, ESLint, Mocha and a game project; a text search finds them, so counts are approximate):
before, none of 945 was linked; now 919 are, and the other 26 are the count's own mistakes
(test titles such as `describe("isNodeFlag()")`, and files Vorpal ignores). Over all calls, the
five gained 3,956 links and lost none; 246 calls moved from a wrong target (usually the `require`
line's own constant) to the right one. A sample of 40 new links: all right. Durable ids, the ES
module counts above, and the edges of vcs-lab and this repository are unchanged.

## `new X()` (2026-12-18)

`new X(…)` is a call of `X`, the class or constructor function it names, and binds like a call:
to a definition of the file (`same-file`), through the file's `import` or `require`
(`import-bound`), or as a member of a module (`new THREE.Mesh()`). A bare name binds no other
way: a name the file neither defines nor imports is a local (`let Engine = load(); new
Engine()`), a parameter or a global (`new Error()`, `new URL()`), and an exported definition of
the name elsewhere is no evidence. (The reference's form, `Constructed`, says so.) Bound like any
bare call, Svelte's `new Error(…)` reached an `Error` component of a test sample 338 times and
ESLint's tests reached the typings' `ESLint` 582 times, through a local `let ESLint`.

Ordinary bare calls in modules follow the same rule since (below).

Measured on the same nine projects, against the commit before: Loom +20 call links, Express +77,
ESLint +834, Mocha +208, Preact +13, Svelte +286, Vite +144, zod +296, the game project +1,523;
none lost and none changed target. Of the new ones, 10 are guesses through a member's or a
receiver's name, as for calls; the rest are bound by the file or its imports. A sample of 24
import-bound ones: all right.

## Bare names in a JavaScript module (2026-12-18)

A JavaScript or TypeScript file that imports, requires or exports is a module: a bare name it
calls is its own definition, an import's, a local, a parameter or a global, never another
file's definition by the name alone. Such a call therefore binds across files only when an import
of the file names it (`import { render } from 'preact'`: a package outside the tree, whose
namesake inside it is the best guess there is), or to a function a declaration file (`.d.ts`)
declares, which is how a global is declared (`declare function $state<T>(…)`). A script, with
no import, require or export, shares the page's one scope and keeps the guess. Calls bound by the
file or its imports, and calls on a member, are not affected.

Measured on the same projects, against the commit before (Loom and the game project on frozen
copies): ESLint lost 3,941 call links (3,940 were `it` and `describe` reaching fields of an
interface in the typings), Mocha 878 (`done`, `beforeEach`: fields of the typings), Svelte 916,
Vite 512, zod 306, Preact 211, the game project 1,100, Loom 81, Express none; none gained. 54
guesses moved from code to a declaration (Preact 22, Svelte 32). Of a sample of 40 lost links,
nearly all were wrong: parameters and locals (`fn`, `resolve`, `next`, `body`) reaching whatever
another file defines, minified code reaching a class `a` of a page. Lost and right: Loom's tests
calling functions of a page whose script they load at run time, and a generated bundle's calls
of the modules it was built from.

Names a file takes from a package by `require` (`const { render } = require('preact/compat')`)
are its imports as `import { render } from 'preact/compat'` makes them (2026-12-18): on the same
projects, 5 calls changed, 3 to the right definition (Preact's `render`, `hydrate`, `useMemo`)
and 2 to a wrong one (`resolve` of `node:path` guessed in the tree, as an `import` of it is).
A file that only exports declarations (`export function f`, `export const g = …`, `export class
C`), with no import, require or export list, is a module too (2026-12-22): each such export reads
as the declaration plus `export { f }`. A module's own exports no longer draw an import edge from
the file to its definition (`export { f }` did): they bind importers' names and import nothing, and
the edge counted toward the definition's in-degree, which ranking uses. On the projects below, against the commit before (with the
three changes of that day measured together): Svelte lost 17 call links and Vite 14, all but four
of them wrong (props and callbacks such as `callback`, `fn`, `increment` reaching another sample's
function; `log` in Vite's HMR fixtures reaching an HTML page's helper). The four right ones were
calls of names a dynamic `import()` destructures (`const [{ stuckModuleExport }] = await
Promise.all([import('./stuck-module')])`), which is not an import Vorpal reads. zod lost 3 wrong
guesses.

## Dynamic `import()` (2026-12-22)

A module loaded at run time binds the way `require` does: `const { f, g: h } = await
import('./m')`, `const m = await import('./m')` (the module whole), `(await import('./m')).g`,
a `.then` callback's first parameter (`import('./m').then(({ f }) => f())`), and, by place, the
elements of `Promise.all([…])` (`const [{ f }, g] = await Promise.all([import('./a'),
import('./b')])`, also through `.then`). Three rules keep
it from binding what it shouldn't:

- An `import()` does not make its file a module: a classic script may load one, and its other
  bare names stay the page's (the references carry the form `Dynamic`, which resolves as the
  static import it stands for).
- It counts as importing a name only where it binds it to a file. A name taken from a package
  outside the tree (`const { readFile } = await import('node:fs/promises')`) stays the module's
  unimported name, never a guess by the name; a static import of it still keeps the guess.
- A method called `import` (`runner.import(url)`) stays a call.

The names are the file's, as with `require`: one a function destructures binds everywhere in
the file, so a call of a namesake inside another function reads as the import. Two spellings of
one file (`import foo from './foo'` and `await import('./foo.js')`) are one source for the
two-sources rule (above), which now compares the files the paths name.

Measured on the projects below against the commit before: Vite gained 11 call links (the CLI's
`createServer`, `preview`, `resolveConfig`; tree-shaking fixtures), 5 moved from the line's own
constant to the definition it imports (4 right, 1 wrong: a namesake in another function) and 1
was lost (also a constant of the line, wrong); zod gained 28 (a test's `z` module), Svelte 4 and
moved 1 from the typings to the source, the game project gained 7 (`new T.Scene()` in
`import('../vendor/three/three.module.mjs').then((T) => …)`); Loom, vcs-lab, this repository, Express, ESLint, Mocha and
Preact are unchanged. All new links checked by hand were right. `Promise.all` (the same day)
brought back the 4 right links the export-only rule had cost Vite, and changed nothing else.

## Calls on JavaScript's built-in objects (2026-12-22)

A call on one of JavaScript's built-in objects (`Promise.all()`, `Array.from()`, `Object.create()`,
`Date.now()`, `new Intl.NumberFormat()`; ECMAScript's globals and Node's `Buffer`, `console` and
`process`) is the platform's, never a project function of the name, unless the file imports or
defines the name itself (a polyfill: `class Promise { static all() {} }`). `window.` and
`globalThis.` are not in the list: a page calls its own globals through them.

Measured on the projects below against the commit before: 439 call links went and none came or
moved: Vite 99 (`Promise.all` reaching a fixture's `all.js`), the game project 109 (`Promise.resolve`
reaching each page's own `resolve`, `Object.create` reaching Three.js), Svelte 93 (`Array.from`
reaching the element typings), ESLint 81, Loom 22, Preact 17, Mocha 9, zod 9. All were wrong,
including the closest calls: Preact's `Array.isArray` reaching `export const isArray =
Array.isArray`, and zod's `Number.isInteger` reaching a fallback that itself calls it. This
repository, vcs-lab and Express are unchanged.

## Not followed: functions stored in a shared global object (2026-12-19)

Scripts without modules often share functions through one global object: a file fills
`window.App.items = { equip: equip, … }`, another calls `App.items.equip(w)`. Vorpal does not
link such calls. A link could be proven when the object is filled once, by a literal whose
values are functions of the filling file, and reached by one alias; but that needs new
per-file facts and a join across files. Counted on the projects above, the pattern mattered
in only one of them (about 660 calls), so it is not planned: following it would serve one
project's conventions rather than JavaScript's.

## A package's own name (2026-12-19)

A project's tests and examples often import the project by its published name, not by a path:
`import { render } from 'preact'`, `import { tick } from 'svelte'`. Vorpal reads the tree's
`package.json` files (not those under `node_modules`) and binds such an import like a relative
one, to the package's source:

- the subpath (`'preact/compat'` → `./compat`) is looked up in `exports`, exact entries first,
  then `*` patterns; an entry's targets are tried in the order written, conditions included;
- for `.`, the `source`, `module`, `main` and `types` fields follow;
- without `exports`, a subpath names the package's own files (`'@scope/pkg/lib/util'`);
- the first target that is a file of the tree wins; built output (`dist/`) usually isn't, so
  the source the project's bundler or test runner aliases to is what remains; a declaration
  (`.d.ts`) stands for the implementation beside it.

A name two manifests claim binds to neither: which one an import means is not provable, and the
import is treated as an outside package's, as before. A change to a `package.json`'s entry
points relinks every file (the manifest's facts are part of its extraction).

Measured on the same projects, against the commit before: Svelte gained 647 call links and moved
4,431 (mostly from a declaration in a `.d.ts` file to the implementation: `tick()` from
`transition/public.d.ts` to `internal/client/runtime.js`), Preact gained 25 and moved 2,144
(1,428 of them tests' `render()` from `preact`, guessed into `compat/src/render.js` before, now
`src/render.js`), ESLint gained 55 and moved 8, Vite gained 10 and moved 12; zod, Express, Mocha,
Loom and the game project are unchanged (zod's specifiers already matched its folders); none was
lost, and no definition's id changed. Wrong in the sample: an HTML page whose separate
`<script type="module">` blocks import the same name from two packages; a page's scripts are one
module to Vorpal, so the last import of the name won (Vite's `read()`, twice).

Since 2026-12-22 a JavaScript or TypeScript file that imports one name from two sources binds
that name to neither, which fixes this case: each script of a page is its own module, so a call
means one source or the other depending on its script, and the parse of a page's scripts as one
program cannot tell which. In a real module two imports of one name are a syntax error; with
`require`, two functions may each take the name from another module. Vite's optimize-deps page
lost 8 links (`read`, `callItself`, `callPeerDep`, each imported from two packages); each had been
right for one script and wrong for the other. A name only one script of the page imports binds
as before.

Since later that day each script binds such a name through its own imports: at extraction, a
name two scripts of an HTML page import from different sources takes a local name of each
script's own (`read#1`, `read#2`) in those scripts' imports and in their bare calls and
qualifiers of it, so a call finds its script's import. Names imported once, or from one source,
are untouched. The 8 links came back, each to its own script's package; nothing else changed in
the projects measured. The two-sources rule still covers `require`s in separate functions.

## Rust: a crate's name and grouped `use` lists (2026-12-19)

A call written with a crate's name (`vorpal_index::build_index(…)`, from another crate or from the
crate's own integration tests) binds to what the crate's root file defines or re-exports under
the name. Vorpal reads each `Cargo.toml`'s library crate: `[lib] name` or `[package] name` (a `-`
read as `_`), and `[lib] path` or `src/lib.rs`. A name two manifests claim binds to neither. Not
found in the root, the path's other readings apply as before.

Grouped imports (`use a::{b, c::d, e as f, g::{h}}`) bound nothing before: the extractor took the
group as one target. Each name now imports as if written alone, the path before it as its
qualifier, an alias binding its local name. A name imported from a crate whose root re-exports it
(`pub use store::load as load_store`) binds once the root's own re-export does.

Measured on this repository against the commit before: calls written with a crate's name linked
667 → 1,548 of 1,808; Rust call links 18,848 → 19,735 (833 sites newly linked, 53 gaining a
second call on their line), none lost or moved; no definition's id changed. Loom's daemon gained
9 links (`loom_vcs_mem::watch_copy(…)` and kin) and 2 moved to the function a grouped `use`
names (`use super::{knowledge::{list, …}}`, guessed into another module's `list` before);
vcs-lab is unchanged.

## Rust: calls inside expression macros (2026-12-19)

The grammar gives a macro's arguments as unparsed tokens, so `assert_eq!(test_counts(&lines), 2)`
called nothing as far as the graph knew, and a test whose calls all sit in assertions reached
none of the code it tests. The arguments of the standard macros whose arguments are expressions
(`assert!`, `assert_eq!`, `assert_ne!`, their `debug_` forms, `format!`, `print!`, `println!`,
`eprint!`, `eprintln!`, `write!`, `writeln!`, `panic!`, `dbg!`, `vec!`, `todo!`, `unimplemented!`,
`unreachable!`) are now parsed again as expressions, nested ones included, and their calls bind
like any other, at their places in the file. `matches!(expr, pattern if guard)` parses as
`match expr { pattern if guard => () }`, so the expression and the guard call and the pattern
matches (its variants are no calls): this repository +51 call links, vcs-lab +90, Loom +16
(2026-12-19, later the same day).

Any other macro's `(…)` or `[…]` arguments, `macro_rules!` of the tree and a crate's (`info!`,
`bail!`, `ensure!`) alike, parse the same way when they parse as expressions without an error
(2026-12-22). A macro with its own syntax (`route!(GET / => handler())`) fails that parse and stays
unparsed. Excepted are macros whose arguments read as expressions but are not evaluated where
written: `cfg!` (`cfg!(any(unix))` calls no `any`), `stringify!`, `include!` and the like, and
`quote!` with its kin, whose code runs where it is generated. Braced invocations (`name! { … }`)
are items more often than expressions and stay unparsed. On this repository's frozen copy +12 call
links (`describe(&other)` in a crate's `bail!`, `RemoteError::Fatal(…)`), Loom's daemon +37, vcs-lab
none; none lost or moved.

Tuple variants used as constructors (`Merge::Conflicts(c)`) were already linked; what looked
unlinked in a text search were patterns (`Cell::Text(t) => …`, `if let`, `matches!`'s pattern),
which are not calls.

Measured against the commit before: Rust call links in this repository 19,735 → 22,536, vcs-lab
10,975 → 14,222, Loom's daemon 3,982 → 4,986; none lost or moved, no definition's id changed. A
sample of new links was right, method calls typed through their receivers included
(`repo.managed_remove(…)` inside `assert_eq!`). On the coverage yardstick of TEST_LINKS.md (this
repository's integration tests, which mostly call the code outside assertions) a right test is
named within 3 calls for 57% of the functions tests execute, 54% before.

## Tracked files a `.gitignore` pattern matches (2026-12-19, indexed since 2026-12-22)

Vorpal skipped every file a `.gitignore` pattern matches, also one git still tracks (git ignores
only untracked files). That is rare, but it can hide a file links depend on: zod's
`packages/zod/.gitignore` lists `**/package.json`, so its tracked manifest wasn't read and the
calls of its tests and sources through `zod/v3` and `zod/v4` (`z.string()`) stayed unlinked.
Across Express, ESLint, Mocha, Preact, Svelte, Vite, zod, Loom, vcs-lab and this repository, four
tracked files match a pattern (zod's manifest, Mocha's `bin/mocha.js`, two Vite fixtures under a
committed `node_modules`).

Since 2026-12-22 every file git tracks is indexed whether or not a pattern matches it, except in a
hidden directory, which the walk never enters. The list comes from the repository's index file
(`.git/index`, versions 2 to 4, read directly: no git process, no library; a linked worktree's
`.git` file is followed). The file watcher counts edits to such files too; a file tracked after
the daemon started is seen at its next full scan. A tree that is not a git repository (Loom's agent
copies) has no such list, so there the walk alone decides, as before, and an agent's copy may lack
a file its repository indexes.

Measured against the commit before: zod +10,017 call links and 122 moved, nearly all to the right
definition (`z.string()` in the v3 tests to `stringType` of `v3/types.ts`; `z.null()` and
`z.undefined()` from a test helper `Mocker.ts`, a wrong guess, to `nullType` and `_null`); Mocha +18
(`bin/mocha.js`'s calls); the others are unchanged.
