#![cfg(feature = "builtin-parser")]
#[path = "support/cpp_compiler_provider.rs"]
mod provider;
use std::fs;
use vorpal_ingest::{ExtractionEnv, OutlineExtractor, encode_product_into};

const SOURCE: &str = "#include <unknown-sdk.h>\nvoid run() { CHECK(value())\nafter(); }\n#undef CHECK\nvoid CHECK(int);\nvoid ordinary() { CHECK(other()); }\nvoid value() {}\nvoid after() {}\nvoid other() {}\n";

#[test]
fn native_objc_ownership_aliases_require_fresh_exact_sites() {
  use vorpal_core::tree_sitter::LanguageExt;
  for newline in ["\n", "\r\n"] {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main.cc");
    let source = "// α\n#ifdef __OBJC__\nstruct Holder { NSString* HANDLE stored; };\nClass* run() { Class* classes = (CHECK Class*)allocate(); return classes; }\n#endif\n#undef CHECK\n#undef HANDLE\nvoid ordinary() { CHECK(); HANDLE(); }\nvoid following() { after(); }\n".replace('\n', newline);
    fs::write(&path, &source).unwrap();
    let extractor = OutlineExtractor::new().unwrap().with_cpp_macro_compiler(provider::command(dir.path(), &path)).unwrap();
    for qualifier in ["__strong", "__weak", "__unsafe_unretained", "__autoreleasing", ""] {
      let header = format!("#define CHECK {qualifier}\n#define HANDLE {qualifier}\n").replace('\n', newline);
      fs::write(dir.path().join("proof.h"), &header).unwrap();
      fs::write(dir.path().join("mode"), "objc-ownership").unwrap();
      let product = extractor.extract_product(path.to_str().unwrap(), &source).unwrap();
      assert_eq!(product.error_nodes, 0, "{qualifier}");
      let holder = product.items.iter().find(|i| i.entry.name == "Holder").unwrap();
      assert!(holder.members.iter().any(|i| i.entry.name == "stored" && i.entry.symbol_type == vorpal_outline::model::SymbolType::Field));
      for name in ["allocate", "after", "CHECK", "HANDLE"] {
        let calls: Vec<_> = product.refs.iter().filter(|r| r.kind == 0 && r.name == name).collect();
        assert_eq!(calls.len(), 1, "{name}");
        assert_eq!(&source[calls[0].start as usize..calls[0].end as usize], format!("{name}()"));
      }
      let mut owned = Vec::new();
      encode_product_into(&product, &mut owned);
      let mut streamed = Vec::new();
      extractor.extract_product_encoded(path.to_str().unwrap(), &source, product.source_size, product.source_mtime_ns, &mut streamed).unwrap();
      assert_eq!(owned, streamed);
      let raw = vorpal_lang_registry::SgLang::Builtin(vorpal_language::SupportLang::Cpp).grep(&source);
      assert!(raw.root().has_error());
      let handoff = extractor.extract_product_from_root(path.to_str().unwrap(), &raw).unwrap();
      let mut encoded = Vec::new(); encode_product_into(&handoff, &mut encoded);
      assert_eq!(owned, encoded);
      for invalid in [
        source.replace("stored;", "stored"),
        source.replace("allocate();", "allocate()"),
        source.replace("CHECK();", "CHECK()"),
        source.replace("__OBJC__", "PLATFORM"),
      ] {
        fs::write(&path, &invalid).unwrap();
        assert!(extractor.extract_product(path.to_str().unwrap(), &invalid).unwrap().error_nodes > 0, "{invalid}");
      }
      fs::write(&path, &source).unwrap();
    }
    fs::write(dir.path().join("proof.h"), "#define CHECK __strong\n#define HANDLE __strong\n".replace('\n', newline)).unwrap();
    for mode in ["objc-ownership-origin", "objc-ownership-anchor", "objc-ownership-offset", "objc-ownership-token", "objc-ownership-inactive"] {
      fs::write(dir.path().join("mode"), mode).unwrap();
      assert!(extractor.extract_product(path.to_str().unwrap(), &source).unwrap().error_nodes > 0, "{mode}");
    }
    fs::write(dir.path().join("mode"), "objc-ownership").unwrap();
    for value in ["UNKNOWN", "inline", "__strongSuffix", "__strong()"] {
      fs::write(dir.path().join("proof.h"), format!("#define CHECK {value}\n#define HANDLE {value}\n")).unwrap();
      assert!(extractor.extract_product(path.to_str().unwrap(), &source).unwrap().error_nodes > 0, "{value}");
    }
    for qualifier in ["__strong", "__weak", "__unsafe_unretained", "__autoreleasing"] {
      fs::write(dir.path().join("proof.h"), format!("#define CHECK {qualifier}\n#define HANDLE {qualifier}\n").replace('\n', newline)).unwrap();
      for mode in ["objc-ownership-builtin-mismatch", "objc-ownership-builtin-attribute", "objc-ownership-builtin-truncated", "objc-ownership-builtin-origin", "objc-ownership-builtin"] {
        fs::write(dir.path().join("mode"), mode).unwrap();
        let product = extractor.extract_product(path.to_str().unwrap(), &source).unwrap();
        assert_eq!(product.error_nodes == 0, mode == "objc-ownership-builtin", "{qualifier}: {mode}");
        if mode == "objc-ownership-builtin" {
          let calls: Vec<_> = product.refs.iter().filter(|r| r.kind == 0).map(|r| r.name.as_str()).collect();
          assert_eq!(calls.iter().filter(|&&n| n == "CHECK").count(), 1);
          assert_eq!(calls.iter().filter(|&&n| n == "HANDLE").count(), 1);
          assert!(calls.contains(&"allocate") && calls.contains(&"after"));
        }
      }
    }
  }
}


#[test]
fn native_try_prefixes_preserve_calls_and_decline_unproven_handlers() {
  use vorpal_core::tree_sitter::LanguageExt;
  for newline in ["\n", "\r\n"] {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main.cc");
    let source = "// GrÃ¼ÃŸe æ—¥æœ¬èªž\nvoid run() { CHECK { body(); } HANDLE { recovered(); } after(); }\n#undef CHECK\n#undef HANDLE\nvoid ordinary() { CHECK(other()); HANDLE(); }\n".replace('\n', newline);
    fs::write(&path, &source).unwrap();
    fs::write(
      dir.path().join("proof.h"),
      "#define CHECK try\n#define HANDLE catch (...)\n".replace('\n', newline),
    )
    .unwrap();
    let extractor = OutlineExtractor::new()
      .unwrap()
      .with_cpp_macro_compiler(provider::command(dir.path(), &path))
      .unwrap();
    for mode in [
      "control-prefix-origin",
      "control-prefix-anchor",
      "control-prefix-offset",
      "control-prefix-extra",
      "control-prefix",
    ] {
      fs::write(dir.path().join("mode"), mode).unwrap();
      let product = extractor
        .extract_product(path.to_str().unwrap(), &source)
        .unwrap();
      assert_eq!(
        product.error_nodes == 0,
        mode == "control-prefix",
        "{mode}: {}",
        product.error_nodes
      );
    }
    let product = extractor
      .extract_product(path.to_str().unwrap(), &source)
      .unwrap();
    for name in ["body", "recovered", "after", "other", "HANDLE"] {
      let call = product
        .refs
        .iter()
        .find(|r| r.kind == 0 && r.name == name)
        .unwrap();
      assert_eq!(
        &source[call.start as usize..call.end as usize],
        format!("{name}()")
      );
    }
    assert_eq!(
      product
        .refs
        .iter()
        .filter(|r| r.kind == 0 && r.name == "CHECK")
        .count(),
      1
    );
    let mut owned = Vec::new();
    encode_product_into(&product, &mut owned);
    let mut streamed = Vec::new();
    extractor
      .extract_product_encoded(
        path.to_str().unwrap(),
        &source,
        product.source_size,
        product.source_mtime_ns,
        &mut streamed,
      )
      .unwrap();
    assert_eq!(owned, streamed);
    let raw =
      vorpal_lang_registry::SgLang::Builtin(vorpal_language::SupportLang::Cpp).grep(&source);
    let handed = extractor
      .extract_product_from_root(path.to_str().unwrap(), &raw)
      .unwrap();
    let mut encoded = Vec::new();
    encode_product_into(&handed, &mut encoded);
    assert_eq!(owned, encoded);
    for bad in [
      source.replace("body();", "body()"),
      source.replace("HANDLE { recovered(); }", ""),
    ] {
      fs::write(&path, &bad).unwrap();
      assert!(
        extractor
          .extract_product(path.to_str().unwrap(), &bad)
          .unwrap()
          .error_nodes
          > 0
      );
    }
    fs::write(&path, &source).unwrap();
    for header in [
      "#define CHECK() try\n#define HANDLE catch (...)\n",
      "#define CHECK try\n#define HANDLE catch (int)\n",
      "#define CHECK int\n#define HANDLE catch (...)\n",
    ] {
      fs::write(dir.path().join("proof.h"), header).unwrap();
      assert!(
        extractor
          .extract_product(path.to_str().unwrap(), &source)
          .unwrap()
          .error_nodes
          > 0
      );
    }
    assert_eq!(
      extractor.extraction_identity_for_path(path.to_str().unwrap()),
      None
    );
  }
}

