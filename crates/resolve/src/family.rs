//! Language families: which files' definitions a reference may bind to by name.
//!
//! A name in one language never denotes a definition in an unrelated one: a Rust `sync_dir()`
//! is not a Python script's `sync_dir`, and Rust's `write` is std's, not a shell script's.
//! Before families, every exported definition was a cross-file candidate whatever its
//! language, so such names tied with, or uniquely bound to, a definition in another
//! language (on a mixed Rust/Python repository: 728 of 1,310 tie sites).
//!
//! A family groups the languages that do call each other's definitions by plain name:
//! C, C++, Objective-C, CUDA, Swift and Zig (headers, bridging, `@cImport`); JavaScript and
//! TypeScript with their component formats; the JVM languages; the .NET languages; Erlang and
//! Elixir. Every other known language is a family of its own.
//!
//! An extension not listed here is [`Family::UNKNOWN`], which restricts nothing on either side:
//! an unrecognised file keeps exactly the candidates it had before.

/// A file's language family (see the module docs). `Copy`, one byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Family(u8);

impl Family {
  /// An extension not in the table: binds and is bound without restriction.
  pub const UNKNOWN: Family = Family(0);
  const RUST: Family = Family(1);
  const PYTHON: Family = Family(2);
  const JS: Family = Family(3);
  const C: Family = Family(4);
  const JVM: Family = Family(5);
  const DOTNET: Family = Family(6);
  const GO: Family = Family(7);
  const RUBY: Family = Family(8);
  const PHP: Family = Family(9);
  const BEAM: Family = Family(10);
  const HASKELL: Family = Family(11);
  const OCAML: Family = Family(12);
  const LUA: Family = Family(13);
  const DART: Family = Family(14);
  const JULIA: Family = Family(15);
  const R: Family = Family(16);
  const PERL: Family = Family(17);
  const SHELL: Family = Family(18);
  const POWERSHELL: Family = Family(19);
  const SOLIDITY: Family = Family(20);
  const SQL: Family = Family(21);
  const NIX: Family = Family(22);
  /// Data files: their keys are definitions, but no code's.
  const DATA: Family = Family(23);

  /// The family of the file at `path`, by its extension (ASCII case-insensitive).
  pub fn of_path(path: &str) -> Family {
    let file = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let Some((_, ext)) = file.rsplit_once('.') else {
      return Family::UNKNOWN;
    };
    let mut buf = [0u8; 8];
    if ext.is_empty() || ext.len() > buf.len() {
      return Family::UNKNOWN;
    }
    for (b, c) in buf.iter_mut().zip(ext.bytes()) {
      *b = c.to_ascii_lowercase();
    }
    match &buf[..ext.len()] {
      b"rs" => Family::RUST,
      b"py" | b"pyi" | b"pyx" | b"pxd" => Family::PYTHON,
      b"js" | b"jsx" | b"mjs" | b"cjs" | b"ts" | b"tsx" | b"mts" | b"cts" | b"vue" | b"svelte"
      | b"astro" | b"html" | b"htm" => Family::JS,
      b"c" | b"h" | b"cc" | b"cpp" | b"cxx" | b"c++" | b"hpp" | b"hh" | b"hxx" | b"h++"
      | b"ipp" | b"tpp" | b"inl" | b"m" | b"mm" | b"cu" | b"cuh" | b"swift" | b"zig" => Family::C,
      b"java" | b"kt" | b"kts" | b"scala" | b"sc" | b"groovy" => Family::JVM,
      b"cs" | b"fs" | b"fsi" | b"fsx" | b"vb" => Family::DOTNET,
      b"go" => Family::GO,
      b"rb" => Family::RUBY,
      b"php" => Family::PHP,
      b"erl" | b"hrl" | b"ex" | b"exs" => Family::BEAM,
      b"hs" | b"lhs" => Family::HASKELL,
      b"ml" | b"mli" => Family::OCAML,
      b"lua" => Family::LUA,
      b"dart" => Family::DART,
      b"jl" => Family::JULIA,
      b"r" => Family::R,
      b"pl" | b"pm" => Family::PERL,
      b"sh" | b"bash" | b"zsh" => Family::SHELL,
      b"ps1" | b"psm1" => Family::POWERSHELL,
      b"sol" => Family::SOLIDITY,
      b"sql" => Family::SQL,
      b"nix" => Family::NIX,
      b"json" | b"jsonc" | b"json5" | b"toml" | b"yaml" | b"yml" => Family::DATA,
      _ => Family::UNKNOWN,
    }
  }

