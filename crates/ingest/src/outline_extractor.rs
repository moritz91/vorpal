//! The concrete engine-backed extractor: L0 tree-sitter parse → L1 outline rules (§3.1).

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use rayon::prelude::*;
use vorpal_core::Language;
#[cfg(feature = "builtin-parser")]
use vorpal_core::tree_sitter::LanguageExt;
use vorpal_kg::KgWriter;
use vorpal_lang_registry::SgLang;

/// A parsed source root — ast-grep's document over the tree-sitter tree, exactly what the
/// extractor's own parsers produce and what the scan's rule matcher holds for a visited file.
pub type ParsedRoot = vorpal_core::Vorpal<vorpal_core::tree_sitter::StrDoc<SgLang>>;
use vorpal_outline::DEFAULT_OUTLINE_RULES;
use vorpal_outline::combined_extractor::CombinedExtractors;
use vorpal_outline::extractor::{SerializableOutlineRule, parse_outline_rules};
use vorpal_outline::model::OutlineItem;

use vorpal_kg::NodeId;
use vorpal_resolve::Reference;

use crate::pipeline::FileExtractor;
use crate::product::{self, FileProduct, ProductRef};
use crate::references::{extract_references_with_facts, ref_spec, resolved_ref_spec};

#[derive(Clone, Copy)]
struct MacroProofContext<'a> {
  dependency: u64,
  errors: &'a [std::ops::Range<usize>],
  calls: &'a [std::ops::Range<usize>],
  definition_sites: &'a [std::ops::Range<usize>],
}

type LangExtractors = HashMap<SgLang, CombinedExtractors<SgLang>>;
type ReceiverTyping<'a> = Option<(&'a str, crate::typefacts::BindOrigin)>;

/// The rule set behind an extractor.
///
/// `Eager` compiles everything at construction — user-supplied sources keep it
/// so validation fails loudly where the rules were provided. `Lazy` holds the
/// BUNDLED docs bucketed per language (zero-copy `&'static` slices out of
/// `DEFAULT_OUTLINE_RULES`) and serde-parses + matcher-compiles a language on
/// FIRST USE: the ledger measured the eager all-49 compile at 158,737
/// allocations / 44 MB per run — about half of a small repo's entire
/// allocation bill — while a typical tree touches a handful of languages.
/// Bundled-rule compilability is pinned by the outline crate's CI test, so
/// deferring it loses no validation in practice; a (theoretically unreachable)
/// lazy compile failure reports loudly and disables that language's outline
/// rules for the run rather than faking anything.
pub(crate) enum ExtractorSet {
  Eager(LangExtractors),
  Lazy {
    docs: HashMap<SgLang, Vec<&'static str>>,
    compiled: HashMap<SgLang, OnceLock<Option<CombinedExtractors<SgLang>>>>,
  },
}

impl ExtractorSet {
  fn get(&self, lang: SgLang) -> Option<&CombinedExtractors<SgLang>> {
    match self {
      ExtractorSet::Eager(map) => map.get(&lang),
      ExtractorSet::Lazy { docs, compiled } => compiled
        .get(&lang)?
        .get_or_init(|| {
          let mut rules: Vec<SerializableOutlineRule<SgLang>> = Vec::new();
          for doc in docs.get(&lang)? {
            match parse_outline_rules::<SgLang>(doc) {
              Ok(parsed) => rules.extend(parsed),
              Err(err) => {
                eprintln!(
                  "vorpal: bundled outline rules for {lang} failed to parse: {err} \
                   (outline extraction for this language is disabled this run)"
                );
                return None;
              }
            }
          }
          match CombinedExtractors::try_from(rules, &Default::default()) {
            Ok(combined) => Some(combined),
            Err(err) => {
              eprintln!(
                "vorpal: bundled outline rules for {lang} failed to compile: {err} \
                 (outline extraction for this language is disabled this run)"
              );
              None
            }
          }
        })
        .as_ref(),
    }
  }

  fn contains(&self, lang: SgLang) -> bool {
    match self {
      ExtractorSet::Eager(map) => map.contains_key(&lang),
      ExtractorSet::Lazy { docs, .. } => docs.contains_key(&lang),
    }
  }

  fn count(&self) -> usize {
    match self {
      ExtractorSet::Eager(map) => map.len(),
      ExtractorSet::Lazy { docs, .. } => docs.len(),
    }
  }

  fn langs(&self) -> Vec<SgLang> {
    match self {
      ExtractorSet::Eager(map) => map.keys().copied().collect(),
      ExtractorSet::Lazy { docs, .. } => docs.keys().copied().collect(),
    }
  }
}

/// Bucket the bundled rule docs per language by their top-level `language:`
/// line — a raw string scan, no serde, no copies. `None` (a doc without a
/// parseable language line — impossible for the shipped set, pinned by tests)
/// sends the caller to the eager path, so laziness can never drop a rule.
fn bucket_default_docs() -> Option<HashMap<SgLang, Vec<&'static str>>> {
  bucket_docs(DEFAULT_OUTLINE_RULES)
}

fn bucket_docs(rules: &str) -> Option<HashMap<SgLang, Vec<&str>>> {
  let mut buckets: HashMap<SgLang, Vec<&str>> = HashMap::new();
  // Split before the marker's line ending so both LF and CRLF checkouts work.
  for doc in rules.split("\n---") {
    if doc.trim().is_empty() {
      continue;
    }
    let lang_text = doc
      .lines()
      .find_map(|line| line.strip_prefix("language:"))?
      .trim();
    let lang: SgLang = lang_text.parse().ok()?;
    // Slim builds: rules for disabled grammars never compile (mirrors
    // `compile_groups`' gate exactly).
    if !lang.is_enabled() {
      continue;
    }
    buckets.entry(lang).or_default().push(doc);
  }
  Some(buckets)
}

/// The default rule set, shared process-wide — lazily compiled per language
/// (see [`ExtractorSet`]); falls back to one eager compile if bucketing cannot
/// attribute every doc.
static DEFAULT_EXTRACTORS: OnceLock<Result<Arc<ExtractorSet>, String>> = OnceLock::new();

/// Compiles the bundled outline rules into one [`CombinedExtractors`] per language and runs them
/// against parsed files. Language is chosen from the file extension (§3.1 "all languages").
pub struct OutlineExtractor {
  by_lang: Arc<ExtractorSet>,
  /// Reference-extraction specs supplied as data (F-M4): dynamic languages, or a user override
  /// for a builtin. Consulted before the builtin const table, so a data spec wins for its
  /// language — identity-correct because the spec source is folded into the rules digest.
  dynamic_specs: HashMap<SgLang, crate::references::ResolvedRefSpec>,
  /// Digest of the exact outline-rule source this extractor was compiled from. Folded into each
  /// product's identity so editing an extraction rule invalidates products it produced — the
  /// grammar digest alone cannot see a rule change.
  rules_digest: u64,
  cpp_macro_roots: Option<Vec<std::path::PathBuf>>,
  #[cfg(feature = "builtin-parser")]
  cpp_textual_contexts: Vec<PreparedIncludeContext>,
  cpp_macro_compiler: Option<crate::cpp_macro_compiler::CompilerCommand>,
  // Sticky for this extraction session, including parallel workers. A failed
  // capture cannot become a skipped/raw product and later publish a partial KG.
  cpp_compiler_failure: OnceLock<crate::cpp_macro_compiler::CompilerFailure>,
  pub(crate) cpp_macro_freshness: Option<Arc<crate::cpp_macro_freshness::MacroFreshness>>,
}


/// The owning finish: one copy of every borrowed name/qualifier into the detachable
/// product (shared by the public entry and the tree-cache oracle seam).
pub(crate) fn product_from_parts(parts: product::ExtractedParts<'_>) -> FileProduct {
  FileProduct {
      version: product::PRODUCT_FORMAT_VERSION,
      // The never-matching default stamp: persisting callers stat the source and stamp the
      // product; an unstamped product can never replay. The content digest is stamped from
      // the exact bytes extraction saw — the identity staged validation trusts.
      source_size: 0,
      source_mtime_ns: 0,
      source_xxh3: parts.source_xxh3,
      grammar_digest: parts.grammar_digest,
      error_nodes: parts.error_nodes,
      error_bytes: parts.error_bytes,
      error_spans: parts.error_spans,
      swallows: parts.swallows,
      cuts: parts.cuts,
      items: parts.items.into_iter().map(product::own_item).collect(),
      // The batch-path ownership point: names/qualifiers rode through extraction as borrows
      // of `source`; they are copied exactly once, here, into the detachable product.
      refs: parts
        .refs
        .into_iter()
        .map(|r| ProductRef {
          from_entity_index: r.from_entity_index,
          source_context: None,
          name: r.name.into_owned(),
          kind: r.kind,
          start: r.start,
          end: r.end,
          qualifier: r.qualifier.map(Cow::into_owned),
          form: r.form,
          alias: r.alias.map(Cow::into_owned),
          receiver_type: r.receiver_type.map(str::to_string),
          receiver_type_origin: r.receiver_type_origin,
          call_shape: r.call_shape,
          receiver: r.receiver.map(Cow::into_owned),
          args: r
            .args
            .into_iter()
            .map(|arg| product::ProductArg {
              index: arg.index,
              class: arg.class as u8,
              kw_name: arg.kw_name.map(Cow::into_owned),
              expr: arg.expr.map(Cow::into_owned),
            })
            .collect(),
        })
        .collect(),
      entity_params: parts
        .entity_params
        .into_iter()
        .map(|(entity, params)| {
          (
            entity,
            params
              .into_iter()
              .map(|(name, ty)| (name.to_string(), ty.map(str::to_string)))
              .collect(),
          )
        })
        .collect(),
      returns: parts
        .returns
        .into_iter()
        .map(|(name, ret)| (name.to_string(), ret.to_string()))
        .collect(),
      signatures: parts.signatures,
      requests: parts
        .requests
        .into_iter()
        .map(|r| product::ProductRequest {
          from_entity_index: r.from.raw() as u32,
          method: r.method,
          path: r.path.into_owned(),
          start: r.start,
          end: r.end,
        })
        .collect(),
    }
}

#[cfg(feature = "builtin-parser")]
struct PreparedIncludeContext {
  context: crate::cpp_include_context::IncludeContext,
  products: HashMap<String, FileProduct>,
}

