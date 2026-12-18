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