#[test]
fn native_warning_inventory_requires_matching_active_literal_source_directives() {
  for newline in ["\n", "\r\n"] {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main.cc");
    let source = "#pragma warning(push)\n#pragma warning(disable:4180) // literal original comment\n#pragma optimize(\"\", off)\nvoid run() { CHECK { body(); } HANDLE { recovered(); } }\n#pragma optimize(\"\", on)\n#pragma warning(pop)\n".replace('\n', newline);
    fs::write(&path, &source).unwrap();
    fs::write(
      dir.path().join("proof.h"),
      "#define CHECK try\n#define HANDLE catch (...)\n",
    )
    .unwrap();
    let extractor = OutlineExtractor::new()
      .unwrap()
      .with_cpp_macro_compiler(provider::command(dir.path(), &path))
      .unwrap();
    for mode in [
      "control-prefix-pragma-missing",
      "control-prefix-pragma-mismatch",
      "control-prefix-pragma-offset",
      "control-prefix-pragma-duplicate",
      "control-prefix",
    ] {
      fs::write(dir.path().join("mode"), mode).unwrap();
      let product = extractor
        .extract_product(path.to_str().unwrap(), &source)
        .unwrap();
      assert_eq!(product.error_nodes == 0, mode == "control-prefix", "{mode}");
    }
    for directive in [
      "#pragma pack(push,1)",
      "#pragma warning(SETTING)",
      "#pragma warning(disable:4180 4800)",
      "#pragma optimize(\"g\",off)",
      "#pragma optimize(\" \",off)",
    ] {
      let bad = source.replacen("#pragma warning(push)", directive, 1);
      fs::write(&path, &bad).unwrap();
      assert!(
        extractor
          .extract_product(path.to_str().unwrap(), &bad)
          .unwrap()
          .error_nodes
          > 0,
        "{directive}"
      );
    }
  }
}

#[test]
fn native_typed_handlers_require_unchanged_original_parameters() {
  for newline in ["\n", "\r\n"] {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main.cc");
    let source = "// GrÃ¼ÃŸe æ—¥æœ¬èªž\nvoid run() { CHECK { body(); } HANDLE /* physical */ (Token&) { recovered(); } after(); }\n#undef CHECK\n#undef HANDLE\nvoid ordinary() { HANDLE(); }\n".replace('\n',newline);
    fs::write(&path, &source).unwrap();
    fs::write(
      dir.path().join("proof.h"),
      "#define CHECK try\n#define HANDLE(type_1) catch (type_1)\n",
    )
    .unwrap();
    let extractor = OutlineExtractor::new()
      .unwrap()
      .with_cpp_macro_compiler(provider::command(dir.path(), &path))
      .unwrap();
    for mode in [
      "control-prefix-typed-origin",
      "control-prefix-typed-token",
      "control-prefix-typed-anchor",
      "control-prefix-typed",
    ] {
      fs::write(dir.path().join("mode"), mode).unwrap();
      let p = extractor
        .extract_product(path.to_str().unwrap(), &source)
        .unwrap();
      assert_eq!(p.error_nodes == 0, mode == "control-prefix-typed", "{mode}");
      if mode == "control-prefix-typed" {
        for name in ["body", "recovered", "after", "HANDLE"] {
          let call = p
            .refs
            .iter()
            .find(|r| r.kind == 0 && r.name == name)
            .unwrap();
          assert_eq!(
            &source[call.start as usize..call.end as usize],
            format!("{name}()")
          );
        }
      }
    }
    for bad in [
      source.replace("recovered();", "recovered()"),
      source.replace("(Token&)", "()"),
      source.replace("(Token&)", "(Token&, Token&)"),
    ] {
      fs::write(&path, &bad).unwrap();
      assert!(
        extractor
          .extract_product(path.to_str().unwrap(), &bad)
          .unwrap()
          .error_nodes
          > 0
      );
    }
  }
}

#[test]
fn native_namespace_registration_generators_keep_original_invocations_only() {
  use vorpal_core::tree_sitter::LanguageExt;
  for newline in ["\n", "\r\n"] {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main.cc");
    let source="// GrÃ¼ÃŸe æ—¥æœ¬èªž\nnamespace original { CHECK(Type)\nvoid following() { after(); } }\n#undef CHECK\nvoid ordinary() { CHECK(Type()); }\n".replace('\n',newline);
    fs::write(&path, &source).unwrap();
    fs::write(
      dir.path().join("proof.h"),
      "#define CHECK(T) namespace { Registry<T> registered(\"name\"); }\n",
    )
    .unwrap();
    let extractor = OutlineExtractor::new()
      .unwrap()
      .with_cpp_macro_compiler(provider::command(dir.path(), &path))
      .unwrap();
    for (mode, clean) in [
      ("declaration-list-variables-truncated", false),
      ("declaration-list-variables-warning-unpaired", false),
      ("declaration-list-variables", true),
      ("declaration-list-variables-warning", true),
    ] {
      fs::write(dir.path().join("mode"), mode).unwrap();
      let p = extractor
        .extract_product(path.to_str().unwrap(), &source)
        .unwrap();
      assert_eq!(p.error_nodes == 0, clean, "{mode}");
      if clean {
        assert!(!p.items.iter().any(|i| i.entry.name == "registered"));
        let call = p
          .refs
          .iter()
          .find(|r| r.kind == 0 && r.name == "after")
          .unwrap();
        assert_eq!(&source[call.start as usize..call.end as usize], "after()");
        assert_eq!(
          p.refs
            .iter()
            .filter(|r| r.kind == 0 && r.name == "CHECK")
            .count(),
          1
        );
      }
    }
    let p = extractor
      .extract_product(path.to_str().unwrap(), &source)
      .unwrap();
    let mut owned = Vec::new();
    encode_product_into(&p, &mut owned);
    let mut streamed = Vec::new();
    extractor
      .extract_product_encoded(
        path.to_str().unwrap(),
        &source,
        p.source_size,
        p.source_mtime_ns,
        &mut streamed,
      )
      .unwrap();
    assert_eq!(owned, streamed);
    let raw =
      vorpal_lang_registry::SgLang::Builtin(vorpal_language::SupportLang::Cpp).grep(&source);
    let handed = extractor
      .extract_product_from_root(path.to_str().unwrap(), &raw)
      .unwrap();
    let mut encoded = Vec::new();
    encode_product_into(&handed, &mut encoded);
    assert_eq!(owned, encoded);
    let bad = source.replace("after();", "after()");
    fs::write(&path, &bad).unwrap();
    assert!(
      extractor
        .extract_product(path.to_str().unwrap(), &bad)
        .unwrap()
        .error_nodes
        > 0
    );
    let local = source.replace("namespace original", "void local()");
    fs::write(&path, &local).unwrap();
    assert!(
      extractor
        .extract_product(path.to_str().unwrap(), &local)
        .unwrap()
        .error_nodes
        > 0
    );
    let effectful = source.replace("CHECK(Type)", "CHECK(Type())");
    fs::write(&path, &effectful).unwrap();
    fs::write(
      dir.path().join("mode"),
      "declaration-list-variables-effectful",
    )
    .unwrap();
    assert!(
      extractor
        .extract_product(path.to_str().unwrap(), &effectful)
        .unwrap()
        .error_nodes
        > 0
    );
  }
}

