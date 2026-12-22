//! `vorpal-ingest` — the streaming, bounded-memory ingest pipeline (§3.4).
//!
//! Drives `file → read → hash-skip → parse → extract → ingest → seal`. An [`Ingestor`] holds
//! one file's source + parse tree in flight at a time (dropped after each file), so its peak
//! transient memory is `O(largest file)` — and parallel callers fanning [`OutlineExtractor`]
//! across a worker pool (§7.5) are bounded at `O(workers × largest file)` — independent of
//! repo size either way, the property sylk's whole-repo buffer lacked.
//! Parse/extract is decoupled behind [`FileExtractor`]; [`OutlineExtractor`] is the concrete
//! implementation that runs the L0 tree-sitter engine + `vorpal-outline` rules (L1) and feeds the
//! `vorpal-kg` assembler (L3).
//!
//! Content-hash skip (§3.4) is the incremental spine: unchanged file bytes are never re-parsed.
//! A single [`Ingestor`] is a single-writer-per-shard sink (§7.5); scale-out shards it by path.

pub mod cpp_directive_audit;
pub mod cpp_include_context;
#[cfg(feature = "builtin-parser")]
pub mod cpp_include_projection;
pub mod cpp_macro_evidence;
pub mod cpp_macro_freshness;
pub mod cpp_macro_compiler;
#[cfg(feature = "builtin-parser")]
pub mod cpp_macro_recovery;
#[cfg(feature = "builtin-parser")]
pub mod cpp_macro_compiler_audit;
mod tree_cache;
mod walk_reuse;
mod manifest;
pub mod tracked;
mod outline_extractor;
mod packages;
pub mod refspec_config;
mod pack;
mod pipeline;
mod product;
mod references;
pub use references::{call_callee_field, call_kinds, is_leaf_kind};
mod retained;
mod selfcheck;
pub mod requests;
pub use requests::RequestReport;
pub mod signature;
pub mod similar;
pub use similar::{SigRow, SimilarReport};
mod scoped;
pub use scoped::{
  DirtyFileInput, ProductSource, ScopedFileInput, ScopedOutcome, SimilarRepair,
  affected_def_names, def_kinds_of, resolve_defs_changed, scoped_resolve_file,
  scoped_resolve_files, scoped_similar_repair, similar_pairs_of_kg,
  views_defs_changed_reject, views_defs_stable_reject,
};
pub mod typefacts;

pub use manifest::{FileStat, Manifest};
pub use vorpal_outline::model::{DefinitionSourceContext, OutlineItem, SourceContextInput};
pub use outline_extractor::{OutlineExtractor, ParsedRoot, RuleSource};

/// An explicit original C++ root and the genuine text includes parsed in its context.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CppTextualIncludeContext {
  pub root: std::path::PathBuf,
  pub includes: Vec<std::path::PathBuf>,
}

/// The extraction environment an index build runs under (F-M3): everything beyond the bundled
/// defaults that shapes what extraction sees. The default environment keeps the bundled
/// behavior; configured contexts use fresh physical products and their own rules identity.
#[derive(Debug, Clone, Default)]
pub struct ExtractionEnv {
  /// Extra outline-rule documents, each labeled by a stable machine-independent origin.
  pub outline_sources: Vec<RuleSource>,
  /// Serialized reference-extraction specs (F-M4), same labeling contract. Each document names
  /// its language; kinds resolve under the strict policy (typos fail registration, loudly).
  pub ref_spec_sources: Vec<RuleSource>,
  /// Extraction canaries for dynamic languages — the same trust gate builtin languages get
  /// from the compiled-in canary table. A dynamic language extracting without one is reported
  /// as unverified on every build, never silently trusted.
  pub canaries: Vec<DynamicCanary>,
  /// The project's `languageInjections` configuration, serialized (C3a): it shapes what the
  /// index extracts from host files, so its exact bytes fold into the rules digest — editing
  /// an injection rule re-keys products like editing an outline rule does.
  pub injection_config: Option<RuleSource>,
  /// Opt-in proof-backed C++ statement recovery. `Some([])` enables local
  /// quoted includes; additional roots are searched in the given order.
  pub cpp_macro_include_roots: Option<Vec<std::path::PathBuf>>,
  /// Explicit genuine textual includes; snapshots are fresh for each build, never replayed.
  pub cpp_textual_include_contexts: Vec<CppTextualIncludeContext>,
  /// Trusted fresh native compiler driver. No compiler products replay; watched
  /// MCP queries must refresh through this exact environment every time.
  pub cpp_macro_compiler: Option<cpp_macro_compiler::CompilerCommand>,
  /// Optional ephemeral input observations for a running MCP server. These do
  /// not change extraction identity or serialize proof into products.
  pub cpp_macro_freshness: Option<std::sync::Arc<cpp_macro_freshness::MacroFreshness>>,
}