#[cfg(feature = "builtin-parser")]
impl PreparedIncludeContext {
  fn product(&self, path: &str, source: &str) -> Option<FileProduct> {
    let physical = std::fs::canonicalize(path).ok()?;
    let input = self.context.files.iter().find(|file| file.path == physical)?;
    if input.source != source || !self.context.is_current() { return None; }
    self.products.get(physical.to_str()?).cloned()
  }
}

impl OutlineExtractor {
  /// Prepare one fresh common parse per explicit group. Actual input paths must
  /// be unique across groups; every physical file must later be present in the
  /// manifest. No context snapshot authorizes persistent product/tree replay.
  /// `identity_root`: the canonicalized tree root of the build, which the owners' durable ids
  /// are relative to (as the writer's are; `None` for paths already relative).
  pub fn with_cpp_textual_include_contexts(mut self, groups: &[crate::CppTextualIncludeContext], identity_root: Option<&str>) -> Result<Self, String> {
    if groups.is_empty() { return Ok(self); }
    #[cfg(not(feature = "builtin-parser"))]
    { let _ = (&mut self, identity_root); Err("textual C++ includes require builtin-parser".into()) }
    #[cfg(feature = "builtin-parser")]
    {
      if !self.cpp_textual_contexts.is_empty() { return Err("textual include contexts already configured".into()); }
      let mut paths = std::collections::HashSet::new();
      let mut hash = xxhash_rust::xxh3::Xxh3::new();
      hash.update(b"vorpal-cpp-textual-context-config-v1\0");
      hash.update(&self.rules_digest.to_le_bytes());
      hash.update(&serde_json::to_vec(groups).map_err(|err| err.to_string())?);
      self.rules_digest = hash.digest();
      for group in groups {
        let context = crate::cpp_include_context::audit_context(&group.root, &group.includes).map_err(|err| err.to_string())?;
        for file in &context.files {
          if !paths.insert(file.path.clone()) { return Err("one physical source belongs to multiple textual include contexts".into()); }
          if SgLang::from_path(&file.path) != Some(SgLang::Builtin(vorpal_language::SupportLang::Cpp)) {
            return Err("textual include contexts require C++ source paths".into());
          }
        }
        let report = self.project_include_context(&context).map_err(|err| err.to_string())?;
        let products = crate::cpp_include_projection::physical_products(&context, report, identity_root).map_err(|err| err.to_string())?;
        self.cpp_textual_contexts.push(PreparedIncludeContext { context, products });
      }
      self.check_cpp_context_freshness()?;
      Ok(self)
    }
  }

  pub fn cpp_textual_contexts_enabled(&self) -> bool {
    #[cfg(feature = "builtin-parser")] { !self.cpp_textual_contexts.is_empty() }
    #[cfg(not(feature = "builtin-parser"))] { false }
  }

  #[cfg(feature = "builtin-parser")]
  fn textual_context_for(&self, path: &str) -> Option<&PreparedIncludeContext> {
    if self.cpp_textual_contexts.is_empty() { return None; }
    let physical = std::fs::canonicalize(path).ok()?;
    self.cpp_textual_contexts.iter().find(|context| context.context.files.iter().any(|file| file.path == physical))
  }

  #[cfg(not(feature = "builtin-parser"))]
  fn textual_context_for(&self, _path: &str) -> Option<()> { None }

  pub fn check_cpp_context_freshness(&self) -> Result<(), String> {
    self.check_cpp_compiler_failure().map_err(|failure| failure.to_string())?;
    #[cfg(feature = "builtin-parser")]
    if self.cpp_textual_contexts.iter().any(|context| !context.context.is_current()) {
      return Err("textual include inputs changed during indexing; retry the build".into());
    }
    Ok(())
  }

  /// Check before consuming/persisting products from this extraction session.
  /// Operational capture failures produce no product and remain sticky. Retry
  /// with a new extractor so a partial failed session cannot be published.
  pub fn check_cpp_compiler_failure(&self) -> Result<(), crate::cpp_macro_compiler::CompilerFailure> {
    match self.cpp_compiler_failure.get() {
      Some(failure) => Err(*failure),
      None => Ok(()),
    }
  }

  /// Exact prepared inputs for the live build's deferred commit gate. No trees
  /// or parser context escape into that background persistence tail.
  pub fn cpp_context_input_manifests(&self) -> Vec<Vec<crate::SourceContextInput>> {
    #[cfg(feature = "builtin-parser")]
    { self.cpp_textual_contexts.iter().map(|group| group.context.files.iter().map(|file| crate::SourceContextInput {
      path: file.path.to_str().expect("validated UTF-8 input").into(),
      digest: xxhash_rust::xxh3::xxh3_64(file.source.as_bytes()),
    }).collect()).collect() }
    #[cfg(not(feature = "builtin-parser"))] { Vec::new() }
  }

  pub fn validate_cpp_context_manifest(&self, paths: impl Iterator<Item = impl AsRef<std::path::Path>>) -> Result<(), String> {
    #[cfg(feature = "builtin-parser")]
    if !self.cpp_textual_contexts.is_empty() {
      let indexed: std::collections::HashSet<_> = paths.filter_map(|path| std::fs::canonicalize(path).ok()).collect();
      if self.cpp_textual_contexts.iter().flat_map(|context| &context.context.files).any(|file| !indexed.contains(&file.path)) {
        return Err("every selected textual include and its root must be indexed; a missing/ignored/external input cannot contribute hidden definitions".into());
      }
    }
    #[cfg(not(feature = "builtin-parser"))] let _ = paths;
    Ok(())
  }

  /// The built-in outline rule set (`DEFAULT_OUTLINE_RULES`), compiled once per process.
  pub fn new() -> Result<Self, String> {
    let by_lang = DEFAULT_EXTRACTORS
      .get_or_init(|| match bucket_default_docs() {
        Some(docs) => {
          let compiled = docs.keys().map(|&lang| (lang, OnceLock::new())).collect();
          Ok(Arc::new(ExtractorSet::Lazy { docs, compiled }))
        }
        None => compile_rules(DEFAULT_OUTLINE_RULES)
          .map(|map| Arc::new(ExtractorSet::Eager(map))),
      })
      .clone()?;
    Ok(Self {
      by_lang,
      cpp_macro_roots: None,
      #[cfg(feature = "builtin-parser")]
      cpp_textual_contexts: Vec::new(),
      cpp_macro_compiler: None,
      cpp_compiler_failure: OnceLock::new(),
      cpp_macro_freshness: None,
      dynamic_specs: HashMap::new(),
      rules_digest: xxhash_rust::xxh3::xxh3_64(DEFAULT_OUTLINE_RULES.as_bytes()),
    })
  }

  /// Compile an arbitrary outline-rule YAML document (bundled or user-supplied).
  pub fn from_rules(rules_yaml: &str) -> Result<Self, String> {
    Ok(Self {
      by_lang: Arc::new(ExtractorSet::Eager(compile_rules(rules_yaml)?)),
      cpp_macro_roots: None,
      #[cfg(feature = "builtin-parser")]
      cpp_textual_contexts: Vec::new(),
      cpp_macro_compiler: None,
      cpp_compiler_failure: OnceLock::new(),
      cpp_macro_freshness: None,
      dynamic_specs: HashMap::new(),
      rules_digest: xxhash_rust::xxh3::xxh3_64(rules_yaml.as_bytes()),
    })
  }

  /// The bundled rules plus extra sources (custom/dynamic languages, F-M3). Languages the
  /// sources name must already be registered — dlopen is the caller's job, never this crate's.
  ///
  /// The rules digest becomes a canonical stream: the builtin bytes first, then each source
  /// framed as `(origin, len, yaml)` in origin-sorted order — machine- and registration-order
  /// independent, and **byte-identical to [`OutlineExtractor::new`]'s digest when `sources` is
  /// empty**, so pure-builtin indexes never invalidate across this feature's introduction.
  /// `origin` must therefore be a stable label (the config-declared relative path), never an
  /// absolute filesystem path. Two sources sharing an origin with different contents are
  /// rejected loudly — an ambiguous identity must never fold into product digests.
  ///
  /// Note the digest is global: adding or editing any source re-keys every product (one full
  /// replay-or-parse pass), exactly like editing the bundled rules. Per-language isolation
  /// comes from the grammar half of the identity, not the rules half.
  pub fn with_sources(sources: &[RuleSource]) -> Result<Self, String> {
    Self::with_env(sources, &[], None)
  }