#[test]
fn native_inline_specifiers_keep_authored_function_types_and_calls() {
  use vorpal_core::tree_sitter::LanguageExt;
  for newline in ["\n", "\r\n"] {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main.cc");
    let source = "CHECK static unsigned int receive() { body(); return 1; }\n#undef CHECK\nvoid ordinary() { CHECK(other()); }\n".replace('\n', newline);
    fs::write(&path, &source).unwrap();
    fs::write(dir.path().join("proof.h"), "#define CHECK __forceinline\n").unwrap();
    let extractor = OutlineExtractor::new()
      .unwrap()
      .with_cpp_macro_compiler(provider::command(dir.path(), &path))
      .unwrap();
    for mode in [
      "inline-specifier-origin",
      "inline-specifier-anchor",
      "inline-specifier-offset",
      "inline-specifier-extra",
      "inline-specifier",
    ] {
      fs::write(dir.path().join("mode"), mode).unwrap();
      let product = extractor
        .extract_product(path.to_str().unwrap(), &source)
        .unwrap();
      assert_eq!(
        product.error_nodes == 0,
        mode == "inline-specifier",
        "{mode}: {}",
        product.error_nodes
      );
    }
    let product = extractor
      .extract_product(path.to_str().unwrap(), &source)
      .unwrap();
    let function = product
      .items
      .iter()
      .find(|i| i.entry.name == "receive")
      .unwrap();
    assert_eq!(
      &source[function.entry.range.byte_offset.clone()],
      "CHECK static unsigned int receive() { body(); return 1; }"
    );
    for name in ["body", "other"] {
      let call = product
        .refs
        .iter()
        .find(|r| r.kind == 0 && r.name == name)
        .unwrap();
      assert_eq!(
        &source[call.start as usize..call.end as usize],
        format!("{name}()")
      );
    }
    assert_eq!(
      product
        .refs
        .iter()
        .filter(|r| r.kind == 0 && r.name == "CHECK")
        .count(),
      1
    );
    let mut owned = Vec::new();
    encode_product_into(&product, &mut owned);
    let mut streamed = Vec::new();
    extractor
      .extract_product_encoded(
        path.to_str().unwrap(),
        &source,
        product.source_size,
        product.source_mtime_ns,
        &mut streamed,
      )
      .unwrap();
    assert_eq!(owned, streamed);
    let raw =
      vorpal_lang_registry::SgLang::Builtin(vorpal_language::SupportLang::Cpp).grep(&source);
    let handed = extractor
      .extract_product_from_root(path.to_str().unwrap(), &raw)
      .unwrap();
    let mut encoded = Vec::new();
    encode_product_into(&handed, &mut encoded);
    assert_eq!(owned, encoded);
    let bad = source.replace("body();", "body()");
    fs::write(&path, &bad).unwrap();
    assert!(
      extractor
        .extract_product(path.to_str().unwrap(), &bad)
        .unwrap()
        .error_nodes
        > 0
    );
    fs::write(&path, &source).unwrap();
    fs::write(
      dir.path().join("proof.h"),
      "#define CHECK() __forceinline\n",
    )
    .unwrap();
    assert!(
      extractor
        .extract_product(path.to_str().unwrap(), &source)
        .unwrap()
        .error_nodes
        > 0
    );
    fs::write(dir.path().join("proof.h"), "#define CHECK int\n").unwrap();
    assert!(
      extractor
        .extract_product(path.to_str().unwrap(), &source)
        .unwrap()
        .error_nodes
        > 0
    );
    assert_eq!(
      extractor.extraction_identity_for_path(path.to_str().unwrap()),
      None
    );
  }
}

#[test]
fn native_array_statement_lists_preserve_following_assignments_and_errors() {
  use vorpal_core::tree_sitter::LanguageExt;
  for newline in ["\n", "\r\n"] {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main.cc");
    let source = "void run(int *data) { CHECK(data[0]) /* following original assignment */\nx0 += 512; after(); }\n#undef CHECK\nvoid ordinary() { CHECK(other()); }\n".replace('\n', newline);
    fs::write(&path, &source).unwrap();
    fs::write(
      dir.path().join("proof.h"),
      "#define CHECK(X) int x0 = SCALE(X); x0 += 1;\n",
    )
    .unwrap();
    let extractor = OutlineExtractor::new()
      .unwrap()
      .with_cpp_macro_compiler(provider::command(dir.path(), &path))
      .unwrap();
    for mode in [
      "array-generator-origin",
      "array-generator-offset",
      "array-generator-length",
      "array-generator-unclosed",
      "array-generator",
    ] {
      fs::write(dir.path().join("mode"), mode).unwrap();
      let product = extractor
        .extract_product(path.to_str().unwrap(), &source)
        .unwrap();
      assert_eq!(
        product.error_nodes == 0,
        mode == "array-generator",
        "{mode}: {}",
        product.error_nodes
      );
    }
    let product = extractor
      .extract_product(path.to_str().unwrap(), &source)
      .unwrap();
    assert_eq!(
      product
        .refs
        .iter()
        .filter(|r| r.kind == 0 && r.name == "CHECK")
        .count(),
      1
    );
    for name in ["after", "other"] {
      let call = product
        .refs
        .iter()
        .find(|r| r.kind == 0 && r.name == name)
        .unwrap();
      assert_eq!(
        &source[call.start as usize..call.end as usize],
        format!("{name}()")
      );
    }
    let mut owned = Vec::new();
    encode_product_into(&product, &mut owned);
    let mut streamed = Vec::new();
    extractor
      .extract_product_encoded(
        path.to_str().unwrap(),
        &source,
        product.source_size,
        product.source_mtime_ns,
        &mut streamed,
      )
      .unwrap();
    assert_eq!(owned, streamed);
    let raw =
      vorpal_lang_registry::SgLang::Builtin(vorpal_language::SupportLang::Cpp).grep(&source);
    let handed = extractor
      .extract_product_from_root(path.to_str().unwrap(), &raw)
      .unwrap();
    let mut encoded = Vec::new();
    encode_product_into(&handed, &mut encoded);
    assert_eq!(owned, encoded);
    for bad in [
      source.replace("after();", "after()"),
      source.replace("CHECK(data[0])", "if(ok) CHECK(data[0])"),
      source.replace("CHECK(data[0])", "object.CHECK(data[0])"),
    ] {
      fs::write(&path, &bad).unwrap();
      assert!(
        extractor
          .extract_product(path.to_str().unwrap(), &bad)
          .unwrap()
          .error_nodes
          > 0,
        "{bad}"
      );
    }
    for (mode, invocation) in [
      ("array-generator-call", "CHECK(data[index()])"),
      ("array-generator-expanding", "CHECK(DISPATCH[0])"),
    ] {
      let bad = source.replace("CHECK(data[0])", invocation);
      fs::write(&path, &bad).unwrap();
      fs::write(dir.path().join("mode"), mode).unwrap();
      assert!(
        extractor
          .extract_product(path.to_str().unwrap(), &bad)
          .unwrap()
          .error_nodes
          > 0
      );
    }
    fs::write(&path, &source).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), source);
  }
}