/// One dynamic language's extraction canary: `source` is extracted as `path` and must yield at
/// least `min_items` outline items and `min_refs` references.
#[derive(Debug, Clone)]
pub struct DynamicCanary {
  pub lang: String,
  pub path: String,
  pub source: String,
  pub min_items: usize,
  pub min_refs: usize,
}

impl ExtractionEnv {
  /// Whether this is byte-for-byte the bundled behavior (no custom rules, specs, canaries,
  /// or injection config). Retained fast paths that re-extract with the bundled extractor
  /// (the daemon's serve-immediately probe and live overlay) key off this: a custom
  /// environment falls through to the full env-aware pipeline instead of silently
  /// extracting under the wrong rules.
  pub fn is_default(&self) -> bool {
    self.outline_sources.is_empty()
      && self.ref_spec_sources.is_empty()
      && self.canaries.is_empty()
      && self.injection_config.is_none()
      && self.cpp_macro_include_roots.is_none()
      && self.cpp_macro_compiler.is_none()
      && self.cpp_textual_include_contexts.is_empty()
  }

  /// The extractor this environment describes. Languages named by the sources must already be
  /// registered — dlopen is the caller's job (a one-shot at startup), never extraction's.
  /// `identity_root`: the canonicalized tree root the build's durable ids are relative to.
  pub fn extractor(&self, identity_root: Option<&str>) -> Result<OutlineExtractor, String> {
    let extractor = OutlineExtractor::with_env(
      &self.outline_sources,
      &self.ref_spec_sources,
      self.injection_config.as_ref(),
    )?;
    let extractor = match &self.cpp_macro_include_roots {
      Some(roots) => extractor.with_cpp_macro_recovery(roots).map(|mut extractor| {
        extractor.cpp_macro_freshness = self.cpp_macro_freshness.clone();
        extractor
      }),
      None => Ok(extractor),
    }?;
    let extractor = match &self.cpp_macro_compiler {
      Some(command) => extractor.with_cpp_macro_compiler(command.clone()),
      None => Ok(extractor),
    }?;
    extractor.with_cpp_textual_include_contexts(&self.cpp_textual_include_contexts, identity_root)
  }

  /// Dynamic languages this environment extracts but does not canary-verify — computed against
  /// what the extractor actually compiled, sorted, deduped. Empty for the default environment.
  pub fn unverified_langs(&self, extractor: &OutlineExtractor) -> Vec<String> {
    let verified: std::collections::HashSet<&str> =
      self.canaries.iter().map(|c| c.lang.as_str()).collect();
    extractor
      .dynamic_langs()
      .into_iter()
      .filter(|lang| !verified.contains(lang.as_str()))
      .collect()
  }
}
pub use selfcheck::{
  verify_default_extraction, verify_env_extraction, verify_extraction,
  verify_extraction_for_manifest,
};
pub use pack::{
  BucketMeta, PACK_DIR, PACK_TOC, PackFormat, PackMsg, PackReader, PackWriter, bucket_count_for,
  bucket_file_name, is_pack_member, splice_toc_digest,
};
pub use retained::{CanonicalOrder, RetainedIndex};
pub use pipeline::{
  ByteBudget, ExtractScratch, FileExtractor, FileOutcome, IngestStats, Ingestor, StreamStats,
  PairingHandle, StreamWork, apply_products_sharded, link_writer, link_writer_spilled,
  link_writer_spilled_with_flows, release_freed_pages, retain_dirty_pages_for_batch_run,
  spawn_sig_pairing,
  stream_apply, stream_apply_with_fresh, stream_apply_spilled, stream_apply_spilled_with_priority,
};
pub use product::{
  BARE_FORM_TAG, CALL_REF_TAG, Cuts, MAX_PRODUCT_CUTS, RefRow, RefRows, peek_product_cuts, peek_product_refs, refform_tag, refkind_tag,
  FileProduct, ProductRef, ProductRequest, ProductSignature, ProductStats, ProductView, RefView,
  RequestView, SignatureView, cache_file_name, decode_product,
  decode_product_view, encode_product_into, load_product, peek_product_digest,
  peek_product_error_bytes, peek_product_error_nodes, peek_product_grammar_digest,
  peek_product_stamps, peek_product_swallows, save_product,
  save_product_with,
  validate_product,
};
pub use vorpal_kg::{Kg, KgWriter, NodeDef, NodeId, SymbolKind};
pub use vorpal_resolve::{
  Confidence, RefKind, Reference, ResolutionGrade, RESOLUTION_RULES_VERSION, ResolveReason, ResolveStats, Resolver, REACH_GRAPH_FILE, ReachGraph,
};
pub use vorpal_resolve::Interner;