  /// What a call's form rules out in this family: `(a bare call to a method, a call on a value to
  /// anything but a method, any call to a field)`. Rust's forms say it all; in Python and
  /// JavaScript `x` of `x.f()` may be a module, and `f` a field holding a function.
  pub(crate) fn call_forms(self) -> (bool, bool, bool) {
    match self {
      Family::RUST => (true, true, true),
      Family::PYTHON | Family::JS => (true, false, false),
      _ => (false, false, false),
    }
  }

  pub(crate) fn is_python(self) -> bool {
    self == Family::PYTHON
  }

  /// JavaScript and TypeScript, where one scope can't declare a name twice.
  pub(crate) fn is_javascript(self) -> bool {
    self == Family::JS
  }

  /// Whether `receiver` is one of this language's own modules (`os.pwrite(fd, …)`).
  pub(crate) fn is_standard_module(self, receiver: &str) -> bool {
    self == Family::PYTHON && crate::standard_methods::PYTHON_MODULES.binary_search(&receiver).is_ok()
  }

  /// Whether `name` is a method of this language's own types (`len`, `push`, `map`): on a value of
  /// unknown type it says nothing about a project's method of that name.
  pub(crate) fn has_standard_method(self, name: &str) -> bool {
    let methods = match self {
      Family::RUST => crate::standard_methods::RUST,
      Family::JS => crate::standard_methods::JS,
      Family::PYTHON => crate::standard_methods::PYTHON,
      _ => return false,
    };
    methods.binary_search(&name).is_ok()
  }

  /// Whether a reference from a file of this family may bind to a definition of `candidate`'s:
  /// the same family, or either one unknown.
  pub fn admits(self, candidate: Family) -> bool {
    self == candidate || self == Family::UNKNOWN || candidate == Family::UNKNOWN
  }
}

#[cfg(test)]
mod tests {
  use super::Family;

  #[test]
  fn extensions_map_to_families_case_insensitively() {
    assert_eq!(Family::of_path("src/repo.rs"), Family::RUST);
    assert_eq!(Family::of_path(r"C:\repo\scripts\Bench.PY"), Family::PYTHON);
    assert_eq!(
      Family::of_path("lib/a.d/types.pyi"),
      Family::PYTHON,
      "the file's extension, not a directory's"
    );
    // Languages that call each other by name share one.
    for p in ["a.c", "a.h", "a.cpp", "a.hpp", "a.mm", "a.swift"] {
      assert_eq!(Family::of_path(p), Family::C, "{p}");
    }
    for p in ["a.js", "a.ts", "a.tsx", "a.vue"] {
      assert_eq!(Family::of_path(p), Family::JS, "{p}");
    }
    for p in ["A.java", "A.kt", "A.scala"] {
      assert_eq!(Family::of_path(p), Family::JVM, "{p}");
    }
    // A page's scripts are scripts; data files' keys are no code's.
    assert_eq!(Family::of_path("page.dc.html"), Family::JS);
    assert!(!Family::JS.admits(Family::of_path("package.json")));
    assert!(!Family::of_path("ci.yml").admits(Family::PYTHON));
    // Unlisted, no extension, a dotfile's name only, an overlong one: unknown.
    for p in [
      "Makefile",
      "a.xyz",
      "dir/.bashrc_extra_long_ext",
      "a.",
      "x.verylongext",
    ] {
      assert_eq!(Family::of_path(p), Family::UNKNOWN, "{p}");
    }
  }

  #[test]
  fn unknown_restricts_nothing_and_families_do_not_mix() {
    assert!(Family::RUST.admits(Family::RUST));
    assert!(!Family::RUST.admits(Family::PYTHON));
    assert!(!Family::SHELL.admits(Family::PYTHON));
    assert!(Family::UNKNOWN.admits(Family::PYTHON));
    assert!(Family::RUST.admits(Family::UNKNOWN));
  }
}