#[test]
fn native_case_loop_generators_keep_original_bodies_and_reject_wrong_contexts() {
  use vorpal_core::tree_sitter::LanguageExt;
  for newline in ["\n", "\r\n"] {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main.cc");
    let source = "void run() { switch(0) { CHECK(42) /* body */ { body(); } break; } after(); }\n#undef CHECK\nvoid ordinary() { CHECK(other()); }\n".replace('\n', newline);
    fs::write(&path, &source).unwrap();
    fs::write(
      dir.path().join("proof.h"),
      "#define CHECK(x) case x: for(int i=0;i<2;++i)\n",
    )
    .unwrap();
    let extractor = OutlineExtractor::new()
      .unwrap()
      .with_cpp_macro_compiler(provider::command(dir.path(), &path))
      .unwrap();
    for mode in [
      "case-loop-origin",
      "case-loop-unclosed",
      "case-loop-extra",
      "case-loop",
    ] {
      fs::write(dir.path().join("mode"), mode).unwrap();
      let product = extractor
        .extract_product(path.to_str().unwrap(), &source)
        .unwrap();
      assert_eq!(
        product.error_nodes == 0,
        mode == "case-loop",
        "{mode}: {}",
        product.error_nodes
      );
    }
    assert_eq!(
      extractor.extraction_identity_for_path(path.to_str().unwrap()),
      None
    );
    let product = extractor
      .extract_product(path.to_str().unwrap(), &source)
      .unwrap();
    let mut encoded = Vec::new();
    encode_product_into(&product, &mut encoded);
    let mut streamed = Vec::new();
    extractor
      .extract_product_encoded(
        path.to_str().unwrap(),
        &source,
        product.source_size,
        product.source_mtime_ns,
        &mut streamed,
      )
      .unwrap();
    assert_eq!(encoded, streamed);
    let raw =
      vorpal_lang_registry::SgLang::Builtin(vorpal_language::SupportLang::Cpp).grep(&source);
    let handed = extractor
      .extract_product_from_root(path.to_str().unwrap(), &raw)
      .unwrap();
    let mut handed_bytes = Vec::new();
    encode_product_into(&handed, &mut handed_bytes);
    assert_eq!(encoded, handed_bytes);
    assert!(product.refs.iter().any(|r| r.kind == 0 && r.name == "body"));
    assert!(
      product
        .refs
        .iter()
        .any(|r| r.kind == 0 && r.name == "after")
    );
    assert_eq!(
      product
        .refs
        .iter()
        .filter(|r| r.kind == 0 && r.name == "CHECK")
        .count(),
      1
    );
    assert!(!product.items.iter().any(|i| i.entry.name == "proof"));
    for changed in [
      source.replace("body();", "body()"),
      source.replace("switch(0)", "if(true)"),
      source.replace("CHECK(42)", "if(true) CHECK(42)"),
      source.replace("CHECK(42)", "object.CHECK(42)"),
    ] {
      fs::write(&path, &changed).unwrap();
      assert!(
        extractor
          .extract_product(path.to_str().unwrap(), &changed)
          .unwrap()
          .error_nodes
          > 0,
        "{changed}"
      );
    }
  }
}

#[test]
fn native_complete_declaration_generators_keep_original_invocations_and_following_code() {
  use vorpal_core::tree_sitter::LanguageExt;
  for newline in ["\n", "\r\n"] {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main.cc");
    let source = "namespace scope { CHECK(Type)\nvoid following() { after(); } }\n#undef CHECK\nvoid ordinary() { CHECK(other()); }\n".replace('\n', newline);
    fs::write(&path, &source).unwrap();
    fs::write(
      dir.path().join("proof.h"),
      "#define CHECK(x) template<> int storage<x>(); template<> int other<x>();\n",
    )
    .unwrap();
    let extractor = OutlineExtractor::new()
      .unwrap()
      .with_cpp_macro_compiler(provider::command(dir.path(), &path))
      .unwrap();
    for mode in [
      "declaration-list-origin",
      "declaration-list-unclosed",
      "declaration-list-expression",
      "declaration-list",
      "declaration-list-definitions",
    ] {
      fs::write(dir.path().join("mode"), mode).unwrap();
      let product = extractor
        .extract_product(path.to_str().unwrap(), &source)
        .unwrap();
      assert_eq!(
        product.error_nodes == 0,
        matches!(mode, "declaration-list" | "declaration-list-definitions"),
        "{mode}: {}",
        product.error_nodes
      );
      if product.error_nodes == 0 {
        assert!(
          !product
            .items
            .iter()
            .any(|i| ["storage", "other", "Type"].contains(&i.entry.name.as_ref()))
        );
        assert_eq!(
          product
            .refs
            .iter()
            .filter(|r| r.kind == 0 && r.name == "CHECK")
            .count(),
          1
        );
        for name in ["after", "other"] {
          let call = product
            .refs
            .iter()
            .find(|r| r.kind == 0 && r.name == name)
            .unwrap();
          assert_eq!(
            &source[call.start as usize..call.end as usize],
            format!("{name}()")
          );
        }
        let mut owned = Vec::new();
        encode_product_into(&product, &mut owned);
        let mut streamed = Vec::new();
        extractor
          .extract_product_encoded(
            path.to_str().unwrap(),
            &source,
            product.source_size,
            product.source_mtime_ns,
            &mut streamed,
          )
          .unwrap();
        assert_eq!(owned, streamed);
        let raw =
          vorpal_lang_registry::SgLang::Builtin(vorpal_language::SupportLang::Cpp).grep(&source);
        let mut handed = Vec::new();
        encode_product_into(
          &extractor
            .extract_product_from_root(path.to_str().unwrap(), &raw)
            .unwrap(),
          &mut handed,
        );
        assert_eq!(owned, handed);
        assert_eq!(
          extractor.extraction_identity_for_path(path.to_str().unwrap()),
          None
        );
      }
    }
    for damage in [
      source.replace("after();", "after()"),
      source.replace("namespace scope {", "void invalid() {"),
      source.replace("CHECK(Type)", "if (ready) CHECK(Type)"),
    ] {
      fs::write(&path, &damage).unwrap();
      assert!(
        extractor
          .extract_product(path.to_str().unwrap(), &damage)
          .unwrap()
          .error_nodes
          > 0,
        "{damage}"
      );
    }
    fs::write(&path, &source).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), source);
  }
}

#[test]
fn nested_native_numeric_argument_macros_preserve_runtime_calls_and_original_semicolons() {
  for newline in ["\n", "\r\n"] {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main.cc");
    let source = "void run() { CHECK(value() + BUTTON)\nafter(); }\n#undef CHECK\nvoid ordinary() { CHECK(other()); }\n".replace('\n', newline);
    fs::write(&path, &source).unwrap();
    let extractor = OutlineExtractor::new()
      .unwrap()
      .with_cpp_macro_compiler(provider::command(dir.path(), &path))
      .unwrap();
    let header = "#define CHECK(x) if(x) { consume(); }\n#define BUTTON 1\n";
    fs::write(dir.path().join("proof.h"), header).unwrap();
    for mode in [
      "literal-argument-anchor",
      "literal-argument-offset",
      "literal-argument-duplicate",
      "literal-argument",
    ] {
      fs::write(dir.path().join("mode"), mode).unwrap();
      let product = extractor
        .extract_product(path.to_str().unwrap(), &source)
        .unwrap();
      assert_eq!(
        product.error_nodes == 0,
        mode == "literal-argument",
        "{mode}"
      );
      if mode == "literal-argument" {
        for name in ["value", "after", "other"] {
          let call = product
            .refs
            .iter()
            .find(|r| r.kind == 0 && r.name == name)
            .unwrap();
          assert_eq!(
            &source[call.start as usize..call.end as usize],
            format!("{name}()")
          );
        }
        assert!(
          !product
            .refs
            .iter()
            .any(|r| ["BUTTON", "consume"].contains(&r.name.as_str()) && r.kind == 0)
        );
      }
    }
    for replacement in ["sizeof", "(1)", "1 + 2"] {
      fs::write(
        dir.path().join("proof.h"),
        header.replace("BUTTON 1", &format!("BUTTON {replacement}")),
      )
      .unwrap();
      assert!(
        extractor
          .extract_product(path.to_str().unwrap(), &source)
          .unwrap()
          .error_nodes
          > 0
      );
    }
    fs::write(
      dir.path().join("proof.h"),
      "#define CHECK(x) do { consume(x); } while(0)\n#define BUTTON 1\n",
    )
    .unwrap();
    assert!(
      extractor
        .extract_product(path.to_str().unwrap(), &source)
        .unwrap()
        .error_nodes
        > 0
    );
    let terminated = source.replace("CHECK(value() + BUTTON)", "CHECK(value() + BUTTON);");
    fs::write(&path, &terminated).unwrap();
    assert_eq!(
      extractor
        .extract_product(path.to_str().unwrap(), &terminated)
        .unwrap()
        .error_nodes,
      0
    );
    fs::write(&path, &source).unwrap();
    fs::write(
      dir.path().join("proof.h"),
      "#define CHECK(x) { ignored(); }\n#define BUTTON 1\n",
    )
    .unwrap();
    let product = extractor
      .extract_product(path.to_str().unwrap(), &source)
      .unwrap();
    assert_eq!(product.error_nodes, 0);
    assert!(
      !product
        .refs
        .iter()
        .any(|r| r.kind == 0 && r.name == "value")
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), source);
  }
}

