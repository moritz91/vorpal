# Fork: a name binds within its language family

## The rule

A reference binds only to definitions in its own file's **language family**
(`vorpal_resolve::Family`, by extension). A family groups the languages that call each
other's definitions by plain name:

| Family | Extensions |
|---|---|
| C | `c h cc cpp cxx c++ hpp hh hxx h++ ipp tpp inl m mm cu cuh swift zig` |
| JavaScript | `js jsx mjs cjs ts tsx mts cts vue svelte astro html htm` |
| JVM | `java kt kts scala sc groovy` |
| .NET | `cs fs fsi fsx vb` |
| BEAM | `erl hrl ex exs` |

Every other listed language is a family of its own: Rust, Python (`py pyi pyx pxd`), Go,
Ruby, PHP, Haskell, OCaml, Lua, Dart, Julia, R, Perl, shell, PowerShell, Solidity, SQL
and Nix. Data files (`json jsonc json5 toml yaml yml`) are one family, no code's. See
[CALL_EVIDENCE.md](CALL_EVIDENCE.md) for what a call itself rules out. An extension in no family is *unknown* and restricts nothing, on either side:
such a file keeps exactly the candidates it had before.

When every candidate of a name is foreign, the reference has no candidates and is
recorded as **external** ("not defined in this tree"), not masked and not a guess.

**A call never binds to a module or package** (`SymbolKind::Module`, `Package`):
`flag.store(true)` is not `mod store`. Imports, type mentions and uses still see them.
Without this, the family gate would have let such calls bind. Before it, a foreign
homonym usually made the name a tie, which a method call refuses.

**Where:** the family gate in `Resolver::resolve_with`, directly after the macro gate.
The family is a field of `Symbol`, set where each symbol is built from its path text.
The referrer's family is computed once per reference. When every candidate is admitted
(the common case), nothing is filtered or copied. `Reference` is unchanged, so the spill
format is too.

## Why

Before, every exported definition was a cross-file candidate in any language. On a mixed
Rust/Python repository (vcs-lab, 337 indexed files, through Loom's daemon) this produced
two kinds of wrong edges:
* **Ties across languages.** `recover` in `src/repo.rs` calls `sync_dir(&pending)`, which
  tied `src/store.rs`'s two definitions with three Python functions. The deterministic
  pick was a Python benchmark script.
* **Unique bindings to another language.** A Rust `write` resolved, by scope rules, to a
  Python test's `write`.

## Measured

The same tree, indexed by the base (`a6a8abf`) and by this change, call evidence row by row
(`ties_probe`, a throwaway example, not committed):

| | Base | Family gate |
|---|---|---|
| Call edges | 15,593 | 14,612 |
| Call edges across languages | 1,440 (946 ties, 494 unique) | 0 |
| Ties | 1,516 | 628 |
| Unresolved: external / masked | 17,646 / 10,074 | 21,800 / 6,901 |
| Index build | 0.26 s | 0.27 s |

The number of call occurrences is unchanged (43,313).
* **No edge within one language was lost.**
* **459 edges were gained, all within one language.** 394 are unique visible picks and 65
  are ties. They are names whose only other candidates were foreign:
  * **Rust, 134, right as far as sampled.** 52 `sync_dir` calls now go to `src/store.rs`;
    41 are `repo.managed_tail(...)` calls.
  * **Python, 325, mostly wrong.** 228 are `open` and 31 `rename`, calls such as
    `os.open(...)` and `path.open(...)` binding to a project method of that name.

    That is the existing rule for untyped member calls: a unique visible candidate binds.
    A Python-only repository with one `open` method gets the same edges today; here,
    Rust's `open` used to make the name a tie, which a member call refuses. Tightening that
    rule is a separate decision.
* 10 of the gained edges target struct fields, as 23 existing unique picks already do.

## Tests

`vorpal-resolve`:
* `family::tests`: extensions to families, case-insensitive, unknown ones, and `admits`.
* `a_name_binds_only_within_its_language_family`:
  * a Rust tie among Rust definitions only, its alternatives Rust;
  * a Python one among Python;
  * only foreign definitions give no candidates (external);
  * one per language binds each side uniquely;
  * C into C++ binds;
  * an unknown file on either side restricts nothing.
* `a_call_never_binds_to_a_module_but_an_import_does`.