  /// Extra outline rules AND serialized ref specs (F-M4). The canonical digest stream extends
  /// F-M3's exactly: builtin bytes, origin-sorted outline frames, then origin-sorted ref-spec
  /// frames under a distinct tag — an outline-only environment digests identically to F-M3,
  /// and empty-everything identically to [`OutlineExtractor::new`]. Ref-spec kinds resolve
  /// under the strict policy; a spec for an already-spec'd language must be deliberate (a data
  /// spec overrides the builtin const for its language).
  pub fn with_env(
    outline_sources: &[RuleSource],
    ref_spec_sources: &[RuleSource],
    injection_config: Option<&RuleSource>,
  ) -> Result<Self, String> {
    if outline_sources.is_empty() && ref_spec_sources.is_empty() && injection_config.is_none() {
      return Self::new();
    }
    let canonical = |sources: &[RuleSource]| -> Result<Vec<RuleSource>, String> {
      let mut sorted: Vec<&RuleSource> = sources.iter().collect();
      sorted.sort_by(|a, b| a.origin.cmp(&b.origin).then(a.yaml.cmp(&b.yaml)));
      sorted.dedup_by(|a, b| a.origin == b.origin && a.yaml == b.yaml);
      for pair in sorted.windows(2) {
        if pair[0].origin == pair[1].origin {
          return Err(format!(
            "rule source '{}' provided twice with different contents",
            pair[0].origin
          ));
        }
      }
      Ok(sorted.into_iter().cloned().collect())
    };
    let outline = canonical(outline_sources)?;
    let ref_specs = canonical(ref_spec_sources)?;

    let mut h = xxhash_rust::xxh3::Xxh3::new();
    h.update(DEFAULT_OUTLINE_RULES.as_bytes());
    for source in &outline {
      h.update(b"\x00source\x00");
      h.update(source.origin.as_bytes());
      h.update(&[0]);
      h.update(&(source.yaml.len() as u64).to_le_bytes());
      h.update(source.yaml.as_bytes());
    }
    for source in &ref_specs {
      h.update(b"\x00refspec\x00");
      h.update(source.origin.as_bytes());
      h.update(&[0]);
      h.update(&(source.yaml.len() as u64).to_le_bytes());
      h.update(source.yaml.as_bytes());
    }
    if let Some(source) = injection_config {
      h.update(b"\x00injections\x00");
      h.update(source.origin.as_bytes());
      h.update(&[0]);
      h.update(&(source.yaml.len() as u64).to_le_bytes());
      h.update(source.yaml.as_bytes());
    }

    let mut rules = parse_outline_rules::<SgLang>(DEFAULT_OUTLINE_RULES)
      .map_err(|e| format!("parse rules: {e}"))?;
    for source in &outline {
      rules.extend(
        parse_outline_rules::<SgLang>(&source.yaml)
          .map_err(|e| format!("parse outline rules from {}: {e}", source.origin))?,
      );
    }

    let mut dynamic_specs: HashMap<SgLang, crate::references::ResolvedRefSpec> = HashMap::new();
    for source in &ref_specs {
      for spec in crate::refspec_config::parse_ref_specs(&source.yaml)
        .map_err(|e| format!("{}: {e}", source.origin))?
      {
        let lang: SgLang = spec.language.parse().map_err(|_| {
          format!(
            "unknown language '{}' in ref spec {} — register the custom language first",
            spec.language, source.origin
          )
        })?;
        let data = spec.to_data(lang, &source.origin)?;
        if dynamic_specs
          .insert(
            lang,
            crate::references::ResolvedRefSpec::build(lang, Arc::new(data)),
          )
          .is_some()
        {
          return Err(format!(
            "two ref specs target language '{}' (second in {}) — exactly one spec per language",
            spec.language, source.origin
          ));
        }
      }
    }

    Ok(Self {
      by_lang: Arc::new(ExtractorSet::Eager(compile_groups(rules)?)),
      dynamic_specs,
      cpp_macro_roots: None,
      #[cfg(feature = "builtin-parser")]
      cpp_textual_contexts: Vec::new(),
      cpp_macro_compiler: None,
      cpp_compiler_failure: OnceLock::new(),
      cpp_macro_freshness: None,
      rules_digest: h.digest(),
    })
  }

  /// The dynamic languages this extractor can extract (outline rules and/or a data ref spec) —
  /// sorted by name, so callers can report the unverified set deterministically.
  pub fn dynamic_langs(&self) -> Vec<String> {
    let mut names: Vec<String> = self
      .by_lang
      .langs()
      .iter()
      .chain(self.dynamic_specs.keys())
      .filter(|lang| matches!(lang, SgLang::Custom(_)))
      .map(|lang| lang.to_string())
      .collect();
    names.sort_unstable();
    names.dedup();
    names
  }

  /// How many languages have outline rules (compiled or lazily compilable).
  pub fn languages(&self) -> usize {
    self.by_lang.count()
  }

  /// The digest of the outline rules this extractor uses — a component of product identity.
  pub fn rules_digest(&self) -> u64 {
    self.rules_digest
  }

  /// Enable conservative statement-macro recovery with explicit ordered roots.
  /// Recovered C++ trees bypass incremental tree/walk caches. Product replay
  /// must use this extractor's dependency-aware identity, not the free helper.
  pub fn with_cpp_macro_recovery(mut self, roots: &[std::path::PathBuf]) -> Result<Self, String> {
    if !cfg!(feature = "builtin-parser") {
      return Err("C++ macro recovery requires builtin-parser".to_owned());
    }
    if self.cpp_macro_recovery_enabled() {
      return Err("C++ macro recovery already configured".to_owned());
    }
    let roots: Vec<_> = roots.iter().map(|p| std::path::absolute(p).map_err(|e| e.to_string())).collect::<Result<_, _>>()?;
    let mut hash = xxhash_rust::xxh3::Xxh3::new();
    hash.update(b"vorpal-cpp-macro-config-v1\0");
    hash.update(&self.rules_digest.to_le_bytes());
    for root in &roots {
      let bytes = root.as_os_str().as_encoded_bytes();
      hash.update(&(bytes.len() as u64).to_le_bytes());
      hash.update(bytes);
    }
    self.rules_digest = hash.digest();
    self.cpp_macro_roots = Some(roots);
    Ok(self)
  }

  pub fn with_cpp_macro_compiler(
    mut self,
    mut command: crate::cpp_macro_compiler::CompilerCommand,
  ) -> Result<Self, String> {
    command.validate()?;
    if self.cpp_macro_compiler.is_some() {
      return Err("C++ compiler recovery already configured".into());
    }
    let mut hash = xxhash_rust::xxh3::Xxh3::new();
    hash.update(b"vorpal-cpp-compiler-config-v1\0");
    hash.update(&self.rules_digest.to_le_bytes());
    hash.update(&serde_json::to_vec(&command).map_err(|e| e.to_string())?);
    self.rules_digest = hash.digest();
    command.translation_units = command.translation_units.iter()
      .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.clone())).collect();
    self.cpp_macro_compiler = Some(command);
    Ok(self)
  }

  pub fn cpp_macro_recovery_enabled(&self) -> bool {
    self.cpp_macro_roots.is_some() || self.cpp_macro_compiler.is_some() || self.cpp_textual_contexts_enabled()
  }

  /// Scheduling hint for explicitly configured native compiler files. It does
  /// not prove freshness or authorize reuse of a compiler observation/product.
  pub fn cpp_compiler_applies(&self, path: &str) -> bool {
    self.cpp_macro_compiler.as_ref().is_some_and(|c| {
      let physical = std::fs::canonicalize(path).ok();
      c.translation_units.iter().any(|p| p == std::path::Path::new(path) || physical.as_ref() == Some(p))
    })
  }

  pub fn cpp_macro_compiler_enabled(&self) -> bool {
    self.cpp_macro_compiler.is_some()
  }

  /// Replay identity from current source/include bytes, including missing
  /// candidates which may now shadow an existing header. Failure declines reuse.
  pub fn extraction_identity_for_path(&self, path: &str) -> Option<u64> {
    if self.textual_context_for(path).is_some() { return None; }
    // Native observers do not yet certify every native dependency. An identity
    // from a previous capture must never authorize product replay.
    if self.cpp_compiler_applies(path)
      && SgLang::from_path(path) == Some(SgLang::Builtin(vorpal_language::SupportLang::Cpp)) {
      return None;
    }
    let base = crate::extraction_identity_for_path(path, self.rules_digest)?;
    #[cfg(feature = "builtin-parser")]
    if let Some(roots) = &self.cpp_macro_roots
      && SgLang::from_path(path) == Some(SgLang::Builtin(vorpal_language::SupportLang::Cpp)) {
      let source = std::fs::read_to_string(path).ok()?;
      let evidence = crate::cpp_macro_evidence::audit_with_roots(std::path::Path::new(path), &source, roots);
      if let Some(freshness) = &self.cpp_macro_freshness {
        freshness.observe(std::path::Path::new(path), &source, &evidence);
      }
      return Some(macro_product_identity(base, evidence.dependency_identity()));
    }
    Some(base)
  }
}

fn macro_product_identity(base: u64, dependency: u64) -> u64 {
  let mut hash = xxhash_rust::xxh3::Xxh3::new();
  // Scanner-only changes do not alter the grammar's structural fingerprint.
  // v23 scopes statement proof to original invocation byte sites. Old name-wide
  // declined products must reparse, including unchanged sources/headers.
  hash.update(b"vorpal-cpp-macro-product-v23\0");
  hash.update(&base.to_le_bytes());
  hash.update(&dependency.to_le_bytes());
  hash.digest()
}

/// One extra outline-rule document for [`OutlineExtractor::with_sources`]: `origin` is the
/// stable, machine-independent label folded into the rules digest (the config-declared
/// relative path), `yaml` the document's exact bytes.
#[derive(Debug, Clone)]
pub struct RuleSource {
  pub origin: String,
  pub yaml: String,
}

/// Parse the YAML rule set and compile each language's rules — languages compile in parallel
/// (they are independent), with any failure surfaced eagerly, exactly as the serial path did.
fn compile_rules(rules_yaml: &str) -> Result<LangExtractors, String> {
  let rules =
    parse_outline_rules::<SgLang>(rules_yaml).map_err(|e| format!("parse rules: {e}"))?;
  compile_groups(rules)
}

/// Group parsed rules by language and compile each group (shared by the bundled-rules path and
/// [`OutlineExtractor::with_sources`]).
fn compile_groups(rules: Vec<SerializableOutlineRule<SgLang>>) -> Result<LangExtractors, String> {
  let mut grouped: HashMap<SgLang, Vec<SerializableOutlineRule<SgLang>>> = HashMap::new();
  for rule in rules {
    // Slim builds: rules for disabled grammars parse (vocabulary) but never compile
    // (compiling a pattern parses it with the grammar — an unimplemented!() stub there).
    if !rule.common().language.is_enabled() {
      continue;
    }
    grouped
      .entry(rule.common().language)
      .or_default()
      .push(rule);
  }

  grouped
    .into_par_iter()
    .map(|(lang, lang_rules)| {
      let combined = CombinedExtractors::try_from(lang_rules, &Default::default())
        .map_err(|e| format!("compile {lang} rules: {e}"))?;
      Ok((lang, combined))
    })
    .collect()
}

impl OutlineExtractor {
  /// Whether a file at `path` would be extracted: a known extension with compiled outline rules
  /// and/or a reference-extraction spec (a language may have either independently).
  pub fn handles(&self, path: &str) -> bool {
    SgLang::from_path(path).is_some_and(|lang| {
      self.by_lang.contains(lang)
        || self.dynamic_specs.contains_key(&lang)
        || ref_spec(lang).is_some()
    })
  }
}

impl OutlineExtractor {
  /// Inspect physical definitions and call owners in a genuine selected include
  /// context. This report cannot be passed to product replay or KG ingestion.
  /// Explicit production groups use the separate validated physical-product handoff.
  #[cfg(feature = "builtin-parser")]
  pub fn audit_include_projection(
    &self,
    root: &std::path::Path,
    selected: &[std::path::PathBuf],
  ) -> Result<crate::cpp_include_projection::ProjectionAudit, crate::cpp_include_context::ContextError> {
    let context = crate::cpp_include_context::audit_context(root, selected)?;
    self.project_include_context(&context)
  }