#[test]
fn native_function_head_generators_retain_anonymous_original_body_boundaries() {
  for newline in ["\n", "\r\n"] {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main.cc");
    let source = "CHECK(42) { body(); }\n#undef CHECK\nvoid CHECK(int x) { ordinary(); }\nvoid following() { after(); }\n".replace('\n', newline);
    fs::write(&path, &source).unwrap();
    fs::write(
      dir.path().join("proof.h"),
      "#define CHECK(x) void test_##x()\n",
    )
    .unwrap();
    let extractor = OutlineExtractor::new()
      .unwrap()
      .with_cpp_macro_compiler(provider::command(dir.path(), &path))
      .unwrap();
    for mode in [
      "function-prefix-origin",
      "function-prefix-unclosed",
      "function-prefix",
    ] {
      fs::write(dir.path().join("mode"), mode).unwrap();
      let product = extractor
        .extract_product(path.to_str().unwrap(), &source)
        .unwrap();
      assert_eq!(
        product.error_nodes == 0,
        mode == "function-prefix",
        "{mode}"
      );
      if mode == "function-prefix" {
        assert!(!product.items.iter().any(|i| i.entry.name == "test_42"));
        assert_eq!(
          product
            .items
            .iter()
            .filter(|i| i.entry.name == "CHECK")
            .count(),
          1
        );
        for name in ["body", "ordinary", "after"] {
          let call = product
            .refs
            .iter()
            .find(|r| r.kind == 0 && r.name == name)
            .unwrap();
          assert_eq!(
            &source[call.start as usize..call.end as usize],
            format!("{name}()")
          );
        }
      }
    }
    let product = extractor
      .extract_product(path.to_str().unwrap(), &source)
      .unwrap();
    let mut owned = Vec::new();
    encode_product_into(&product, &mut owned);
    let mut streamed = Vec::new();
    extractor
      .extract_product_encoded(
        path.to_str().unwrap(),
        &source,
        product.source_size,
        product.source_mtime_ns,
        &mut streamed,
      )
      .unwrap();
    assert_eq!(owned, streamed);
    use vorpal_core::tree_sitter::LanguageExt;
    let raw =
      vorpal_lang_registry::SgLang::Builtin(vorpal_language::SupportLang::Cpp).grep(&source);
    let handed = extractor
      .extract_product_from_root(path.to_str().unwrap(), &raw)
      .unwrap();
    let mut encoded = Vec::new();
    encode_product_into(&handed, &mut encoded);
    assert_eq!(owned, encoded);
    for damage in [
      source.replace("body();", "body()"),
      source.replace(
        "CHECK(42) { body(); }",
        "void invalid() { CHECK(42) { body(); } }",
      ),
    ] {
      fs::write(&path, &damage).unwrap();
      assert!(
        extractor
          .extract_product(path.to_str().unwrap(), &damage)
          .unwrap()
          .error_nodes
          > 0,
        "{damage}"
      );
    }
    let separated = source.replace("CHECK(42)", "CHECK(42);");
    fs::write(&path, &separated).unwrap();
    let product = extractor
      .extract_product(path.to_str().unwrap(), &separated)
      .unwrap();
    let raw = OutlineExtractor::new()
      .unwrap()
      .extract_product(path.to_str().unwrap(), &separated)
      .unwrap();
    assert_eq!(product.error_nodes, raw.error_nodes);
    fs::write(&path, &source).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), source);
  }
}

#[test]
fn native_x_generators_use_exact_fresh_token_sites_in_direct_blocks() {
  for newline in ["\n", "\r\n"] {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main.cc");
    let source = "void run() { CHECK(DISPATCH)\nafter(); }\n#undef CHECK\nvoid ordinary() { CHECK(other()); }\n".replace('\n', newline);
    fs::write(&path, &source).unwrap();
    fs::write(
      dir.path().join("proof.h"),
      "#define CHECK(X) X(First) X(Second)\n#define DISPATCH(T) if(ready) { consume<T>(); }\n",
    )
    .unwrap();
    let extractor = OutlineExtractor::new()
      .unwrap()
      .with_cpp_macro_compiler(provider::command(dir.path(), &path))
      .unwrap();
    for mode in [
      "x-generator-offset",
      "x-generator-origin",
      "x-generator-length",
      "x-generator-unclosed",
      "x-generator",
    ] {
      fs::write(dir.path().join("mode"), mode).unwrap();
      let product = extractor
        .extract_product(path.to_str().unwrap(), &source)
        .unwrap();
      assert_eq!(product.error_nodes == 0, mode == "x-generator", "{mode}");
      if mode == "x-generator" {
        assert!(
          !product
            .refs
            .iter()
            .any(|r| ["DISPATCH", "first", "second", "consume"].contains(&r.name.as_str()))
        );
        for name in ["after", "other"] {
          let call = product
            .refs
            .iter()
            .find(|r| r.kind == 0 && r.name == name)
            .unwrap();
          assert_eq!(
            &source[call.start as usize..call.end as usize],
            format!("{name}()")
          );
        }
        assert_eq!(
          product
            .refs
            .iter()
            .filter(|r| r.kind == 0 && r.name == "CHECK")
            .count(),
          1
        );
        let mut owned = Vec::new();
        encode_product_into(&product, &mut owned);
        let mut streamed = Vec::new();
        extractor
          .extract_product_encoded(
            path.to_str().unwrap(),
            &source,
            product.source_size,
            product.source_mtime_ns,
            &mut streamed,
          )
          .unwrap();
        assert_eq!(owned, streamed);
        use vorpal_core::tree_sitter::LanguageExt;
        let raw =
          vorpal_lang_registry::SgLang::Builtin(vorpal_language::SupportLang::Cpp).grep(&source);
        let handed = extractor
          .extract_product_from_root(path.to_str().unwrap(), &raw)
          .unwrap();
        let mut encoded = Vec::new();
        encode_product_into(&handed, &mut encoded);
        assert_eq!(owned, encoded);
      }
    }
    assert_eq!(
      extractor.extraction_identity_for_path(path.to_str().unwrap()),
      None
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), source);
    // A generated statement list is not one statement inside a control arm.
    let source = "void run() { if (ready) CHECK(DISPATCH)\nafter(); }\n";
    fs::write(&path, source).unwrap();
    let product = extractor
      .extract_product(path.to_str().unwrap(), source)
      .unwrap();
    assert!(product.error_nodes > 0);
    for invalid in [
      "void run() { CHECK(DISPATCH), after() }\n",
      "void run() { CHECK(DISPATCH)\nafter() }\n",
    ] {
      fs::write(&path, invalid).unwrap();
      let product = extractor
        .extract_product(path.to_str().unwrap(), invalid)
        .unwrap();
      assert!(product.error_nodes > 0);
    }
  }
}