/// The grammar-generation digest for the language of `path`, or `None` if the path maps to no
/// supported language. The product-cache replay gate compares this against the digest a cached
/// product was stamped with, so editing a grammar invalidates exactly its language's products.
/// Diagnostic (see the `snapshot_mass` example): extract `path` three times through the
/// tree cache so a walk snapshot is captured, then report its resident mass against the
/// source size — the numbers that size the cache budget policy.
pub fn snapshot_mass_probe(path: &str, source: &str) -> Option<String> {
  let extractor = OutlineExtractor::new().ok()?;
  for _ in 0..3 {
    extractor.extract_product(path, source)?;
  }
  let product = extractor.extract_product(path, source)?;
  let Some((bytes, rows, items)) = tree_cache::snapshot_stats(path) else {
    return Some(format!(
      "NO SNAPSHOT (error_nodes {}, items {}, refs {})",
      product.error_nodes,
      product.items.len(),
      product.refs.len(),
    ));
  };
  Some(format!(
    "source {} B, snapshot {} B ({:.1}x), pending rows {}, items {}",
    source.len(),
    bytes,
    bytes as f64 / source.len() as f64,
    rows,
    items,
  ))
}

pub fn grammar_digest_for_path(path: &str) -> Option<u64> {
  vorpal_lang_registry::from_path(std::path::Path::new(path)).and_then(grammar_generation_for)
}

/// The grammar-generation identity of `lang` as an extraction HOST (C3a): its own digest,
/// folded with the digests of every language it can inject (sorted by name — registration
/// order can never perturb it). A language with no injections keeps its bare digest, so the
/// 40+ non-host languages' identities are untouched by the injection machinery. The injectable
/// set is the runtime one (builtin + any registered `languageInjections`); the custom half of
/// that configuration is additionally folded into the rules digest by the extraction
/// environment, so editing it re-keys products even though this per-language fold cannot see
/// which rule changed.
pub fn grammar_generation_for(lang: SgLang) -> Option<u64> {
  use vorpal_language::LanguageExt;
  let base = vorpal_lang_registry::grammar_digest(lang)?;
  let Some(injectables) = lang.injectable_languages() else {
    return Some(base);
  };
  let mut entries: Vec<(String, u64)> = injectables
    .iter()
    .filter_map(|name| name.parse::<SgLang>().ok())
    .filter_map(|sub| vorpal_lang_registry::grammar_digest(sub).map(|d| (sub.to_string(), d)))
    .collect();
  if entries.is_empty() {
    return Some(base);
  }
  entries.sort_unstable();
  entries.dedup();
  let mut h = xxhash_rust::xxh3::Xxh3::new();
  h.update(&base.to_le_bytes());
  for (name, digest) in &entries {
    h.update(name.as_bytes());
    h.update(&[0]);
    h.update(&digest.to_le_bytes());
  }
  Some(h.digest())
}

/// The full extraction-identity a product is keyed on: its language's grammar generation folded
/// with the rules and capture-policy versions that extracted it. Changes to parser, rules
/// or capture semantics re-key stale products without changing the near-clone seed. Returns `None`
/// when the path maps to no supported language.
pub fn extraction_identity_for_path(path: &str, rules_digest: u64) -> Option<u64> {
  grammar_digest_for_path(path).map(|g| extraction_identity(g, rules_digest))
}

/// Combine a grammar digest and a rules digest into one product-identity digest (order-fixed
/// xxh3, so it never accidentally cancels the way a XOR could).
pub fn extraction_identity(grammar_digest: u64, rules_digest: u64) -> u64 {
  // Six identity inputs: the grammar generation, the rules digest, the typefacts table
  // version, signature and reference capture versions — editing semantics re-keys products
  // with no format bump — and the product format version itself, so a format bump on an
  // UNCHANGED tree still moves the manifest's stamp: the whole-tree fast path declines and
  // the tree rebuilds once (rebuild is the migration). Before this fold a bump that only
  // added a section (v21 cuts) left unchanged trees serving the old shape indefinitely.
  let mut buf = [0u8; 36];
  buf[..8].copy_from_slice(&grammar_digest.to_le_bytes());
  buf[8..16].copy_from_slice(&rules_digest.to_le_bytes());
  buf[16..24].copy_from_slice(&typefacts::TYPEFACTS_VERSION.to_le_bytes());
  buf[24..28].copy_from_slice(&signature::SIGNATURE_VERSION.to_le_bytes()[..4]);
  buf[28..32].copy_from_slice(&product::PRODUCT_FORMAT_VERSION.to_le_bytes());
  buf[32..].copy_from_slice(&references::REFERENCE_CAPTURE_VERSION.to_le_bytes());
  xxhash_rust::xxh3::xxh3_64(&buf)
}