  #[cfg(feature = "builtin-parser")]
  fn project_include_context(&self, context: &crate::cpp_include_context::IncludeContext)
    -> Result<crate::cpp_include_projection::ProjectionAudit, crate::cpp_include_context::ContextError> {
    use crate::cpp_include_context::ContextError;
    let lang = SgLang::Builtin(vorpal_language::SupportLang::Cpp);
    let path = context.files[0].path.to_str().ok_or_else(|| ContextError("non-UTF-8 context root".into()))?;
    let grep = vorpal_language::with_cpp_statement_macros(&[], || lang.grep(&context.source));
    let report = self.extract_from_grep(lang, path, &context.source, &grep, None, |parts| {
      crate::cpp_include_projection::project(context, &grep, parts)
    }).ok_or_else(|| ContextError("C++ extraction unavailable".into()))??;
    if !context.is_current() { return Err(ContextError("input changed during projection".into())); }
    Ok(report)
  }

  /// Extract one file into a cacheable [`FileProduct`]: outline items plus references keyed by
  /// their enclosing definition's *entity path* (stable across runs, unlike `NodeId`s). This is
  /// the owning finish over the single extraction body ([`OutlineExtractor::extract_with`]) —
  /// batch ingest, tests, and single-file callers take it; the streaming pipeline uses
  /// [`OutlineExtractor::extract_product_encoded`] and never materializes the owned product.
  /// Configured compiler failures also return `None`; callers must check
  /// [`Self::check_cpp_context_freshness`] before consuming/publishing this session.
  pub fn extract_product(&self, path: &str, source: &str) -> Option<FileProduct> {
    self.check_cpp_compiler_failure().ok()?;
    #[cfg(feature = "builtin-parser")]
    if let Some(context) = self.textual_context_for(path) {
      let _ = crate::tree_cache::take_reuse(path);
      return context.product(path, source);
    }
    self.extract_with(path, source, product_from_parts)
  }

  /// Manufactured canary bytes use identical extraction without publishing
  /// their virtual paths as filesystem freshness observations.
  pub(crate) fn extract_canary_product(&self, path: &str, source: &str) -> Option<FileProduct> {
    self.extract_with_parser(path, source, crate::tree_cache::grep_cached, false, product_from_parts)
  }

  /// [`OutlineExtractor::extract_product`] that never materializes the owned product: the
  /// borrowed extraction is encoded straight into `buf` as stamped `.vpb` bytes —
  /// byte-identical to `encode_product` of the stamped owned product (pinned by test). The
  /// streaming pipeline ships these bytes to the pack writer AND the committer (which
  /// applies them as decoded views), so the per-entity and per-reference `String` copies of
  /// the owning path — ~25 % of stream allocation samples at kernel scale — never happen.
  /// Returns the parse-health numbers the admission policy reads; `None` = not extractable
  /// (`buf` left cleared-but-unfilled by the caller's convention).
  pub fn extract_product_encoded(
    &self,
    path: &str,
    source: &str,
    source_size: u64,
    source_mtime_ns: u64,
    buf: &mut Vec<u8>,
  ) -> Option<product::ProductStats> {
    self.check_cpp_compiler_failure().ok()?;
    #[cfg(feature = "builtin-parser")]
    if self.textual_context_for(path).is_some() {
      let mut product = self.extract_product(path, source)?;
      product.source_size = source_size;
      product.source_mtime_ns = source_mtime_ns;
      let stats = product::ProductStats { error_nodes: product.error_nodes, error_bytes: product.error_bytes };
      product::encode_product_into(&product, buf);
      return Some(stats);
    }
    self.extract_with(path, source, |parts| {
      let stats = product::ProductStats {
        error_nodes: parts.error_nodes,
        error_bytes: parts.error_bytes,
      };
      product::encode_parts_into(&parts, source_size, source_mtime_ns, buf);
      stats
    })
  }