#[test]
fn fresh_native_stringification_and_pasting_keep_original_names_and_arguments() {
  for newline in ["\n", "\r\n"] {
    for pasted in [false, true] {
      let dir = tempfile::tempdir().unwrap();
      let path = dir.path().join("main.cc");
      let invocation = if pasted {
        "CHECK(value)"
      } else {
        "CHECK(value())"
      };
      let source = format!("// GrÃ¼ÃŸe æ—¥æœ¬èªž\nvoid run() {{ {invocation}\nafter(); }}\n#undef CHECK\nvoid CHECK(int); void ordinary() {{ CHECK(other()); }}\nvoid following() {{ later(); }}\n").replace('\n', newline);
      fs::write(&path, &source).unwrap();
      let header = if pasted {
        "#define CHECK(x) try { log(#x); test_##x(); } catch (...) {}\n"
      } else {
        "#define CHECK(x) { log(#x); sink(x); }\n"
      };
      fs::write(dir.path().join("proof.h"), header.replace('\n', newline)).unwrap();
      if pasted {
        fs::write(dir.path().join("mode"), "native-operators").unwrap();
      }
      let env = ExtractionEnv {
        cpp_macro_compiler: Some(provider::command(dir.path(), &path)),
        ..Default::default()
      };
      let product = env
        .extractor(None)
        .unwrap()
        .extract_product(path.to_str().unwrap(), &source)
        .unwrap();
      assert_eq!(product.error_nodes, 0, "pasted={pasted}");
      for name in ["after", "other", "later"] {
        let call = product
          .refs
          .iter()
          .find(|r| r.kind == 0 && r.name == name)
          .unwrap();
        assert_eq!(
          &source[call.start as usize..call.end as usize],
          format!("{name}()")
        );
      }
      assert!(
        !product
          .refs
          .iter()
          .any(|r| ["log", "sink", "test_value"].contains(&r.name.as_str()))
      );
      assert_eq!(
        product
          .refs
          .iter()
          .filter(|r| r.kind == 0 && r.name == "value")
          .count(),
        usize::from(!pasted)
      );
      assert_eq!(
        product
          .refs
          .iter()
          .filter(|r| r.kind == 0 && r.name == "CHECK")
          .count(),
        1
      );
      assert!(product.items.iter().any(|n| n.entry.name == "following"));
      assert_eq!(fs::read_to_string(&path).unwrap(), source);
      assert!(
        OutlineExtractor::new()
          .unwrap()
          .extract_product(path.to_str().unwrap(), &source)
          .unwrap()
          .error_nodes
          > 0
      );
    }
  }
}

#[test]
fn stringification_alone_does_not_turn_argument_text_into_runtime_calls() {
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join("main.cc");
  fs::write(&path, SOURCE).unwrap();
  fs::write(
    dir.path().join("proof.h"),
    "#define CHECK(x) { log(#x); }\n",
  )
  .unwrap();
  let product = OutlineExtractor::new()
    .unwrap()
    .with_cpp_macro_compiler(provider::command(dir.path(), &path))
    .unwrap()
    .extract_product(path.to_str().unwrap(), SOURCE)
    .unwrap();
  assert_eq!(product.error_nodes, 0);
  assert!(
    !product
      .refs
      .iter()
      .any(|r| r.kind == 0 && r.name == "value")
  );
  assert!(
    product
      .refs
      .iter()
      .any(|r| r.kind == 0 && r.name == "after")
  );
  assert!(
    product
      .refs
      .iter()
      .any(|r| r.kind == 0 && r.name == "other")
  );
}

#[test]
fn native_operator_recovery_retains_missing_original_semicolons() {
  for (header, invocation) in [
    (
      "#define CHECK(x) do { log(#x); test_##x(); } while(false)\n",
      "CHECK(value)",
    ),
    (
      "#define CHECK(x) { log(#x); test_##x(); }\n",
      "CHECK(value)\n#undef CHECK\nCHECK(other())",
    ),
  ] {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main.cc");
    let source = format!("void run() {{ {invocation}\nafter(); }}\n");
    fs::write(&path, &source).unwrap();
    fs::write(dir.path().join("proof.h"), header).unwrap();
    fs::write(dir.path().join("mode"), "native-operators").unwrap();
    let product = OutlineExtractor::new()
      .unwrap()
      .with_cpp_macro_compiler(provider::command(dir.path(), &path))
      .unwrap()
      .extract_product(path.to_str().unwrap(), &source)
      .unwrap();
    assert!(product.error_nodes > 0, "{header}");
    assert_eq!(fs::read_to_string(&path).unwrap(), source);
  }
}

#[test]
fn fresh_compiler_products_keep_original_sites_and_never_authorize_replay() {
  for newline in ["\n", "\r\n"] {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main.cc");
    let source = format!(
      "// GrÃ¼ÃŸe æ—¥æœ¬èªž{newline}{}",
      SOURCE.replace('\n', newline)
    );
    fs::write(&path, &source).unwrap();
    fs::write(
      dir.path().join("proof.h"),
      "#define CHECK(x) { sink(x); }\n",
    )
    .unwrap();
    let command = provider::command(dir.path(), &path);
    let env = ExtractionEnv {
      cpp_macro_compiler: Some(command),
      ..Default::default()
    };
    assert!(!env.is_default());
    let extractor = env.extractor(None).unwrap();
    let path = path.to_str().unwrap();
    assert_eq!(extractor.extraction_identity_for_path(path), None);
    let product = extractor.extract_product(path, &source).unwrap();
    assert_eq!(product.error_nodes, 0);
    for name in ["value", "after", "other"] {
      let call = product
        .refs
        .iter()
        .find(|r| r.kind == 0 && r.name == name)
        .unwrap();
      assert_eq!(
        &source[call.start as usize..call.end as usize],
        format!("{name}()")
      );
    }
    let checks: Vec<_> = product
      .refs
      .iter()
      .filter(|r| r.kind == 0 && r.name == "CHECK")
      .collect();
    assert_eq!(checks.len(), 1);
    assert_eq!(
      &source[checks[0].start as usize..checks[0].end as usize],
      "CHECK(other())"
    );
    assert!(!product.refs.iter().any(|r| r.name == "sink"));
    let mut owned = Vec::new();
    encode_product_into(&product, &mut owned);
    let mut streamed = Vec::new();
    extractor
      .extract_product_encoded(
        path,
        &source,
        product.source_size,
        product.source_mtime_ns,
        &mut streamed,
      )
      .unwrap();
    assert_eq!(owned, streamed);
    use vorpal_core::tree_sitter::LanguageExt;
    let raw =
      vorpal_lang_registry::SgLang::Builtin(vorpal_language::SupportLang::Cpp).grep(&source);
    let handed = extractor.extract_product_from_root(path, &raw).unwrap();
    let mut handed_bytes = Vec::new();
    encode_product_into(&handed, &mut handed_bytes);
    assert_eq!(owned, handed_bytes);
    assert_eq!(
      fs::read_to_string(dir.path().join("runs"))
        .unwrap()
        .lines()
        .count(),
      3
    );
    assert_eq!(fs::read_to_string(path).unwrap(), source);
  }
}