/// A single digest over the whole runtime language universe — builtins plus any registered
/// dynamic grammars — the coarse stamp the whole-tree fast path records in the manifest, so a
/// change to any grammar forces a re-index (which then re-parses, via
/// [`grammar_digest_for_path`], only the files whose language actually changed). Sorted-fold
/// formula (v2): registration order can never perturb it.
pub fn global_grammar_stamp() -> u64 {
  let base = vorpal_lang_registry::global_grammar_stamp();
  // Injection hosts (C3a): a host language's extraction identity folds the grammars it can
  // inject, so the whole-tree stamp must see that fold too — otherwise turning injections on
  // (or changing an injected grammar) would leave the fast path serving pre-injection
  // products until an unrelated edit. Only hosts whose folded identity differs from their
  // bare digest contribute; for everything else this is exactly the registry stamp.
  let mut hosts: Vec<(String, u64)> = SgLang::all_langs()
    .into_iter()
    .filter_map(|lang| {
      let bare = vorpal_lang_registry::grammar_digest(lang)?;
      let generation = grammar_generation_for(lang)?;
      (generation != bare).then(|| (lang.to_string(), generation))
    })
    .collect();
  if hosts.is_empty() {
    return base;
  }
  hosts.sort_unstable();
  let mut h = xxhash_rust::xxh3::Xxh3::new();
  h.update(&base.to_le_bytes());
  for (name, generation) in &hosts {
    h.update(name.as_bytes());
    h.update(&[0]);
    h.update(&generation.to_le_bytes());
  }
  h.digest()
}

/// Whether `lang` has reference-extraction semantics (calls/imports/types) — pure-structural
/// languages (CSS, HTML, JSON, Markdown, YAML) do not. Public so the language matrix can be
/// generated from code truth instead of a hand-maintained list.
pub fn has_reference_extraction(lang: impl Into<SgLang>) -> bool {
  references::ref_spec(lang.into()).is_some()
}

pub use vorpal_lang_registry::SgLang;
pub use vorpal_language::SupportLang;

/// The canonical language name for a user-supplied alias (`"ts"` → `"TypeScript"`), or `None`
/// for an unknown language — the shared vocabulary of search-filter `lang` arguments.
pub fn canonical_language(name: &str) -> Option<String> {
  name
    .parse::<SgLang>()
    .ok()
    .map(|lang| lang.to_string())
}

/// The canonical language name `path` maps to by extension, or `None` for unsupported paths.
pub fn language_name_of(path: &str) -> Option<String> {
  vorpal_lang_registry::from_path(std::path::Path::new(path)).map(|lang| lang.to_string())
}

#[cfg(all(test, feature = "builtin-parser"))]
mod extraction_identity_tests {
  use vorpal_core::Language;
  #[test]
  fn reference_capture_migrates_legacy_products_without_changing_parser_seed() {
    for path in ["capture.cc", "capture.rs"] {
      let grammar = super::grammar_digest_for_path(path).unwrap();
      let rules = super::OutlineExtractor::new().unwrap().rules_digest();
      // The pre-reference-policy cache contract used exactly these 32 bytes.
      let mut legacy = [0u8; 32];
      legacy[..8].copy_from_slice(&grammar.to_le_bytes());
      legacy[8..16].copy_from_slice(&rules.to_le_bytes());
      legacy[16..24].copy_from_slice(&super::typefacts::TYPEFACTS_VERSION.to_le_bytes());
      legacy[24..28].copy_from_slice(&super::signature::SIGNATURE_VERSION.to_le_bytes()[..4]);
      legacy[28..].copy_from_slice(&super::product::PRODUCT_FORMAT_VERSION.to_le_bytes());
      assert_ne!(
        super::extraction_identity(grammar, rules),
        xxhash_rust::xxh3::xxh3_64(&legacy)
      );
      assert_eq!(
        super::extraction_identity_for_path(path, rules),
        Some(super::extraction_identity(grammar, rules))
      );
      let lang = super::SgLang::from_path(path).unwrap();
      assert_eq!(
        super::grammar_generation_for(lang),
        vorpal_lang_registry::grammar_digest(lang)
      );
    }
  }
}