  /// The single extraction body: parse, outline, references, typefacts — everything
  /// BORROWED — then hand the assembled [`product::ExtractedParts`] to `finish` while the
  /// parse tree is still alive. The two product finishes above are the only callers, so
  /// extraction semantics can never fork between the owned and encoded forms.
  fn extract_with<R>(
    &self,
    path: &str,
    source: &str,
    finish: impl FnOnce(product::ExtractedParts<'_>) -> R,
  ) -> Option<R> {
    self.extract_with_parser(path, source, crate::tree_cache::grep_cached, true, finish)
  }

  /// [`OutlineExtractor::extract_product`] with an injected parser — the tree-cache
  /// oracle drives extraction through the unpoliced cache seam with this.
  #[cfg(test)]
  pub(crate) fn extract_product_via(
    &self,
    path: &str,
    source: &str,
    parse: fn(SgLang, &str, &str) -> vorpal_core::Vorpal<vorpal_core::tree_sitter::StrDoc<SgLang>>,
    ) -> Option<crate::FileProduct> {
    self.extract_with_parser(path, source, parse, true, product_from_parts)
  }

  fn extract_with_parser<R>(
    &self,
    path: &str,
    source: &str,
    parse: fn(SgLang, &str, &str) -> ParsedRoot,
    observe_freshness: bool,
    finish: impl FnOnce(product::ExtractedParts<'_>) -> R,
  ) -> Option<R> {
    self.check_cpp_compiler_failure().ok()?;
    #[cfg(not(feature = "builtin-parser"))]
    let _ = observe_freshness;
    let lang = SgLang::from_path(path)?;
    // The rules-or-spec gate runs BEFORE the parse is paid for (the body re-derives it).
    if !self.extracts(lang) {
      return None;
    }
    // The parse tree (`grep`) is owned locally; everything extracted is copied into the owned
    // product before it drops. Reference extraction runs even without outline rules (the file
    // node is the only definition span).
    #[cfg(feature = "builtin-parser")]
    if (self.cpp_macro_roots.is_some() || self.cpp_compiler_applies(path)) && lang == SgLang::Builtin(vorpal_language::SupportLang::Cpp) {
      // Recovery always reparses: cached trees/walk snapshots have no proof identity.
      let _ = crate::tree_cache::take_reuse(path);
      if self.cpp_compiler_applies(path) {
        let command = self.cpp_macro_compiler.as_ref().unwrap();
        match crate::cpp_macro_compiler::parse(command, std::path::Path::new(path), source) {
          Ok(Some(parsed)) => {
            return self.extract_from_grep(lang, path, source, &parsed.root, Some(MacroProofContext { dependency: parsed.dependency, errors: &parsed.diagnostics.errors, calls: &parsed.diagnostics.macro_calls, definition_sites: &parsed.definition_sites }), finish);
          }
          Err(failure) => {
            let _ = self.cpp_compiler_failure.set(failure);
            return None;
          }
          Ok(None) => (),
        }
        // A completed but unproven capture declines recovery. Raw syntax and
        // diagnostics remain intact; operational failures cannot reach here.
        let grep = vorpal_language::with_cpp_statement_macros(&[], || lang.grep(source));
        return self.extract_from_grep(lang, path, source, &grep, None, finish);
      }
      let (grep, evidence, diagnostics) = crate::cpp_macro_recovery::parse_recovery(
        std::path::Path::new(path), source, self.cpp_macro_roots.as_deref().unwrap());
      if observe_freshness && let Some(freshness) = &self.cpp_macro_freshness {
        freshness.observe(std::path::Path::new(path), source, &evidence);
      }
      return self.extract_from_grep(lang, path, source, &grep, Some(MacroProofContext { dependency: evidence.dependency_identity(), errors: &diagnostics.errors, calls: &diagnostics.macro_calls, definition_sites: &[] }), finish);
    }
    #[cfg(feature = "builtin-parser")]
    let grep = if lang == SgLang::Builtin(vorpal_language::SupportLang::Cpp) {
      vorpal_language::with_cpp_statement_macros(&[], || {
        if self.cpp_textual_contexts_enabled() {
          let _ = crate::tree_cache::take_reuse(path);
          lang.grep(source)
        } else { parse(lang, path, source) }
      })
    } else {
      parse(lang, path, source)
    };
    #[cfg(not(feature = "builtin-parser"))]
    let grep = parse(lang, path, source);
    self.extract_from_grep(lang, path, source, &grep, None, finish)
  }

  /// Whether `lang` has outline rules or a reference spec — the languages this extractor
  /// produces products for.
  fn extracts(&self, lang: SgLang) -> bool {
    self.by_lang.get(lang).is_some()
      || self.dynamic_specs.contains_key(&lang)
      || resolved_ref_spec(lang).is_some()
  }

  /// [`OutlineExtractor::extract_product`] over a parse the caller already holds. The scan's
  /// rule matcher parses every file it visits with the very `grep` this extractor would run,
  /// so banking the file's product from that tree costs no second read and no second parse
  /// (an indexed kernel scan with an empty bank paid both: 2.72 s against 1.54 s once the
  /// bank was warm). The root must be this extractor's own parse of `path`: its language is
  /// checked — a mismatch answers `None` and the caller takes the parsing entry — and its
  /// text is the extraction input, so the product describes exactly the bytes that were
  /// parsed. The caller stamps the product with the stat those bytes came from.
  pub fn extract_product_from_root(&self, path: &str, root: &ParsedRoot) -> Option<FileProduct> {
    self.check_cpp_compiler_failure().ok()?;
    let lang = SgLang::from_path(path)?;
    if *root.lang() != lang || !self.extracts(lang) {
      return None;
    }
    if (self.cpp_macro_roots.is_some() || self.cpp_compiler_applies(path) || self.cpp_textual_contexts_enabled()) && lang == SgLang::Builtin(vorpal_language::SupportLang::Cpp) {
      return self.extract_product(path, root.source());
    }
    self.extract_from_grep(lang, path, root.source(), root, None, product_from_parts)
  }

  /// The single extraction body over a parsed root — every product, owned or encoded, from
  /// a fresh parse or a borrowed one, comes through here (see [`OutlineExtractor::extract_with`]).
  fn extract_from_grep<R>(
    &self,
    lang: SgLang,
    path: &str,
    source: &str,
    grep: &ParsedRoot,
    proof: Option<MacroProofContext<'_>>,
    finish: impl FnOnce(product::ExtractedParts<'_>) -> R,
  ) -> Option<R> {
    let combined = self.by_lang.get(lang);
    // A data spec (dynamic language, or a user override) wins over the builtin const table.
    let spec = self.dynamic_specs.get(&lang).or_else(|| resolved_ref_spec(lang));
    if combined.is_none() && spec.is_none() {
      return None;
    }
    // A language with rules or a spec always has a linked grammar (rule compilation and spec
    // resolution are enablement-gated), so this is total here; `None` would mean a language we
    // cannot stamp an identity for, whose products could never validate — not extractable.
    // Host identity folds injectable grammars (C3a) — the same value the replay gate computes.
    let grammar_generation = crate::grammar_generation_for(lang)?;
    // Injections (C3a): embedded languages parse with tree-sitter included ranges, so every
    // span below is a host-file byte offset. Hosts without injections pay nothing (the
    // injectable set is a static `None` for almost every language).
    let injected = if vorpal_language::LanguageExt::injectable_languages(&lang).is_some() {
      grep.get_injections(|name| name.parse::<SgLang>().ok())
    } else {
      Vec::new()
    };
    // Rust expression macros' arguments, parsed as expressions (`assert_eq!(f(x), 1)` calls `f`).
    let macro_args = if spec.is_some() && lang == SgLang::Builtin(vorpal_language::SupportLang::Rust) {
      crate::references::rust_macro_args(grep.root())
    } else {
      Vec::new()
    };
    let root = grep.root();
    // Graceful-degradation telemetry (all languages): count tree-sitter syntax-error nodes this
    // parse produced, including MISSING nodes, plus proven macro-context failures
    // in an opted-in C++ parse (0 = clean), and measure the damage.
    // Merged error ranges give an honest
    // affected-byte count (nested ERRORs never double-count) plus up to eight representative
    // spans, so health policies can threshold on a ratio and humans can look at the wreckage
    // without re-parsing (IMPROVEMENTS #11).
    //
    // The scan is gated on the root's O(1) `has_error` subtree flag: a clean parse (the
    // overwhelming majority of files) has zero ERROR or MISSING nodes, so skip its DFS.
    // Missing tokens retain zero-length insertion spans and contribute no affected bytes.
    let (error_nodes, error_bytes, error_spans) = if root.has_error()
      || injected.iter().any(|sub| sub.root().has_error())
      || proof.is_some_and(|p| !p.errors.is_empty())
    {
      let mut error_ranges: Vec<(u32, u32)> = root
        .dfs()
        .filter(|node| node.is_error() || node.is_missing())
        .map(|node| {
          let range = node.range();
          (range.start as u32, range.end as u32)
        })
        .collect();
      for sub in &injected {
        let sub_root = sub.root();
        error_ranges.extend(sub_root.dfs().filter(|node| node.is_error() || node.is_missing()).map(|node| {
          let range = node.range();
          (range.start as u32, range.end as u32)
        }));
      }
      if let Some(proof) = proof {
        error_ranges.extend(proof.errors.iter().map(|range| (range.start as u32, range.end as u32)));
      }
      let error_nodes = error_ranges.len() as u32;
      error_ranges.sort_unstable();
      let mut merged: Vec<(u32, u32)> = Vec::new();
      for (start, end) in error_ranges {
        match merged.last_mut() {
          Some((_, last_end)) if start <= *last_end => *last_end = (*last_end).max(end),
          _ => merged.push((start, end)),
        }
      }
      let error_bytes: u64 = merged.iter().map(|&(s, e)| u64::from(e - s)).sum();
      let error_spans: Vec<(u32, u32)> = merged.into_iter().take(8).collect();
      (error_nodes, error_bytes, error_spans)
    } else {
      (0u32, 0u64, Vec::new())
    };
    // ---- Walk reuse (incremental saves; see `walk_reuse` module docs) -----------------
    // Claim the reuse context the parse may have armed — drained unconditionally so a
    // stale snapshot never leaks to a later file on this worker thread.
    let reuse = crate::tree_cache::take_reuse(path);
    let base_identity = crate::extraction_identity(grammar_generation, self.rules_digest);
    let identity = proof.map_or(base_identity, |p| macro_product_identity(base_identity, p.dependency));
    static WALK_REUSE: OnceLock<bool> = OnceLock::new();
    let reuse_enabled = *WALK_REUSE
      .get_or_init(|| !std::env::var_os("VORPAL_WALK_REUSE").is_some_and(|v| v == "0"));
    let trace_reuse = std::env::var_os("VORPAL_WALK_REUSE_TRACE").is_some();
    // Eligibility (C first): no injections in this file, no typefact captures (bindings
    // provably stay empty), no request specs (the snapshot doesn't carry request rows),
    // no nested item rules (their pass is full-tree by design) — exactly the shapes
    // whose walk outputs are region-local plus globally rederivable. Parse ERRORS do
    // not gate reuse: the incremental tree equals a fresh parse by the library contract
    // (oracle-pinned on an error-carrying vendored giant), the error scan above already
    // ran full-tree on the new parse, and rows near errors splice like any rows.
    let eligible = reuse_enabled
      && matches!(lang, SgLang::Builtin(vorpal_language::SupportLang::C))
      && injected.is_empty()
      && crate::references::resolved_typefacts(lang).is_none()
      && combined.is_some_and(|c| !c.has_nested())
      && spec.is_some_and(|s| s.spec.requests.is_empty());
    // Whether to CAPTURE a snapshot for the next save: same shape constraints, and only
    // for paths the tree cache actually retained (the save-loop's two-touch promotion).
    let want_snap = eligible
      && crate::tree_cache::retainable(source.len())
      && crate::tree_cache::wants_snapshot(path);

    // Parser-swallow recoveries this extraction performed (see
    // `vorpal_outline::model::SwallowRecovery`). A file where the diagnosis fires never
    // enters the walk-reuse fast path, on either side: no snapshot is captured for it and
    // a fresh dirty-subtree walk that reports one abandons the splice. Lifted items live
    // INSIDE a top-level subtree, so the region model's "items are top-level children"
    // geometry does not describe them; the full walk is exact and the shape is rare
    // (5.9 % of kernel bytes before the fix, all of it now recovered by the full walk).
    let mut swallows: Vec<vorpal_outline::model::SwallowRecovery> = Vec::new();

    // Reuse attempt, item side: resolve retained items around the dirty region and walk
    // only the dirty top-level subtrees fresh. Any geometry violation abandons the whole
    // attempt (`plan = None`) and the full path below runs unchanged.
    let mut plan: Option<crate::walk_reuse::DirtyRegion> = None;
    let mut merged_collected: Vec<(OutlineItem<'_>, Option<String>)> = Vec::new();
    'reuse: {
      if !eligible {
        break 'reuse;
      }
      let Some((snap, delta)) = reuse.as_ref() else {
        break 'reuse;
      };
      if snap.identity != identity {
        break 'reuse;
      }
      let Some(c) = combined else {
        break 'reuse;
      };
      let Some(dirty) = crate::walk_reuse::compute_dirty(snap, delta) else {
        break 'reuse;
      };
      let lines = crate::walk_reuse::LineIndex::new(source);
      let Some((prefix_items, suffix_items)) =
        crate::walk_reuse::split_items(snap, source, &dirty, &lines)
      else {
        if trace_reuse {
          eprintln!("[walk-reuse] {path}: item split violated — full walk");
        }
        break 'reuse;
      };
      let mut fresh: Vec<(OutlineItem<'_>, Option<String>)> = Vec::new();
      for child in grep.root().children() {
        let range = child.range();
        if (range.start as u32) < dirty.new.end && (range.end as u32) > dirty.new.start {
          fresh.extend(c.extract_raw_with(child, &mut swallows));
        }
      }
      if !swallows.is_empty() {
        swallows.clear();
        if trace_reuse {
          eprintln!("[walk-reuse] {path}: swallow recovery fired in the dirty region — full walk");
        }
        break 'reuse;
      }
      // Containment: every fresh item must sit inside the dirty span, or the region
      // model missed something and reuse is off the table.
      if fresh.iter().any(|(item, _)| {
        (item.entry.range.byte_offset.start as u32) < dirty.new.start
          || (item.entry.range.byte_offset.end as u32) > dirty.new.end
      }) {
        if trace_reuse {
          eprintln!("[walk-reuse] {path}: fresh item escaped the dirty region — full walk");
        }
        break 'reuse;
      }
      if trace_reuse {
        eprintln!(
          "[walk-reuse] {path}: dirty old {}..{} new {}..{} — items {} retained + {} fresh",
          dirty.old.start,
          dirty.old.end,
          dirty.new.start,
          dirty.new.end,
          prefix_items.len() + suffix_items.len(),
          fresh.len(),
        );
      }
      merged_collected = prefix_items;
      merged_collected.extend(fresh);
      merged_collected.extend(suffix_items);
      plan = Some(dirty);
    }

    // Snapshot capture, item side: the PRE-adoption pairs (either path) in owned form.
    let mut cap_items: Option<Vec<crate::walk_reuse::SnapItem>> = None;
    let mut items: Vec<OutlineItem<'_>>;
    if plan.is_some() {
      let c = combined.expect("reuse plan requires compiled outline rules");
      if want_snap {
        cap_items = Some(crate::walk_reuse::capture_items(&merged_collected, source));
      }
      items = c.adopt(merged_collected);
    } else {
      match (want_snap, combined) {
        (true, Some(c)) => {
          // `want_snap` implies `!has_nested`, so raw + adopt IS `extract`.
          let collected = c.extract_raw_with(grep.root(), &mut swallows);
          if swallows.is_empty() {
            cap_items = Some(crate::walk_reuse::capture_items(&collected, source));
          }
          items = c.adopt(collected);
        }
        _ => {
          items = combined
            .map(|c| c.extract_with(grep.root(), &mut swallows).collect())
            .unwrap_or_default();
        }
      }
      for sub in &injected {
        let sub_lang = *sub.root().lang();
        if let Some(sub_combined) = self.by_lang.get(sub_lang) {
          items.extend(sub_combined.extract(sub.root()));
        }
      }
      if !injected.is_empty() {
        // Canonical layout across trees: document order by span. Stable, so equal-start items
        // keep host-then-injection order. Injection-free files never take this branch — their
        // product bytes are exactly the single-tree extraction's.
        items.sort_by_key(|item| {
          (
            item.entry.range.byte_offset.start,
            item.entry.range.byte_offset.end,
          )
        });
      }
    }

    if let Some(proof) = proof {
      items.retain(|item| !proof.definition_sites.contains(&item.entry.range.byte_offset));
      for item in &mut items {
        item.members.retain(|member| !proof.definition_sites.contains(&member.entry.range.byte_offset));
      }
    }
    let (entities, spans) = local_layout(&items);

    // Reuse attempt, row side (needs the NEW layout): remap retained attribution by
    // definition span, split retained rows, carry retained signatures. Failure here
    // keeps the reuse-built items (they are exact regardless) and runs the full walk.
    let row_split_t = std::time::Instant::now();
    let row_plan = match (&plan, reuse.as_ref()) {
      (Some(dirty), Some((snap, _))) => {
        let attempt = (|| {
          let remap = crate::walk_reuse::entity_remap(snap, &spans, dirty)?;
          let rows = crate::walk_reuse::split_rows(snap, source, dirty, &remap)?;
          let sigs = crate::walk_reuse::retained_signatures(snap, dirty, &remap)?;
          Some((rows, sigs))
        })();
        if trace_reuse {
          match &attempt {
            None => eprintln!("[walk-reuse] {path}: row split/remap violated — full reference walk"),
            Some(_) => eprintln!(
              "[walk-reuse] {path}: row split {} ms",
              row_split_t.elapsed().as_millis()
            ),
          }
        }
        attempt
      }
      _ => None,
    };

    // Near-clone signatures (v16): every callable definition's leaf tokens stream into a
    // sketch during the reference walk. The seed is the grammar generation, so tokens of
    // different grammars never collide by kind id.
    let mut signer = {
      let mut kinds: Vec<vorpal_kg::SymbolKind> = Vec::with_capacity(spans.len());
      kinds.push(vorpal_kg::SymbolKind::File);
      for item in &items {
        // Definition fragments do not claim a complete-body near-clone sketch.
        kinds.push(if item.entry.ast_kind == "conditional_function_prefix" {
          vorpal_kg::SymbolKind::File
        } else {
          vorpal_kg::SymbolKind::from_symbol_type(item.entry.symbol_type, item.is_import)
        });
        for member in &item.members {
          kinds.push(vorpal_kg::SymbolKind::from_symbol_type(member.entry.symbol_type, false));
        }
      }
      let mut signable: Vec<(std::ops::Range<usize>, u32)> = spans
        .iter()
        .filter(|(_, id)| {
          matches!(
            kinds.get(id.raw() as usize),
            Some(
              vorpal_kg::SymbolKind::Function
                | vorpal_kg::SymbolKind::Method
                | vorpal_kg::SymbolKind::Constructor
            )
          )
        })
        .map(|(range, id)| (range.clone(), id.raw() as u32))
        .collect();
      // Row reuse: retained definitions keep their snapshot sketches — the regional
      // signer signs only the dirty region's definitions.
      if let (Some(_), Some(dirty)) = (&row_plan, &plan) {
        signable.retain(|(range, _)| {
          (range.start as u32) >= dirty.new.start && (range.end as u32) <= dirty.new.end
        });
      }
      (!signable.is_empty()).then(|| crate::signature::Signer::new(grammar_generation, signable))
    };

    let mut raw = Vec::new();
    let mut bindings = Vec::new();
    let mut raw_requests = Vec::new();
    // A walk held back from finalize: capture reads its pre-finalize rows, then the
    // global laws run into `raw` — identical outcome to the fused entry point.
    let mut open_walk: Option<crate::references::RefWalk<'_>> = None;
    // Signatures resolved by the reuse path (retained + regional); `None` = the common
    // `signer.finish()` below applies.
    let mut reuse_sigs: Option<Vec<product::ProductSignature>> = None;
    match spec {
      Some(spec) => {
        let mut spliced = false;
        if let (Some((rows, retained_sigs)), Some(dirty)) = (row_plan, &plan) {
          // Regional walk: fresh rows from the dirty top-level subtrees only, ancestors
          // seeded with the tree root so parent-sensitive dispatch matches a full walk.
          let regional_t = std::time::Instant::now();
          let root_node = grep.root();
          let mut fresh = crate::references::RefWalk::default();
          for child in root_node.children() {
            let range = child.range();
            if (range.start as u32) < dirty.new.end && (range.end as u32) > dirty.new.start {
              crate::references::walk_reference_tree(
                child,
                Some(root_node.clone()),
                spec,
                crate::references::resolved_typefacts(lang),
                &spans,
                &entities,
                &mut fresh,
                &mut bindings,
                &mut raw_requests,
                signer.as_mut(),
              );
            }
          }
          // Splice invariants, checked before anything merges: every fresh row and
          // binder inside the dirty span; no binding/request rows (the eligibility
          // gates promise none exist for this language shape).
          let contained = fresh
            .pending
            .iter()
            .all(|row| row.start() >= dirty.new.start && row.end() <= dirty.new.end)
            && fresh.binders.iter().all(|(scope, _)| {
              (scope.start as u32) >= dirty.new.start && (scope.end as u32) <= dirty.new.end
            })
            && bindings.is_empty()
            && raw_requests.is_empty();
          if contained {
            let mut merged = crate::references::RefWalk {
              pending: rows.prefix_pending,
              binders: rows.prefix_binders,
            };
            merged
              .pending
              .reserve(fresh.pending.len() + rows.suffix_pending.len());
            merged.pending.append(&mut fresh.pending);
            merged.pending.extend(rows.suffix_pending);
            merged
              .binders
              .reserve(fresh.binders.len() + rows.suffix_binders.len());
            merged.binders.append(&mut fresh.binders);
            merged.binders.extend(rows.suffix_binders);
            // Signatures: retained sketches under their new ids + the regional signer's
            // fresh ones, in the entity order `Signer::finish` produces.
            let mut sigs = retained_sigs;
            if let Some(signer) = signer.take() {
              sigs.extend(signer.finish().into_iter().map(|(entity_index, sketch)| {
                product::ProductSignature {
                  entity_index,
                  shingles: sketch.shingles,
                  sketch: sketch.bins,
                }
              }));
            }
            sigs.sort_unstable_by_key(|s| s.entity_index);
            if trace_reuse {
              eprintln!(
                "[walk-reuse] {path}: regional walk+merge {} ms",
                regional_t.elapsed().as_millis()
              );
            }
            reuse_sigs = Some(sigs);
            open_walk = Some(merged);
            spliced = true;
            crate::walk_reuse::SPLICES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
          } else {
            // Invariant violation: rebuild a FULL signer (the regional one signed only
            // dirty spans) and fall through to the full walk. This is the safety net —
            // the oracle battery exists to keep it unexercised.
            crate::walk_reuse::FALLBACKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if trace_reuse {
              eprintln!("[walk-reuse] {path}: splice invariants violated — full reference walk");
            }
            bindings.clear();
            raw_requests.clear();
            signer = {
              let signable: Vec<(std::ops::Range<usize>, u32)> = {
                let mut kinds: Vec<vorpal_kg::SymbolKind> = Vec::with_capacity(spans.len());
                kinds.push(vorpal_kg::SymbolKind::File);
                for item in &items {
                  kinds.push(vorpal_kg::SymbolKind::from_symbol_type(
                    item.entry.symbol_type,
                    item.is_import,
                  ));
                  for member in &item.members {
                    kinds
                      .push(vorpal_kg::SymbolKind::from_symbol_type(member.entry.symbol_type, false));
                  }
                }
                spans
                  .iter()
                  .filter(|(_, id)| {
                    matches!(
                      kinds.get(id.raw() as usize),
                      Some(
                        vorpal_kg::SymbolKind::Function
                          | vorpal_kg::SymbolKind::Method
                          | vorpal_kg::SymbolKind::Constructor
                      )
                    )
                  })
                  .map(|(range, id)| (range.clone(), id.raw() as u32))
                  .collect()
              };
              (!signable.is_empty())
                .then(|| crate::signature::Signer::new(grammar_generation, signable))
            };
          }
        }
        if !spliced {
          if want_snap {
            // Full walk, held open so capture can read the pre-finalize rows.
            let mut walk = crate::references::RefWalk::default();
            crate::references::walk_reference_tree(
              grep.root(),
              None,
              spec,
              crate::references::resolved_typefacts(lang),
              &spans,
              &entities,
              &mut walk,
              &mut bindings,
              &mut raw_requests,
              signer.as_mut(),
            );
            open_walk = Some(walk);
          } else {
            extract_references_with_facts(
              grep.root(),
              spec,
              crate::references::resolved_typefacts(lang),
              &spans,
              &entities,
              &mut raw,
              &mut bindings,
              &mut raw_requests,
              signer.as_mut(),
            );
          }
        }
      }
      None => {
        // No reference spec: the signatures still need the token stream.
        if let Some(signer) = signer.as_mut() {
          for node in grep.root().dfs() {
            signer.visit(&node);
          }
        }
      }
    }
    for sub in &injected {
      let sub_lang = *sub.root().lang();
      if let Some(signer) = signer.as_mut() {
        signer.restart(crate::grammar_generation_for(sub_lang).unwrap_or(grammar_generation));
      }
      if let Some(sub_spec) = self
        .dynamic_specs
        .get(&sub_lang)
        .or_else(|| resolved_ref_spec(sub_lang))
      {
        extract_references_with_facts(
          sub.root(),
          sub_spec,
          crate::references::resolved_typefacts(sub_lang),
          &spans,
          &entities,
          &mut raw,
          &mut bindings,
          &mut raw_requests,
          signer.as_mut(),
        );
      } else if let Some(signer) = signer.as_mut() {
        for node in sub.root().dfs() {
          signer.visit(&node);
        }
      }
    }
    if let Some(spec) = spec {
      for args in &macro_args {
        // The innermost definition around the arguments, as the walk attributes a call.
        let Some(from) = spans
          .iter()
          .filter(|(range, _)| range.contains(&args.at))
          .min_by_key(|(range, _)| range.end - range.start)
          .map(|(_, id)| *id)
        else {
          continue;
        };
        let wrapper = args.root.root();
        let local = [(0..wrapper.range().end, from)];
        let (mut found, mut scratch_bindings, mut scratch_requests) = (Vec::new(), Vec::new(), Vec::new());
        extract_references_with_facts(
          wrapper,
          spec,
          crate::references::resolved_typefacts(lang),
          &local,
          &entities,
          &mut found,
          &mut scratch_bindings,
          &mut scratch_requests,
          None,
        );
        for mut r in found {
          let (Ok(start), Ok(end)) = (u32::try_from(i64::from(r.start) + args.delta), u32::try_from(i64::from(r.end) + args.delta)) else {
            continue;
          };
          if r.name == crate::references::MACRO_WRAPPER_CALL || r.kind == vorpal_resolve::RefKind::Import || (start as usize) < args.at {
            continue;
          }
          (r.start, r.end) = (start, end);
          raw.push(r);
        }
      }
    }
    let signatures: Vec<product::ProductSignature> = match reuse_sigs {
      Some(sigs) => sigs,
      None => signer
        .map(|signer| {
          signer
            .finish()
            .into_iter()
            .map(|(entity_index, sketch)| product::ProductSignature {
              entity_index,
              shingles: sketch.shingles,
              sketch: sketch.bins,
            })
            .collect()
        })
        .unwrap_or_default(),
    };
    // A held-open walk (capture and/or splice) finalizes here: capture the pre-finalize
    // rows for the NEXT save, then run the file-global laws — the same laws the fused
    // entry point runs, over the same emission-order rows.
    if let Some(walk) = open_walk {
      let capture_t = std::time::Instant::now();
      if want_snap {
        if let Some(cap_items) = cap_items.take() {
          let snapshot = crate::walk_reuse::WalkSnapshot {
            source_xxh3: xxhash_rust::xxh3::xxh3_64(source.as_bytes()),
            identity,
            items: cap_items,
            pending: crate::walk_reuse::capture_pending(&walk.pending, source),
            binders: crate::walk_reuse::capture_binders(&walk.binders, source),
            signatures: signatures.clone(),
            spans: crate::walk_reuse::capture_spans(&spans),
          };
          crate::tree_cache::store_snapshot(path, Box::new(snapshot));
        }
      }
      if trace_reuse {
        eprintln!(
          "[walk-reuse] {path}: capture+store {} ms",
          capture_t.elapsed().as_millis()
        );
      }
      let finalize_t = std::time::Instant::now();
      crate::references::finalize_references(walk, &mut raw);
      if trace_reuse {
        eprintln!(
          "[walk-reuse] {path}: finalize {} ms",
          finalize_t.elapsed().as_millis()
        );
      }
    }
    if !injected.is_empty() {
      // Same canonicalization for references (attribution reads spans, so order is free to
      // normalize); untouched for injection-free files.
      raw.sort_by_key(|r| (r.start, r.end));
      // An HTML page's scripts parse as one tree but are modules of their own: a name two of
      // them import from different sources binds in each to its own import.
      if lang == SgLang::Builtin(vorpal_language::SupportLang::Html) {
        let scripts: Vec<std::ops::Range<usize>> = grep
          .root()
          .dfs()
          .filter(|node| node.kind() == "script_element")
          .filter_map(|node| node.children().find(|child| child.kind() == "raw_text"))
          .map(|text| text.range())
          .collect();
        crate::references::scope_page_scripts(&scripts, &mut raw);
      }
    }
    // File-local type knowledge (G-M1): fold captured bindings into name → (type, origin),
    // poisoning any name bound to disagreeing types — conservative by design. Binding order
    // never matters (a use-before-assign types identically), so the map is order-free.
    let mut typed: HashMap<&str, Option<(&str, crate::typefacts::BindOrigin)>> = HashMap::new();
    let cpp = matches!(lang, SgLang::Builtin(vorpal_language::SupportLang::Cpp));
    // An unexpanded, returnless macro head has no evidenced function name. Its
    // original syntactic body still separates local bindings from other such
    // bodies attributed to the same file/module. Do not manufacture an entity
    // just to preserve that lexical boundary.
    let mut unowned_cpp_functions = Vec::new();
    if cpp {
      for node in root
        .dfs()
        .filter(|n| n.kind().as_ref() == "function_definition")
      {
        if crate::references::untyped_cpp_namespace_function(&node) {
          unowned_cpp_functions.push(node.range());
        }
      }
      unowned_cpp_functions.sort_by_key(|range| range.start);
    }
    let cpp_scope = |offset: usize| {
      let count = unowned_cpp_functions.partition_point(|range| range.start <= offset);
      unowned_cpp_functions[..count]
        .iter()
        .rev()
        .find(|range| range.contains(&offset))
        .map_or(0, |range| range.start + 1)
    };
    let mut cpp_local: HashMap<(u32, usize, &str), ReceiverTyping<'_>> =
      HashMap::new();
    // Local class/alias names have no public entity in these anonymous bodies.
    // Never narrow their uses to a same-spelled global type. Scope-wide rejection
    // is conservative for declaration order and nested local type shadowing.
    let mut cpp_hidden_types =
      std::collections::BTreeMap::<usize, std::collections::BTreeSet<String>>::new();
    if cpp && !unowned_cpp_functions.is_empty() {
      for node in root.dfs() {
        let scope = cpp_scope(node.range().start);
        if scope == 0 {
          continue;
        }
        let name = match node.kind().as_ref() {
          "class_specifier" | "struct_specifier" | "union_specifier" | "enum_specifier"
          | "alias_declaration" => node.field("name"),
          "type_definition" => node.field("declarator"),
          _ => None,
        };
        if let Some(name) = name {
          // Qualified/template spellings also block their simple leading name.
          let text = name.text();
          if let Some(first) = text
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .find(|part| !part.is_empty())
          {
            if !first.is_empty() {
              cpp_hidden_types
                .entry(scope)
                .or_default()
                .insert(first.to_owned());
            }
          }
        }
      }
    }
    let hidden_cpp_type = |scope: usize, ty: &str| {
      cpp_hidden_types.get(&scope).is_some_and(|names| {
        ty.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
          .any(|part| names.contains(part))
      })
    };
    let mut binding_cursor = crate::references::SpanCursor::new(&spans);
    for binding in &bindings {
      // Parameters/fields in anonymous local methods cannot become file facts.
      if cpp_scope(binding.start as usize) != 0
        && matches!(
          binding.origin,
          crate::typefacts::BindOrigin::Field | crate::typefacts::BindOrigin::Param
        )
      {
        continue;
      }
      // Return bindings key a FUNCTION's name to its return type — they feed the chained-
      // call ledger below and must never type a same-named receiver variable.
      if binding.origin == crate::typefacts::BindOrigin::Return {
        continue;
      }
      if cpp
        && binding
          .ty
          .as_deref()
          .is_some_and(|ty| ty.starts_with(crate::typefacts::CPP_ALIAS_PREFIX))
      {
        continue;
      }
      if cpp && binding.origin != crate::typefacts::BindOrigin::Field {
        if let Some(from) = binding_cursor.enclosing(binding.start as usize) {
          let scope = cpp_scope(binding.start as usize);
          let value = binding
            .ty
            .as_deref()
            .filter(|ty| !hidden_cpp_type(scope, ty))
            .map(|ty| (ty, binding.origin));
          cpp_local
            .entry((
              from.raw() as u32,
              cpp_scope(binding.start as usize),
              binding.name.as_ref(),
            ))
            .and_modify(|slot| {
              if *slot != value {
                *slot = None;
              }
            })
            .or_insert(value);
        }
        continue;
      }
      let Some(ty) = binding.ty.as_deref() else {
        continue;
      };
      typed
        .entry(binding.name.as_ref())
        .and_modify(|slot| {
          if let Some((existing, origin)) = slot {
            if *existing != ty {
              *slot = None; // disagreement → no type, ever
            } else if binding.origin < *origin {
              *origin = binding.origin; // stronger origin wins the label (Annotated < …)
            }
          }
        })
        .or_insert(Some((ty, binding.origin)));
    }

    if cpp {
      let mut cursor = crate::references::SpanCursor::new(&spans);
      for binding in &bindings {
        let Some(alias) = binding
          .ty
          .as_deref()
          .and_then(|ty| ty.strip_prefix(crate::typefacts::CPP_ALIAS_PREFIX))
        else {
          continue;
        };
        let Some(from) = cursor.enclosing(binding.start as usize) else {
          continue;
        };
        let key = (
          from.raw() as u32,
          cpp_scope(binding.start as usize),
          binding.name.as_ref(),
        );
        let scope = cpp_scope(binding.start as usize);
        let local = cpp_local.get(&(from.raw() as u32, scope, alias));
        let value = if scope != 0 {
          local.copied().flatten()
        } else {
          local
            .copied()
            .flatten()
            .or_else(|| typed.get(alias).copied().flatten())
        };
        let value = value.filter(|(ty, _)| !hidden_cpp_type(scope, ty));
        cpp_local
          .entry(key)
          .and_modify(|slot| {
            if *slot != value {
              *slot = None;
            }
          })
          .or_insert(value);
      }
    }
    // Per-entity parameter lists: every Param binding attributed to its innermost enclosing
    // definition span, in file order (dfs order is file order). Borrowed — the finish
    // decides whether the strings are copied (owned product) or encoded in place.
    let mut entity_params: product::EntityParamsView<'_> = Vec::new();
    {
      let mut cursor = crate::references::SpanCursor::new(&spans);
      let mut by_entity: std::collections::BTreeMap<u32, Vec<(&str, Option<&str>)>> =
        std::collections::BTreeMap::new();
      for binding in &bindings {
        if binding.origin != crate::typefacts::BindOrigin::Param || cpp_scope(binding.start as usize) != 0 {
          continue;
        }
        if let Some(from) = cursor.enclosing(binding.start as usize) {
          by_entity
            .entry(from.raw() as u32)
            .or_default()
            .push((binding.name.as_ref(), binding.ty.as_deref()));
        }
      }
      entity_params.extend(by_entity);
    }

    // The chained-call return ledger (v15): function name → declared return type, file-
    // local rows; the link-time map poisons cross-file disagreements.
    let returns: Vec<(&str, &str)> = bindings
      .iter()
      .filter(|b| b.origin == crate::typefacts::BindOrigin::Return && cpp_scope(b.start as usize) == 0)
      .filter_map(|b| Some((b.name.as_ref(), b.ty.as_deref()?)))
      .collect();

    // References stay borrowed; receiver typing is resolved HERE, once, so the owning and
    // encoding finishes see identical evidence.
    if let Some(proof) = proof {
      // Omit only exact original calls excluded by the proof. Native observations
      // also exclude arguments ignored/stringified/unevaluated by an expansion.
      let calls: std::collections::HashSet<_> = proof.calls.iter().map(|r| (r.start, r.end)).collect();
      raw.retain(|r| r.kind != vorpal_resolve::RefKind::Call || !calls.contains(&(r.start as usize, r.end as usize)));
    }
    raw.retain(|r| {
      let scope = cpp_scope(r.start as usize);
      !hidden_cpp_type(scope, &r.name)
        && !r.qualifier.as_deref().is_some_and(|qualifier| hidden_cpp_type(scope, qualifier))
    });
    let mut refs: Vec<product::RefParts<'_>> = raw
      .into_iter()
      .map(|r| {
        let receiver_typing = r
          .receiver
          .as_deref()
          .and_then(|name| {
            if cpp && let Some(value) = cpp_local.get(&(r.from.raw() as u32, cpp_scope(r.start as usize), name)) { return *value; }
            if cpp_scope(r.start as usize) != 0 { return None; }
            typed.get(name).copied().flatten()
          });
        product::RefParts {
          from_entity_index: r.from.raw() as u32,
          name: r.name,
          kind: product::refkind_tag(r.kind),
          start: r.start,
          end: r.end,
          qualifier: r.qualifier,
          form: product::refform_tag(r.form),
          alias: r.alias,
          receiver_type: receiver_typing.map(|(ty, _)| ty),
          receiver_type_origin: receiver_typing.map(|(_, o)| o.tag()).unwrap_or(0xFF),
          receiver: r.receiver,
          call_shape: r.call_shape,
          args: r.args,
        }
      })
      .collect();
    if crate::packages::is_package_manifest(path) {
      refs.extend(crate::packages::package_refs(source));
    } else if crate::packages::is_cargo_manifest(path) {
      refs.extend(crate::packages::crate_refs(source));
    }

    Some(finish(product::ExtractedParts {
      source_xxh3: xxhash_rust::xxh3::xxh3_64(source.as_bytes()),
      // Extraction identity: the language's grammar generation folded with the outline-rule
      // digest, so the cache invalidates a product once either the parser or the rules change.
      grammar_digest: identity,
      error_nodes,
      error_bytes,
      error_spans,
      swallows,
      cuts: top_level_cuts(&root),
      items,
      refs,
      entity_params,
      returns,
      signatures,
      requests: raw_requests,
    }))
  }
}

/// `(start byte, has_error)` of every direct child of the parse root, ascending (product v21
/// `cuts`). Every named and anonymous child counts except comments — each is a complete node, so a
/// parse of the text from one cut to the next reproduces that child exactly; a comment
/// rides in the gap after the preceding child (the consumer's chunk carries its trailing
/// gap), so a trailing comment leaves the table unchanged and the stamp-only cutoff lane
/// still recognizes that edit as extraction-identical. Empty past
/// [`product::MAX_PRODUCT_CUTS`] children (the consumer then parses the whole file).
fn top_level_cuts(root: &vorpal_core::Node<'_, vorpal_core::tree_sitter::StrDoc<SgLang>>) -> Vec<(u32, bool)> {
  let mut cuts: Vec<(u32, bool)> = Vec::with_capacity(root.children().count().min(product::MAX_PRODUCT_CUTS));
  for child in root.children() {
    if child.kind().contains("comment") {
      continue;
    }
    if cuts.len() >= product::MAX_PRODUCT_CUTS {
      return Vec::new();
    }
    let start = child.range().start as u32;
    if cuts.last().is_some_and(|&(last, _)| start < last) {
      // Children are in document order; a regression would make the section unusable.
      return Vec::new();
    }
    // `has_error` is tree-sitter's O(1) subtree flag: an ERROR or MISSING anywhere below.
    cuts.push((start, child.has_error()));
  }
  cuts
}

/// [`local_layout`]'s product: borrowed entity identities plus `(byte range, id)` spans, both
/// in layout order.
pub(crate) type LocalLayout<'a> = (
  Vec<vorpal_kg::EntityIdentity<'a>>,
  Vec<(std::ops::Range<usize>, NodeId)>,
);

/// Local definition layout for reference attribution: index 0 = the file, then items and their
/// members in the same order as the graph writer. Entity identities come from
/// [`vorpal_kg::layout_entity_identities`] — borrowed views of the single identity authority
/// (the [`vorpal_kg::layout_entity_paths`] convention) — so a reference resolves to exactly
/// the node the writer created, overloads included, without a rendered `String` per entity.
/// Spans are built in lockstep so each entity index maps to its byte range.
pub(crate) fn local_layout<'a>(items: &'a [OutlineItem<'_>]) -> LocalLayout<'a> {
  let entities = vorpal_kg::layout_entity_identities(items);
  let mut spans: Vec<(std::ops::Range<usize>, NodeId)> = vec![(0..usize::MAX, NodeId::new(0))];
  let mut idx = 1u64;
  for item in items {
    spans.push((item.entry.range.byte_offset.clone(), NodeId::new(idx)));
    idx += 1;
    for member in &item.members {
      spans.push((member.entry.range.byte_offset.clone(), NodeId::new(idx)));
      idx += 1;
    }
  }
  debug_assert_eq!(entities.len(), spans.len(), "layout entity/span count mismatch");
  // SpanCursor's contract is DOCUMENT order. Layout order (item, then its members) breaks
  // it for semantically-adopted members whose bytes live elsewhere in the file (Go methods
  // under their receiver type) — attribution silently lost every ref inside them until the
  // table was sorted. Each pair carries its layout id, so sorting cannot shift identity.
  spans.sort_by_key(|(range, _)| range.start);
  (entities, spans)
}

impl FileExtractor for OutlineExtractor {
  fn handles(&self, path: &str) -> bool {
    OutlineExtractor::handles(self, path)
  }

  fn extract_into<'i>(
    &self,
    interner: &'i vorpal_resolve::Interner,
    path: &str,
    source: &str,
    writer: &mut KgWriter,
    references: &mut Vec<Reference<'i>>,
  ) {
    // One extraction path for live and incremental ingest: build the product, apply it.
    if let Some(prod) = self.extract_product(path, source) {
      crate::pipeline::apply_product(interner, path, prod, writer, references);
    }
  }
}

#[cfg(test)]
mod identity_tests {
  use super::OutlineExtractor;
  use crate::extraction_identity as id;

  #[test]
  fn bundled_rule_buckets_are_independent_of_line_endings() {
    let lf = vorpal_outline::DEFAULT_OUTLINE_RULES.replace("\r\n", "\n");
    let crlf = lf.replace('\n', "\r\n");
    let counts = |source: &str| {
      super::bucket_docs(source).unwrap().into_iter()
        .map(|(lang, docs)| (lang, docs.len())).collect::<std::collections::HashMap<_, _>>()
    };
    assert_eq!(counts(&lf), counts(&crlf));
  }

  #[test]
  fn extraction_identity_distinguishes_grammar_and_rules() {
    assert_ne!(id(1, 2), id(1, 3), "a rules change must change identity");
    assert_ne!(id(1, 2), id(4, 2), "a grammar change must change identity");
    assert_ne!(id(1, 2), id(2, 1), "combine is order-sensitive, not a plain XOR");
    assert_eq!(id(7, 9), id(7, 9), "deterministic");
  }

  #[test]
  fn rules_digest_is_source_derived_and_stable() {
    // The default extractor and one compiled from the same default source agree; the digest is
    // a pure function of the rule bytes, so it is stable and non-zero.
    let a = OutlineExtractor::new().unwrap();
    let b = OutlineExtractor::from_rules(vorpal_outline::DEFAULT_OUTLINE_RULES).unwrap();
    assert_eq!(a.rules_digest(), b.rules_digest());
    assert_ne!(a.rules_digest(), 0);
  }

  #[test]
  fn with_sources_digest_is_canonical() {
    use super::RuleSource;
    let src = |origin: &str, yaml: &str| RuleSource {
      origin: origin.into(),
      yaml: yaml.into(),
    };
    // A rule document for an always-compiled builtin keeps the fixture cheap; the digest
    // logic under test is language-agnostic.
    let rule_a = "id: xa\nlanguage: Rust\nrole: item\nsymbolType: function\nrule: {kind: function_item, has: {field: name, pattern: $N}}\nname: '$N'\n";
    let rule_b = "id: xb\nlanguage: Rust\nrole: item\nsymbolType: function\nrule: {kind: function_item, has: {field: name, pattern: $M}}\nname: '$M'\n";

    // Empty sources are byte-for-byte the bundled digest — introducing this feature must not
    // re-key any existing pure-builtin index.
    assert_eq!(
      OutlineExtractor::with_sources(&[]).unwrap().rules_digest(),
      OutlineExtractor::new().unwrap().rules_digest()
    );
    // Source order never matters (canonical origin sort)…
    let ab = OutlineExtractor::with_sources(&[src("a.yml", rule_a), src("b.yml", rule_b)])
      .unwrap()
      .rules_digest();
    let ba = OutlineExtractor::with_sources(&[src("b.yml", rule_b), src("a.yml", rule_a)])
      .unwrap()
      .rules_digest();
    assert_eq!(ab, ba);
    // …but origin and content both do.
    let renamed = OutlineExtractor::with_sources(&[src("c.yml", rule_a), src("b.yml", rule_b)])
      .unwrap()
      .rules_digest();
    assert_ne!(ab, renamed, "origin participates in identity");
    let edited = OutlineExtractor::with_sources(&[src("a.yml", rule_b), src("b.yml", rule_b)])
      .unwrap()
      .rules_digest();
    assert_ne!(ab, edited, "content participates in identity");
    // Exact duplicates collapse; same origin with different contents is refused loudly.
    let deduped = OutlineExtractor::with_sources(&[src("a.yml", rule_a), src("a.yml", rule_a), src("b.yml", rule_b)])
      .unwrap()
      .rules_digest();
    assert_eq!(ab, deduped);
    let conflict = OutlineExtractor::with_sources(&[src("a.yml", rule_a), src("a.yml", rule_b)]);
    assert!(conflict.is_err(), "conflicting same-origin sources must be rejected");
  }
}