#[test]
fn completed_unproven_captures_decline_without_hiding_errors() {
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join("main.cc");
  fs::write(&path, SOURCE).unwrap();
  fs::write(
    dir.path().join("proof.h"),
    "#define CHECK(x) { sink(x); }\n",
  )
  .unwrap();
  let mut command = provider::command(dir.path(), &path);
  command.timeout_seconds = 1;
  let extractor = OutlineExtractor::new()
    .unwrap()
    .with_cpp_macro_compiler(command)
    .unwrap();
  for mode in [
    "context",
    "after",
    "volatile",
    "directive",
    "anchor",
    "callee",
    "header",
    "decline",
  ] {
    fs::write(dir.path().join("mode"), mode).unwrap();
    let product = extractor
      .extract_product(path.to_str().unwrap(), SOURCE)
      .unwrap();
    assert!(product.error_nodes > 0, "{mode}");
    extractor.check_cpp_context_freshness().unwrap();
  }
  fs::write(dir.path().join("mode"), "").unwrap();
  for changed in [false, true, false] {
    fs::write(
      dir.path().join("native-only.h"),
      if changed { "changed" } else { "stable" },
    )
    .unwrap();
    let product = extractor
      .extract_product(path.to_str().unwrap(), SOURCE)
      .unwrap();
    assert_eq!(product.error_nodes == 0, !changed);
  }
  fs::remove_file(dir.path().join("proof.h")).unwrap();
  assert!(extractor.extract_product(path.to_str().unwrap(), SOURCE).is_none());
  assert!(extractor.check_cpp_compiler_failure().is_err());
  assert_eq!(fs::read_to_string(path).unwrap(), SOURCE);
}

#[test]
fn operational_failures_produce_no_owned_streaming_or_scan_product_and_poison_the_session() {
  use vorpal_core::tree_sitter::LanguageExt;
  use vorpal_ingest::cpp_macro_compiler::CompilerFailure;
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join("main.cc");
  fs::write(&path, SOURCE).unwrap();
  fs::write(
    dir.path().join("proof.h"),
    "#define CHECK(x) { sink(x); }\n",
  )
  .unwrap();
  let command = provider::command(dir.path(), &path);
  let baseline = OutlineExtractor::new()
    .unwrap()
    .with_cpp_macro_compiler(command.clone())
    .unwrap()
    .extract_product(path.to_str().unwrap(), SOURCE)
    .unwrap();
  let mut expected = Vec::new();
  encode_product_into(&baseline, &mut expected);
  let root = vorpal_lang_registry::SgLang::Builtin(vorpal_language::SupportLang::Cpp).grep(SOURCE);
  for (mode, failure) in [
    ("missing-provider", CompilerFailure::Start),
    ("unavailable", CompilerFailure::ToolUnavailable),
    ("exit", CompilerFailure::Provider),
    ("timeout", CompilerFailure::Timeout),
    ("volume", CompilerFailure::ResourceLimit),
    ("json", CompilerFailure::Protocol),
    ("stale", CompilerFailure::Protocol),
    ("source", CompilerFailure::Protocol),
    ("incomplete", CompilerFailure::Protocol),
    ("empty-context", CompilerFailure::Protocol),
    ("empty-native-after", CompilerFailure::Protocol),
    ("token-limit", CompilerFailure::ResourceLimit),
    ("missing-response", CompilerFailure::Protocol),
  ] {
    for entry in 0..3 {
      fs::write(dir.path().join("mode"), mode).unwrap();
      let mut command = command.clone();
      command.timeout_seconds = 1;
      if mode == "missing-provider" {
        command.program = dir.path().join("private-secret-missing-program");
      }
      let extractor = OutlineExtractor::new()
        .unwrap()
        .with_cpp_macro_compiler(command)
        .unwrap();
      let mut encoded = Vec::new();
      match entry {
        0 => assert!(
          extractor
            .extract_product(path.to_str().unwrap(), SOURCE)
            .is_none()
        ),
        1 => assert!(
          extractor
            .extract_product_encoded(
              path.to_str().unwrap(),
              SOURCE,
              SOURCE.len() as u64,
              0,
              &mut encoded
            )
            .is_none()
        ),
        _ => assert!(
          extractor
            .extract_product_from_root(path.to_str().unwrap(), &root)
            .is_none()
        ),
      }
      assert!(encoded.is_empty());
      assert_eq!(
        extractor.check_cpp_compiler_failure(),
        Err(failure),
        "{mode}/{entry}"
      );
      let message = extractor.check_cpp_context_freshness().unwrap_err();
      assert_eq!(message, failure.to_string());
      for secret in [
        "private-secret",
        "private-provider-stderr-secret",
        dir.path().to_str().unwrap(),
        SOURCE,
      ] {
        assert!(!message.contains(secret));
      }
      // A repaired provider cannot turn this partial failed session into a KG.
      fs::write(dir.path().join("mode"), "").unwrap();
      assert!(
        extractor
          .extract_product(path.to_str().unwrap(), SOURCE)
          .is_none()
      );
      let restored = OutlineExtractor::new()
        .unwrap()
        .with_cpp_macro_compiler(provider::command(dir.path(), &path))
        .unwrap();
      let product = restored
        .extract_product(path.to_str().unwrap(), SOURCE)
        .unwrap();
      restored.check_cpp_context_freshness().unwrap();
      encode_product_into(&product, &mut encoded);
      assert_eq!(
        encoded, expected,
        "{mode}/{entry}: spans/graph facts changed after restoration"
      );
    }
  }
  assert_eq!(fs::read_to_string(path).unwrap(), SOURCE);
}

#[test]
fn ignored_unevaluated_and_unsupported_macro_arguments_do_not_invent_runtime_calls() {
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join("main.cc");
  let source = SOURCE.replace("CHECK(value())\n", "CHECK(value());\n");
  fs::write(&path, &source).unwrap();
  let extractor = OutlineExtractor::new()
    .unwrap()
    .with_cpp_macro_compiler(provider::command(dir.path(), &path))
    .unwrap();
  for header in [
    "#define CHECK(x) {}\n",
    "#define CHECK(x) { (void)sizeof(x); }\n",
    "#define CHECK(x) #x\n",
  ] {
    fs::write(dir.path().join("proof.h"), header).unwrap();
    let product = extractor
      .extract_product(path.to_str().unwrap(), &source)
      .unwrap();
    assert!(
      !product
        .refs
        .iter()
        .any(|r| r.kind == 0 && r.name == "value"),
      "{header}"
    );
    assert!(
      product
        .refs
        .iter()
        .any(|r| r.kind == 0 && r.name == "after")
    );
    assert!(
      product
        .refs
        .iter()
        .any(|r| r.kind == 0 && r.name == "other")
    );
    assert_eq!(
      product
        .refs
        .iter()
        .filter(|r| r.kind == 0 && r.name == "CHECK")
        .count(),
      1
    );
  }
}

#[test]
fn observed_definition_names_do_not_remove_ordinary_same_name_definitions_after_undef() {
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join("main.cc");
  let source = format!(
    "{SOURCE}\nvoid DECL() {{ generated_body(); }}\n#undef DECL\nvoid DECL(int x) {{ ordinary_body(); }}\n"
  );
  fs::write(&path, &source).unwrap();
  fs::write(
    dir.path().join("proof.h"),
    "#define CHECK(x) { sink(x); }\n",
  )
  .unwrap();
  fs::write(dir.path().join("mode"), "definitions").unwrap();
  let extractor = OutlineExtractor::new()
    .unwrap()
    .with_cpp_macro_compiler(provider::command(dir.path(), &path))
    .unwrap();
  let product = extractor
    .extract_product(path.to_str().unwrap(), &source)
    .unwrap();
  let definitions: Vec<_> = product
    .items
    .iter()
    .filter(|i| i.entry.name == "DECL")
    .collect();
  assert_eq!(definitions.len(), 1);
  assert_eq!(
    &source[definitions[0].entry.range.byte_offset.clone()],
    "void DECL(int x) { ordinary_body(); }"
  );
  assert!(!product.items.iter().any(|i| i.entry.name == "generated"));
}

