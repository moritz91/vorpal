# Test links

*Which tests exercise this function?* Vorpal answers from the call graph: it walks a
definition's callers back to test code, nearest first (`vorpal_index::tests_for`). The answer
appears in context packs as `test` items and in MCP as `graph` with `relation: "tests"`.

## What counts as a test

A definition is test code when it is in a test path (`tests/`, `test/`, `__tests__/`, `spec/`,
`test_*`, `*.test.*`, `*.spec.*`, `*_test.*`) or inside a Rust module named `tests` or `test`.
Test code that other test code calls (a helper, a fixture builder) is walked through, not
reported, so the answer names tests themselves: a `#[test]` function, or a JavaScript test file,
whose top-level `it(...)` and `describe(...)` calls belong to the file. Each answer states how
many calls lie between the test and the definition, the definitions it goes through, and the
weakest link's grade. The walk goes 3 calls back by default (`max_depth`, 1 to 6). In a context
pack a JavaScript test file appears as a test item at the line of its call toward the definition
(the line's text is its source); packs before 2026-12-19 left such files out.

## How well it works (2026-12-19)

Measured against coverage: which test files actually execute which functions.

- **Rust:** the 80 integration test files of Vorpal's `resolve`, `ingest` and `index` crates, run
  with LLVM source-based coverage.
- **JavaScript:** 30 test files of Loom (a Rust and JavaScript project), run with Node's built-in
  coverage. Five tests that start a server or other processes were left out.

For each function some test file executes, Vorpal names a right test when one of the test files
it names executes the function. Precision is over the nearest tests it names (the first answers).

| calls back | Rust: right test named | precision of nearest | JavaScript: right test named | precision of nearest |
|---|---|---|---|---|
| 1 | 12% | 0.98 | 33% | 0.99 |
| 2 | 27% | 0.94 | 62% | 0.84 |
| **3 (default)** | **44%** | **0.86** | **70%** | **0.82** |
| 4 | 57% | 0.75 | 72% | 0.81 |
| 5 | 66% | 0.72 | 75% | 0.81 |

The base is 952 Rust and 470 JavaScript functions executed by some test. A named test that
doesn't execute the function is mostly a test whose path to it exists in code but wasn't taken
on that run, not a wrong link. Before this change, packs listed only tests that call the
definition directly and only from test paths (the first row, without Rust's inline test modules).

The first attempt used commits that change a test and a function together as the yardstick.
It was too noisy to decide anything: a commit changes about 12 functions on average, and a test
changed alongside isn't necessarily a test of each of them.

## What it does not see

- **Tests that reach code in another process:** over HTTP, by starting a binary or script, or
  in a browser.
- **Calls Vorpal does not link:** methods on a value of unknown type, dynamic dispatch, and calls
  inside user macros' arguments. Rust calls written with the crate's name (`demo::mid()`) and calls
  inside expression macros (`assert_eq!(f(x), …)`) are linked since 2026-12-19 (CALL_EVIDENCE.md):
  measured again then, the Rust row at 3 calls is 57% at 0.88 precision.
- **JavaScript tests that import their own package by its name** were a gap until the package
  map (CALL_EVIDENCE.md, "A package's own name", 2026-12-19); the measurement above predates it.
- **Long pipelines:** a test that runs a whole build reaches most of a crate, but only the first
  3 calls of the way are walked by default.