#[test]
fn timed_out_provider_cannot_leave_preprocessing_descendants_running() {
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join("main.cc");
  fs::write(&path, SOURCE).unwrap();
  fs::write(
    dir.path().join("proof.h"),
    "#define CHECK(x) { sink(x); }\n",
  )
  .unwrap();
  fs::write(dir.path().join("mode"), "descendant").unwrap();
  let mut command = provider::command(dir.path(), &path);
  command.timeout_seconds = 1;
  let extractor = OutlineExtractor::new()
    .unwrap()
    .with_cpp_macro_compiler(command)
    .unwrap();
  assert!(extractor.extract_product(path.to_str().unwrap(), SOURCE).is_none());
  assert_eq!(extractor.check_cpp_compiler_failure(), Err(vorpal_ingest::cpp_macro_compiler::CompilerFailure::Timeout));
  let pid: u32 = fs::read_to_string(dir.path().join("child.pid"))
    .unwrap()
    .parse()
    .unwrap();
  let running = || {
    #[cfg(windows)]
    unsafe {
      use windows_sys::Win32::{
        Foundation::{CloseHandle, STILL_ACTIVE},
        System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
      };
      let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
      if handle.is_null() {
        return false;
      }
      let mut status = 0;
      let active = GetExitCodeProcess(handle, &mut status) != 0 && status == STILL_ACTIVE as u32;
      CloseHandle(handle);
      active
    }
    #[cfg(unix)]
    {
      #[cfg(target_os = "linux")]
      if fs::read_to_string(format!("/proc/{pid}/stat"))
        .is_ok_and(|s| s.split(") ").nth(1).is_some_and(|s| s.starts_with('Z')))
      {
        return false;
      }
      unsafe { libc::kill(pid as i32, 0) == 0 }
    }
  };
  let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
  while running() && std::time::Instant::now() < deadline {
    std::thread::sleep(std::time::Duration::from_millis(10));
  }
  assert!(
    !running(),
    "native preprocessing descendant survived timeout"
  );
}

#[test]
fn selected_compiler_failures_never_fall_back_to_metadata_but_other_files_can() {
  let dir = tempfile::tempdir().unwrap();
  let selected = dir.path().join("selected.cc");
  let other = dir.path().join("other.cc");
  let source = "#include \"proof.h\"\nvoid run() { CHECK(value())\nafter(); }\n";
  fs::write(&selected, source).unwrap();
  fs::write(&other, source).unwrap();
  fs::write(
    dir.path().join("proof.h"),
    "#define CHECK(x) { sink(x); }\n",
  )
  .unwrap();
  fs::write(dir.path().join("mode"), "decline").unwrap();
  let extractor = OutlineExtractor::new()
    .unwrap()
    .with_cpp_macro_recovery(&[])
    .unwrap()
    .with_cpp_macro_compiler(provider::command(dir.path(), &selected))
    .unwrap();
  assert!(
    extractor
      .extract_product(selected.to_str().unwrap(), source)
      .unwrap()
      .error_nodes
      > 0
  );
  assert_eq!(
    extractor
      .extract_product(other.to_str().unwrap(), source)
      .unwrap()
      .error_nodes,
    0
  );
  assert_eq!(
    extractor.extraction_identity_for_path(selected.to_str().unwrap()),
    None
  );
  assert!(
    extractor
      .extraction_identity_for_path(other.to_str().unwrap())
      .is_some()
  );
}

#[test]
fn observed_type_name_expansions_are_not_published_as_original_named_types() {
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join("main.cc");
  let source = format!(
    "{SOURCE}\nstruct TYPE {{ int member; }};\n#undef TYPE\nstruct TYPE {{ int ordinary; }};\n"
  );
  fs::write(&path, &source).unwrap();
  fs::write(
    dir.path().join("proof.h"),
    "#define CHECK(x) { sink(x); }\n",
  )
  .unwrap();
  fs::write(dir.path().join("mode"), "type-definitions").unwrap();
  let extractor = OutlineExtractor::new()
    .unwrap()
    .with_cpp_macro_compiler(provider::command(dir.path(), &path))
    .unwrap();
  let product = extractor
    .extract_product(path.to_str().unwrap(), &source)
    .unwrap();
  let types: Vec<_> = product
    .items
    .iter()
    .filter(|i| i.entry.name == "TYPE")
    .collect();
  assert_eq!(types.len(), 1);
  assert!(source[types[0].entry.range.byte_offset.clone()].contains("ordinary"));
}

#[test]
fn native_annotations_require_exact_empty_or_literal_warning_definitions() {
  use vorpal_language::LanguageExt;
  for newline in ["\n", "\r\n"] {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main.cc");
    let header = "#define CHECK __pragma(warning(push))\n#define EMPTY\n#define HANDLE __pragma(warning(pop))\n".replace('\n', newline);
    let source = "// α\nvoid run() {\nCHECK\nEMPTY\nstatic int value;\nHANDLE\nafter(); }\n#undef CHECK\n#undef EMPTY\n#undef HANDLE\nvoid ordinary() { CHECK(); EMPTY(); HANDLE(); }\nvoid following() { final_call(); }\n".replace('\n', newline);
    fs::write(&path, &source).unwrap();
    fs::write(dir.path().join("proof.h"), &header).unwrap();
    let extractor = OutlineExtractor::new()
      .unwrap()
      .with_cpp_macro_compiler(provider::command(dir.path(), &path))
      .unwrap();
    for mode in [
      "annotation-prefix-origin",
      "annotation-prefix-anchor",
      "annotation-prefix-offset",
      "annotation-prefix-token",
      "annotation-prefix-empty-origin",
      "annotation-prefix",
    ] {
      fs::write(dir.path().join("mode"), mode).unwrap();
      let product = extractor
        .extract_product(path.to_str().unwrap(), &source)
        .unwrap();
      assert_eq!(
        product.error_nodes == 0,
        mode == "annotation-prefix",
        "{mode}"
      );
    }
    let product = extractor
      .extract_product(path.to_str().unwrap(), &source)
      .unwrap();
    for (name, spelling) in [
      ("CHECK", "CHECK()"),
      ("EMPTY", "EMPTY()"),
      ("HANDLE", "HANDLE()"),
      ("after", "after()"),
      ("final_call", "final_call()"),
    ] {
      let calls: Vec<_> = product
        .refs
        .iter()
        .filter(|r| r.kind == 0 && r.name == name)
        .collect();
      assert_eq!(calls.len(), 1, "{name}");
      assert_eq!(
        &source[calls[0].start as usize..calls[0].end as usize],
        spelling
      );
    }
    assert!(product.items.iter().any(|i| i.entry.name == "following"));
    let mut owned = Vec::new();
    encode_product_into(&product, &mut owned);
    let mut streamed = Vec::new();
    extractor
      .extract_product_encoded(
        path.to_str().unwrap(),
        &source,
        product.source_size,
        product.source_mtime_ns,
        &mut streamed,
      )
      .unwrap();
    assert_eq!(owned, streamed);
    let raw =
      vorpal_lang_registry::SgLang::Builtin(vorpal_language::SupportLang::Cpp).grep(&source);
    let handoff = extractor
      .extract_product_from_root(path.to_str().unwrap(), &raw)
      .unwrap();
    let mut encoded = Vec::new();
    encode_product_into(&handoff, &mut encoded);
    assert_eq!(owned, encoded);
    for invalid in [
      source.replace("after();", "after()"),
      source.replace("CHECK();", "CHECK()"),
      source.replace("static int value;", "static int value"),
    ] {
      fs::write(&path, &invalid).unwrap();
      assert!(
        extractor
          .extract_product(path.to_str().unwrap(), &invalid)
          .unwrap()
          .error_nodes
          > 0,
        "{invalid}"
      );
    }
    fs::write(&path, &source).unwrap();
    for invalid_header in [
      header.replace("#define EMPTY", "#define EMPTY 1"),
      header.replace(
        "#define CHECK __pragma(warning(push))",
        "#define CHECK __pragma(warning(disable:4100))",
      ),
      header.replace("#define EMPTY", "#define EMPTY()"),
      header.replace("warning(push)", "warning(OPERAND)"),
    ] {
      fs::write(dir.path().join("proof.h"), invalid_header).unwrap();
      assert!(
        extractor
          .extract_product(path.to_str().unwrap(), &source)
          .unwrap()
          .error_nodes
          > 0
      );
    }
  }
}
