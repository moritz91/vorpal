//! The doc-side dense channel sidecar (ENCODER_RESEARCH §8.2, option 2): at warm
//! time the vendored CodeRankEmbed encoder embeds definition SURFACES (the
//! sidecar's recipe of the [`SurfacePair`]) through the throughput GEMM path and
//! persists them as int8 codes + per-row scale + f16 rows keyed by node id
//! (`ann.dense`), with provenance beside them (`ann.dense.json`). At query time
//! the fixed-order query embedding — computed ONCE and shared with the rerank —
//! is scanned against the codes and the bounded top rescored on the f16 rows
//! (`vorpal_ann::dense`), producing the FIFTH fused RRF list: the only channel
//! that can surface a paraphrase target the lexical/learned channels never
//! score (the coordinator's framing fact 1).
//!
//! TWO-FIELD SURFACES (2026-09-03, replacing the one-recipe law): the sidecar and
//! the query-time rerank present DIFFERENT text to the encoder — see
//! [`SurfacePair`]. The record carries both labels (`surface` = the sidecar's,
//! `rerank_surface` = the rerank's); freshness demands both, so a flip of either
//! in code retrains instead of serving a mismatched pair.
//!
//! ALWAYS ON, FILLED IN THE BACKGROUND (owner decision 2026-09-02): the channel
//! needs no gate, budget or per-index verdict — a fresh sidecar is served at
//! whatever coverage it holds, a missing one contributes nothing, and a search
//! never waits on the fill (the warm runs in the daemon's warm thread or the
//! detached autowarm child; the fill commits AFTER the core tiers' stamp).
//!
//! STOP RULE (structural, pinned by measurement — see [`CoverageRule`]): embed
//! every non-Import definition something references (referential in-degree ≥ 1),
//! highest degree first, id ascending; unreferenced definitions are not embedded.
//! The "referenced OR exported" variant that would also cover public API entry
//! points with no in-tree caller (cpython's `PyList_Append`) measured as the
//! full-coverage regime in disguise and stays a bench-only sweep. The fill is RESUMABLE: it commits
//! checkpoints (`ann.dense` + `ann.dense.json`, tmp + rename each) whenever the
//! rows added since the last checkpoint reach the rows already committed
//! (geometric doubling — total rewrite volume ≤ 2× the final file, no tunable
//! interval; the first lands after the two rate-probe batches), and a later warm
//! on the same stamp / model / recipe pair continues at the recorded coverage. A new
//! generation rebuilds (cross-generation carry is a recorded lead). An explicit
//! cap (`--dense-budget-timeout`, `<root>/dense.budget`; human durations) ends a
//! round early; `<root>/dense.channel = off` turns the channel off.
//!
//! Batches are [`BATCH_SEQUENCES`] surfaces: the recorded sweep
//! (examples/sweep_encoder.rs) saturates from 256 sequences on (1369 vs 1444
//! GFLOPS at 1024 — within 5%), and 26-sequence batches run at 60% of that rate.
//!
//! DETERMINISM LAW: stamp-gated sidecar, never part of the generation id. The
//! encoder's throughput path measured bit-identical across rayon thread counts
//! (Stage A), and the int8 scan + f16 rescore are exact per row with a fixed
//! merge order, so a given sidecar answers identically at any thread count; its
//! COVERAGE at a given moment depends on how long the fill has run — recorded in
//! the provenance. Freshness retrains on any stamp, model-identity,
//! surface-pair (either label), or format change.
//!
//! Every problem here is a stated degradation: an unreadable or stale sidecar
//! simply leaves the channel out (the fusion serves its four lists) — never a
//! failed search, never a panic.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;

use vorpal_ann::dense::{RESCORE_OVERSAMPLE, quantize_row, rescore_f16, row_to_f16, scan_i8};
use vorpal_ann::encoder::CodeEncoder;
use vorpal_kg::{Kg, NodeId};

pub(crate) const SIDECAR_FILE: &str = "ann.dense";
pub(crate) const RECORD_FILE: &str = "ann.dense.json";
const MAGIC: &[u8; 4] = b"VDNS";
const VERSION: u32 = 1;
/// Fixed header: magic 4 + version 4 + stamp 8 + n 8 + dim 4 + pad 4.
const HEADER_BYTES: usize = 32;
/// Sequences per forward batch (module doc: the recorded sweep's saturation point).
pub(crate) const BATCH_SEQUENCES: usize = 256;

/// What text a definition presents to the encoder. Two consumers, two fields
/// ([`SurfacePair`]): the sidecar build embeds every covered definition once at
/// warm time (doc-side, on the throughput rung — a richer surface costs only the
/// background fill), while the query-time rerank re-encodes the fused pool's
/// cache-missed candidates on every query (query-side, on the fixed lanes — a
/// richer surface there multiplies query latency AND dilutes the exact-name
/// evidence the rerank exists to arbitrate; measured in BENCHMARKS
/// "Surface-recipe A/B"). Each label rides in `ann.dense.json` and the freshness
/// gate demands both.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
// The unpinned recipes are selected only by the bench-internals sweep seam.
#[cfg_attr(not(feature = "bench-internals"), allow(dead_code))]
pub(crate) enum SurfaceRecipe {
  /// `name signature basename` — the original rerank surface.
  Head,
  /// Head + the contiguous comment block immediately above the definition span
  /// (language family by extension; attribute/decorator lines between the
  /// comment and the definition are skipped).
  HeadDoc,
  /// HeadDoc + the head of the body: the definition span's first paragraph
  /// (lines up to the first blank line, or the span end) — for Python this is
  /// where the docstring lives.
  HeadDocBody,
  /// HeadDoc + the definition's source (pre-capped at [`CODE_BYTES_CAP`] bytes, then
  /// fitted to [`SURFACE_TOKEN_CAP`]) — the `code` representation of
  /// SEMANTIC_ENGINE §4.1, measured best on descriptive questions (§3, D2).
  HeadDocCode,
}

/// Source bytes a `HeadDocCode` surface reads before the token fit — bounds the
/// tokenization work of the fit for very large definitions (a class spanning a file).
pub(crate) const CODE_BYTES_CAP: usize = crate::textpostings::BODY_CAP;

impl SurfaceRecipe {
  pub(crate) fn label(self) -> &'static str {
    match self {
      SurfaceRecipe::Head => "name signature basename",
      SurfaceRecipe::HeadDoc => "name signature basename doc",
      SurfaceRecipe::HeadDocBody => "name signature basename doc body",
      SurfaceRecipe::HeadDocCode => "name signature basename doc code",
    }
  }

  fn reads_source(self) -> bool {
    !matches!(self, SurfaceRecipe::Head)
  }

  /// The sweep seam's spelling of a recipe (`head` | `doc` | `body`).
  #[cfg(feature = "bench-internals")]
  fn parse(value: &str) -> Option<SurfaceRecipe> {
    match value {
      "head" => Some(SurfaceRecipe::Head),
      "doc" => Some(SurfaceRecipe::HeadDoc),
      "body" => Some(SurfaceRecipe::HeadDocBody),
      "code" => Some(SurfaceRecipe::HeadDocCode),
      _ => None,
    }
  }
}

/// The two surface fields: what the SIDECAR embeds per covered definition and
/// what the RERANK re-encodes per candidate. The measured pin (BENCHMARKS
/// "Two-field surfaces", 2026-09-03; 55 / 54 / 54-query sets) is the rich
/// `HeadDocBody` sidecar over the `Head` rerank: the sidecar's 4–5× tokens are
/// paid once, doc-side, on the throughput rung; the query path encodes the same
/// head surfaces as v0.7.0 (latency indistinguishable run to run, the exact-name
/// evidence intact — the one-recipe rich pair cost 3.3–5.9 s/query and 0.017
/// all-NDCG on this repo). Against head/head the pair is a wash on the shipping
/// configuration's all-NDCG (vorpal +0.006, cpython −0.007, kernel −0.003 at
/// matched coverage), +0.006 to +0.021 channel-only on all three corpora, and
/// the only pair with paraphrase answers inside the dense top-100 in numbers
/// (3 → 11 of 28) and inside the fused top-25 at all (0 → 3): the evidence the
/// fusion's single-list ceiling (see [`DENSE_DEPTH_FACTOR`]) currently caps.
/// Cost stated: a capped kernel round covers ~4× fewer rows under this pair.
/// `VORPAL_SURFACE_RECIPE=<sidecar>/<rerank>` (`body/head`, `head/head`,
/// `body/body`; a bare `<recipe>` sets both — the one-recipe sweep) selects
/// another pair under `bench-internals` only.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct SurfacePair {
  pub sidecar: SurfaceRecipe,
  pub rerank: SurfaceRecipe,
}

/// D2 (SEMANTIC_ENGINE §9, approved 2026-12-16): the sidecar embeds the `code`
/// representation; the rerank keeps the head surface (its latency law, above).
const ACTIVE_SURFACES: SurfacePair =
  SurfacePair { sidecar: SurfaceRecipe::HeadDocCode, rerank: SurfaceRecipe::Head };

pub(crate) fn active_surface_pair() -> SurfacePair {
  #[cfg(feature = "bench-internals")]
  if let Ok(value) = std::env::var("VORPAL_SURFACE_RECIPE") {
    let (sidecar, rerank) = value.split_once('/').unwrap_or((value.as_str(), value.as_str()));
    return match (SurfaceRecipe::parse(sidecar), SurfaceRecipe::parse(rerank)) {
      (Some(sidecar), Some(rerank)) => SurfacePair { sidecar, rerank },
      _ => ACTIVE_SURFACES,
    };
  }
  ACTIVE_SURFACES
}

/// Which definitions the always-on fill embeds (the stop rule). Both are structural
/// — no size constant — and both were measured (BENCHMARKS "always-on fill", 2026-09-02):
/// `Referenced` (referential in-degree ≥ 1, highest degree first) held vorpal 0.705 /
/// cpython 0.396 / kernel 0.308 @129 K rows; `ReferencedOrExported` recovered cpython's
/// unreferenced public API (+0.012) but "exported" is nearly every non-`static` C
/// symbol and every `pub` item (90–94 % of these graphs), which brought the
/// full-coverage distractors back: vorpal 0.705 → 0.648, kernel 0.223 @183 K rows
/// (under the 0.313 gate), and a 9-hour kernel fill. `Referenced` is PINNED;
/// `VORPAL_DENSE_COVERAGE=referenced|referenced-or-exported` sweeps it under
/// `bench-internals`. The record carries the label; a resume under a different rule
/// starts over.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
// The exported variant is selected only by the bench-internals sweep seam.
#[cfg_attr(not(feature = "bench-internals"), allow(dead_code))]
pub(crate) enum CoverageRule {
  Referenced,
  ReferencedOrExported,
  /// Every definition that carries its own text (`textpostings::is_text_row` — the
  /// same rows as the `bm25text` tier), referential in-degree descending, id
  /// ascending, so a partial fill is the most-referenced prefix. D2 (SEMANTIC_ENGINE
  /// §9). The 2026-09-02 sweep above measured full coverage under plain RRF on
  /// name-like labels; the planner (milestone 3) re-measures it on those labels as
  /// the no-regression gate, and the vector store bounds the refill cost.
  Definitions,
}

impl CoverageRule {
  pub(crate) fn label(self) -> &'static str {
    match self {
      CoverageRule::Referenced => "referenced",
      CoverageRule::ReferencedOrExported => "referenced-or-exported",
      CoverageRule::Definitions => "definitions",
    }
  }
}

const ACTIVE_COVERAGE: CoverageRule = CoverageRule::Definitions;

pub(crate) fn active_coverage_rule() -> CoverageRule {
  #[cfg(feature = "bench-internals")]
  if let Ok(value) = std::env::var("VORPAL_DENSE_COVERAGE") {
    return match value.as_str() {
      "referenced" => CoverageRule::Referenced,
      "referenced-or-exported" => CoverageRule::ReferencedOrExported,
      "definitions" => CoverageRule::Definitions,
      _ => ACTIVE_COVERAGE,
    };
  }
  ACTIVE_COVERAGE
}

/// Per-surface token cap for the richer recipes — DERIVED, not tuned: the largest
/// token matrix the recorded sweep validated on this forward (batch 4096 ×
/// 24.9 tok = 101,959 tokens, `examples/sweep_encoder.rs`) divided by the build's
/// [`BATCH_SEQUENCES`], so a batch of capped surfaces can never exceed a matrix
/// the path was measured on (memory law: the SwiGLU buffers are
/// `tokens × inner × 4 B × 2`). The encoder's own `max_trained_positions`
/// (2048) is the hard clamp above this. A head (name, signature, path, doc) over the cap
/// is cut too: one line of minified code is all signature. Truncations are counted per build.
pub(crate) const SURFACE_TOKEN_CAP: usize = 101_959 / BATCH_SEQUENCES;

/// The comment syntax a file's extension implies — the family whose line
/// markers `leading_comment` recognizes. Unknown families yield no comment (the
/// surface falls back to the head recipe for that definition, counted).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CommentFamily {
  Slash,
  Hash,
  Dash,
  Semicolon,
}

fn comment_family(path: &str) -> Option<CommentFamily> {
  let basename = path.rsplit('/').next().unwrap_or(path);
  if basename == "Makefile" || basename == "CMakeLists.txt" || basename == "Dockerfile" {
    return Some(CommentFamily::Hash);
  }
  let extension = basename.rsplit('.').next().filter(|ext| *ext != basename)?;
  Some(match extension {
    "c" | "h" | "cc" | "cpp" | "cxx" | "hh" | "hpp" | "hxx" | "rs" | "go" | "java" | "js" | "jsx"
    | "mjs" | "cjs" | "ts" | "tsx" | "kt" | "kts" | "scala" | "swift" | "cs" | "zig" | "m" | "mm"
    | "php" | "dart" | "groovy" | "proto" | "v" | "sv" | "vue" | "svelte" | "css" | "scss"
    // Script inside markup: definitions in an HTML page are JavaScript, commented with //.
    | "html" | "htm" => {
      CommentFamily::Slash
    }
    "py" | "pyi" | "rb" | "sh" | "bash" | "zsh" | "pl" | "pm" | "yaml" | "yml" | "toml" | "cmake"
    | "mk" | "r" | "jl" | "nix" | "tcl" | "ps1" | "ex" | "exs" | "cr" => CommentFamily::Hash,
    "lua" | "hs" | "sql" | "elm" | "ada" | "adb" | "ads" => CommentFamily::Dash,
    "lisp" | "el" | "clj" | "cljs" | "cljc" | "scm" | "rkt" => CommentFamily::Semicolon,
    _ => return None,
  })
}

/// Whether a trimmed line is a comment line in `family`; returns the text with
/// the markers stripped.
fn comment_text(line: &str, family: CommentFamily) -> Option<&str> {
  let stripped = match family {
    CommentFamily::Slash => line
      .strip_prefix("///")
      .or_else(|| line.strip_prefix("//!"))
      .or_else(|| line.strip_prefix("//"))
      .or_else(|| line.strip_prefix("/**"))
      .or_else(|| line.strip_prefix("/*"))
      .or_else(|| line.strip_prefix("*/").map(|_| ""))
      .or_else(|| line.strip_prefix('*'))?,
    CommentFamily::Hash => line.strip_prefix('#')?,
    CommentFamily::Dash => line.strip_prefix("--")?,
    CommentFamily::Semicolon => line.strip_prefix(';')?,
  };
  Some(
    stripped
      .trim_start_matches(['#', '!', '*', '-', ';', '/'])
      .trim_end_matches("*/")
      .trim(),
  )
}

/// Whether a trimmed line sits legitimately between a doc comment and its
/// definition (Rust attributes, Python/Java decorators, C# attributes) — skipped,
/// never breaking the block's contiguity.
fn is_attribute_line(line: &str) -> bool {
  line.starts_with("#[") || line.starts_with('@') || (line.starts_with('[') && line.ends_with(']'))
}

/// The contiguous comment block immediately above the line containing
/// `span_start`, markers stripped, whitespace collapsed. Empty when there is none
/// (or the family is unknown).
pub(crate) fn leading_comment(bytes: &[u8], span_start: usize, path: &str) -> String {
  let Some(family) = comment_family(path) else {
    return String::new();
  };
  let span_start = span_start.min(bytes.len());
  let definition_line = bytes[..span_start]
    .iter()
    .rposition(|&b| b == b'\n')
    .map_or(0, |nl| nl + 1);
  let mut lines: Vec<String> = Vec::new();
  let mut end = definition_line;
  while end > 0 {
    let start = bytes[..end - 1]
      .iter()
      .rposition(|&b| b == b'\n')
      .map_or(0, |nl| nl + 1);
    let line = String::from_utf8_lossy(&bytes[start..end - 1]);
    let trimmed = line.trim();
    if trimmed.is_empty() {
      // A blank line above the definition (before any comment) breaks contiguity.
      break;
    }
    if is_attribute_line(trimmed) {
      end = start;
      continue;
    }
    match comment_text(trimmed, family) {
      Some(text) => {
        if !text.is_empty() {
          lines.push(text.to_string());
        }
      }
      None => break,
    }
    end = start;
  }
  lines.reverse();
  lines.join(" ")
}

/// The definition span's first paragraph: its lines up to (not including) the
/// first blank line, or the span end.
pub(crate) fn body_head(bytes: &[u8], span: (usize, usize)) -> String {
  let end = span.1.min(bytes.len());
  let start = span.0.min(end);
  let text = String::from_utf8_lossy(&bytes[start..end]);
  let mut out = String::new();
  for line in text.lines() {
    let trimmed = line.trim();
    if trimmed.is_empty() {
      break;
    }
    if !out.is_empty() {
      out.push(' ');
    }
    out.push_str(trimmed);
  }
  out
}

/// Builds candidate surfaces under the active recipe — shared by the sidecar
/// build and the rerank. Source bytes come through the indexed-source read
/// (digest-verified against the generation's product pack; a changed or
/// unreadable file falls back to the head recipe for that definition, counted),
/// cached per path for the builder's life (a build touches each covered file
/// once per batch order; the corpus's covered files bound the cache).
pub(crate) struct SurfaceBuilder {
  recipe: SurfaceRecipe,
  pack: Option<std::sync::Arc<crate::PackReader>>,
  files: std::collections::HashMap<String, Option<Vec<u8>>>,
  /// Definitions that fell back to the head recipe (no span, no readable/verified
  /// source, unknown comment family AND empty body head).
  pub fallbacks: usize,
  /// Definitions whose extra text was cut to fit [`SURFACE_TOKEN_CAP`].
  pub truncations: usize,
}

impl SurfaceBuilder {
  pub(crate) fn new(generation_dir: &Path, recipe: SurfaceRecipe) -> SurfaceBuilder {
    SurfaceBuilder {
      recipe,
      pack: recipe.reads_source().then(|| crate::cached_pack(generation_dir)).flatten(),
      files: std::collections::HashMap::new(),
      fallbacks: 0,
      truncations: 0,
    }
  }

  pub(crate) fn recipe(&self) -> SurfaceRecipe {
    self.recipe
  }

  fn file_bytes(&mut self, path: &str) -> Option<&[u8]> {
    if !self.files.contains_key(path) {
      let read = match crate::read_indexed_source_with(self.pack.as_deref(), path) {
        Ok(crate::IndexedRead::Verified(bytes)) | Ok(crate::IndexedRead::Unverified(bytes)) => Some(bytes),
        Ok(crate::IndexedRead::Changed) | Err(_) => None,
      };
      self.files.insert(path.to_string(), read);
    }
    self.files.get(path).and_then(|bytes| bytes.as_deref())
  }

  /// The surface for node `id`, fitted to the token cap through `encoder`.
  pub(crate) fn surface(&mut self, kg: &Kg, id: u64, encoder: &CodeEncoder) -> String {
    let Some(view) = kg.node(NodeId::new(id)) else {
      return String::new();
    };
    let head = surface_of(&view);
    if !self.recipe.reads_source() {
      return head;
    }
    let (start, end) = (view.span.0 as usize, view.span.1 as usize);
    let (path, recipe) = (view.path.to_string(), self.recipe);
    let extra = if end <= start {
      None
    } else {
      self.file_bytes(&path).map(|bytes| {
        let mut extra = leading_comment(bytes, start, &path);
        if recipe == SurfaceRecipe::HeadDocCode {
          let mut cut = end.min(start + CODE_BYTES_CAP);
          while cut > start && std::str::from_utf8(&bytes[start..cut]).is_err() {
            cut -= 1;
          }
          if !extra.is_empty() {
            extra.push(' ');
          }
          extra.push_str(&String::from_utf8_lossy(&bytes[start..cut]));
        }
        if recipe == SurfaceRecipe::HeadDocBody {
          let body = body_head(bytes, (start, end));
          if !body.is_empty() {
            if !extra.is_empty() {
              extra.push(' ');
            }
            extra.push_str(&body);
          }
        }
        extra
      })
    };
    match extra {
      Some(extra) if !extra.is_empty() => self.fit(encoder, head, extra),
      _ => {
        self.fallbacks += 1;
        self.fit_head(encoder, head)
      }
    }
  }

  /// `head + extra` cut so the whole surface fits [`SURFACE_TOKEN_CAP`]: each
  /// pass scales the extra text by the measured tokens-over-cap ratio (at a
  /// char boundary) until it fits — converges in a few passes since the ratio
  /// strictly shrinks the text.
  fn fit(&mut self, encoder: &CodeEncoder, head: String, mut extra: String) -> String {
    let mut surface = format!("{head} {extra}");
    let mut tokens = encoder.sequence_len(&surface);
    if tokens <= SURFACE_TOKEN_CAP {
      return surface;
    }
    self.truncations += 1;
    while tokens > SURFACE_TOKEN_CAP && !extra.is_empty() {
      let keep = (extra.len() * SURFACE_TOKEN_CAP / tokens).min(extra.len().saturating_sub(1));
      let boundary = extra
        .char_indices()
        .map(|(at, _)| at)
        .take_while(|&at| at <= keep)
        .last()
        .unwrap_or(0);
      extra.truncate(boundary);
      surface = if extra.is_empty() { head.clone() } else { format!("{head} {extra}") };
      tokens = encoder.sequence_len(&surface);
    }
    if tokens > SURFACE_TOKEN_CAP {
      // The head alone is over the cap: one line of minified code, whose signature is
      // the whole line. Cut it too, or one such definition sends its whole batch past
      // the matrix the path was measured on (and past the CUDA rung's longest sequence).
      self.truncations -= 1;
      return self.fit_head(encoder, head);
    }
    surface
  }

  /// `head` cut at a char boundary so it fits [`SURFACE_TOKEN_CAP`] (counted as a truncation).
  fn fit_head(&mut self, encoder: &CodeEncoder, head: String) -> String {
    if encoder.sequence_len(&head) <= SURFACE_TOKEN_CAP {
      return head;
    }
    self.truncations += 1;
    cut_to_tokens(head, SURFACE_TOKEN_CAP, |text| encoder.sequence_len(text))
  }
}

/// `text` cut at a char boundary until `tokens(text) <= cap`: each pass scales it by the
/// measured tokens-over-cap ratio, so it converges in a few passes.
fn cut_to_tokens(mut text: String, cap: usize, tokens: impl Fn(&str) -> usize) -> String {
  let mut count = tokens(&text);
  while count > cap && !text.is_empty() {
    let keep = (text.len() * cap / count).min(text.len().saturating_sub(1));
    let boundary = text.char_indices().map(|(at, _)| at).take_while(|&at| at <= keep).last().unwrap_or(0);
    text.truncate(boundary);
    count = tokens(&text);
  }
  text
}

/// The provenance record beside the sidecar — also the fill's CHECKPOINT: `coverage`
/// rows of the deterministic coverage order are committed, `complete` says whether
/// the referenced population is exhausted, and a later warm on the same stamp /
/// model / recipe resumes at `coverage`. Field order is canonical (BTreeMap
/// serialization) so rewrites are byte-reproducible.
#[derive(Clone, Debug)]
pub(crate) struct DenseRecord {
  pub stamp: u64,
  pub model_identity: u128,
  pub weights_digest: u128,
  /// The sidecar's surface recipe label — what every covered row embeds.
  pub surface: String,
  /// The rerank's surface recipe label — what the query-time rerank re-encodes
  /// per candidate. Distinct from `surface` under the two-field law; a record
  /// written before the field existed built under the one-recipe law, so it
  /// reads back equal to `surface`.
  pub rerank_surface: String,
  pub gemm_path: String,
  /// Rows committed — a prefix of the coverage order.
  pub coverage: usize,
  /// The stop rule's population: referenced (in-degree ≥ 1) + exported-only definitions.
  pub eligible: usize,
  /// Non-Import definitions with referential in-degree ≥ 1.
  pub referenced: usize,
  /// Exported definitions with no in-tree reference.
  pub exported_only: usize,
  /// The [`CoverageRule`] label the order was built under — a resume under another
  /// rule starts over (the population differs by construction).
  pub coverage_rule: String,
  /// Every non-Import definition (the fractions' denominator).
  pub population: usize,
  /// `coverage == eligible`.
  pub complete: bool,
  /// The explicit cap that ended the last fill round, if any (seconds).
  pub cap_secs: Option<f64>,
  /// This machine's measured encoder cost per token (the extrapolation rate).
  pub measured_s_per_token: f64,
  /// Tokens the covered rows carry in total (coverage × mean surface length).
  pub covered_tokens: u64,
  /// Definitions that fell back to the head recipe (richer recipes only).
  pub surface_fallbacks: u64,
  /// Definitions whose extra text was cut to [`SURFACE_TOKEN_CAP`].
  pub surface_truncations: u64,
  /// Embedding wall time accumulated over every fill round (resumes add to it).
  pub fill_secs: f64,
  /// Checkpoints committed over the sidecar's life.
  pub checkpoints: u64,
  /// Rows taken from the content-addressed vector store (`vecstore.rs`) instead of
  /// embedded, over every fill round.
  pub store_hits: u64,
  /// Rows embedded (store misses), over every fill round.
  pub store_misses: u64,
}

pub(crate) fn read_record(dir: &Path) -> Option<DenseRecord> {
  let text = fs::read_to_string(dir.join(RECORD_FILE)).ok()?;
  let value: serde_json::Value = serde_json::from_str(&text).ok()?;
  let u64_of = |key: &str| value.get(key)?.as_u64();
  let f64_of = |key: &str| value.get(key)?.as_f64();
  let str_of = |key: &str| value.get(key)?.as_str().map(str::to_string);
  let hex_of = |key: &str| u128::from_str_radix(value.get(key)?.as_str()?, 16).ok();
  let coverage = u64_of("coverage")? as usize;
  let population = u64_of("population")? as usize;
  // Records written by earlier builders carry fewer stop-rule fields: they stay
  // SERVABLE (same rows, same freshness keys) and the next fill starts over
  // because their `eligible` cannot match the stop rule's count.
  let referenced = u64_of("referenced").map_or(population, |n| n as usize);
  let surface = str_of("surface")?;
  // Pre-two-field records built under the one-recipe law: rerank = sidecar.
  let rerank_surface = str_of("rerank_surface").unwrap_or_else(|| surface.clone());
  Some(DenseRecord {
    stamp: u64_of("stamp")?,
    model_identity: hex_of("model_identity")?,
    weights_digest: hex_of("weights_digest")?,
    surface,
    rerank_surface,
    gemm_path: str_of("gemm_path")?,
    coverage,
    eligible: u64_of("eligible").map_or(referenced, |n| n as usize),
    referenced,
    exported_only: u64_of("exported_only").unwrap_or(0) as usize,
    // Records written before the label existed built under whichever rule their
    // `exported_only` count betrays (the referenced-only rule never counts one).
    coverage_rule: str_of("coverage_rule").unwrap_or_else(|| {
      if u64_of("exported_only").unwrap_or(0) > 0 {
        CoverageRule::ReferencedOrExported.label().to_string()
      } else {
        CoverageRule::Referenced.label().to_string()
      }
    }),
    population,
    complete: value
      .get("complete")
      .and_then(|v| v.as_bool())
      .unwrap_or(coverage == population),
    cap_secs: f64_of("cap_secs").or_else(|| f64_of("budget_secs")),
    measured_s_per_token: f64_of("measured_s_per_token")?,
    covered_tokens: u64_of("covered_tokens")?,
    surface_fallbacks: u64_of("surface_fallbacks").unwrap_or(0),
    surface_truncations: u64_of("surface_truncations").unwrap_or(0),
    fill_secs: f64_of("fill_secs").or_else(|| f64_of("build_secs"))?,
    checkpoints: u64_of("checkpoints").unwrap_or(0),
    store_hits: u64_of("store_hits").unwrap_or(0),
    store_misses: u64_of("store_misses").unwrap_or(0),
  })
}

pub(crate) fn write_record(dir: &Path, record: &DenseRecord) -> std::io::Result<()> {
  let mut fields: BTreeMap<&str, serde_json::Value> = BTreeMap::new();
  fields.insert("stamp", record.stamp.into());
  fields.insert("model_identity", format!("{:032x}", record.model_identity).into());
  fields.insert("weights_digest", format!("{:032x}", record.weights_digest).into());
  fields.insert("surface", record.surface.clone().into());
  fields.insert("rerank_surface", record.rerank_surface.clone().into());
  fields.insert("gemm_path", record.gemm_path.clone().into());
  fields.insert("coverage", (record.coverage as u64).into());
  fields.insert("eligible", (record.eligible as u64).into());
  fields.insert("referenced", (record.referenced as u64).into());
  fields.insert("exported_only", (record.exported_only as u64).into());
  fields.insert("coverage_rule", record.coverage_rule.clone().into());
  fields.insert("population", (record.population as u64).into());
  fields.insert("complete", record.complete.into());
  if let Some(cap) = record.cap_secs {
    fields.insert("cap_secs", cap.into());
    fields.insert("cap", crate::duration::render_duration(cap).into());
  }
  fields.insert("measured_s_per_token", record.measured_s_per_token.into());
  fields.insert("covered_tokens", record.covered_tokens.into());
  fields.insert("surface_fallbacks", record.surface_fallbacks.into());
  fields.insert("surface_truncations", record.surface_truncations.into());
  fields.insert("fill_secs", record.fill_secs.into());
  fields.insert("checkpoints", record.checkpoints.into());
  fields.insert("store_hits", record.store_hits.into());
  fields.insert("store_misses", record.store_misses.into());
  fields.insert("version", VERSION.into());
  let json = serde_json::to_string(&fields).map_err(std::io::Error::other)?;
  let tmp = dir.join(format!("{RECORD_FILE}.tmp"));
  fs::write(&tmp, format!("{json}\n"))?;
  fs::rename(tmp, dir.join(RECORD_FILE))
}

/// The head surface (`SurfaceRecipe::Head`): name, signature, basename — the
/// rerank's pinned field and the base every richer recipe extends.
pub(crate) fn surface_of(view: &vorpal_kg::NodeView<'_>) -> String {
  let basename = view.path.rsplit('/').next().unwrap_or(view.path);
  format!("{} {} {basename}", view.name, view.signature)
}

/// The stop rule's population, split for the record.
pub(crate) struct Eligible {
  /// The coverage order: eligible ids, referential in-degree descending, id ascending.
  pub order: Vec<u64>,
  /// Non-Import definitions with referential in-degree ≥ 1.
  pub referenced: usize,
  /// Exported (public-API) definitions with no in-tree reference — eligible too:
  /// they are exactly what users search for (cpython's `PyList_Append`).
  pub exported_only: usize,
  /// Every non-Import definition.
  pub population: usize,
}

/// Coverage order under `rule` (structural, see [`CoverageRule`]): every non-Import
/// definition that something references (referential in-degree ≥ 1), highest degree
/// first, id ascending; under `ReferencedOrExported` the exported-but-unreferenced
/// definitions (degree 0) follow every referenced one, in id order. Deterministic
/// for a generation, so a resumed fill continues the same prefix.
pub(crate) fn coverage_order(kg: &Kg, rule: CoverageRule) -> Eligible {
  let rows = crate::semantic_row_ids(kg);
  let population = rows.len();
  let mut referenced = 0usize;
  let mut exported_only = 0usize;
  let mut eligible: Vec<(usize, u64)> = rows
    .into_iter()
    .filter_map(|id| {
      let node = NodeId::new(id);
      let degree = kg.in_degree_referential(node);
      if rule == CoverageRule::Definitions {
        let is_row = kg.node(node).is_some_and(|view| crate::textpostings::is_text_row(&view));
        if is_row && degree >= 1 {
          referenced += 1;
        }
        return is_row.then_some((degree, id));
      }
      if degree >= 1 {
        referenced += 1;
        Some((degree, id))
      } else if rule == CoverageRule::ReferencedOrExported
        && kg.node(node).is_some_and(|view| view.exported)
      {
        exported_only += 1;
        Some((0, id))
      } else {
        None
      }
    })
    .collect();
  eligible.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
  Eligible {
    order: eligible.into_iter().map(|(_, id)| id).collect(),
    referenced,
    exported_only,
    population,
  }
}

/// The sidecar's four sections as typed slices: `(ids, scales, codes, halves)`.
type Sections<'a> = (&'a [u64], &'a [f32], &'a [i8], &'a [u16]);

/// Section offsets inside `ann.dense`, all 8-byte aligned.
struct Layout {
  ids: usize,
  scales: usize,
  codes: usize,
  halves: usize,
  end: usize,
}

fn layout(n: usize, dim: usize) -> Option<Layout> {
  let align = |at: usize| at.checked_add(7).map(|a| a & !7);
  let ids = HEADER_BYTES;
  let scales = align(ids.checked_add(n.checked_mul(8)?)?)?;
  let codes = align(scales.checked_add(n.checked_mul(4)?)?)?;
  let halves = align(codes.checked_add(n.checked_mul(dim)?)?)?;
  let end = align(halves.checked_add(n.checked_mul(dim)?.checked_mul(2)?)?)?;
  Some(Layout { ids, scales, codes, halves, end })
}

/// The rows a fill accumulates (and resumes from): parallel to the coverage order.
struct Rows {
  ids: Vec<u64>,
  scales: Vec<f32>,
  codes: Vec<i8>,
  halves: Vec<u16>,
}

impl Rows {
  fn len(&self) -> usize {
    self.ids.len()
  }
}

/// Serialize `rows` as `ann.dense` (tmp + fsync + rename) — the checkpoint write.
/// Returns the file size.
fn write_sidecar(dir: &Path, stamp: u64, dim: usize, rows: &Rows) -> Result<usize, String> {
  let n = rows.len();
  let layout = layout(n, dim).ok_or("dense sidecar: size overflows the layout")?;
  let mut bytes = vec![0u8; layout.end];
  bytes[0..4].copy_from_slice(MAGIC);
  bytes[4..8].copy_from_slice(&VERSION.to_le_bytes());
  bytes[8..16].copy_from_slice(&stamp.to_le_bytes());
  bytes[16..24].copy_from_slice(&(n as u64).to_le_bytes());
  bytes[24..28].copy_from_slice(&(dim as u32).to_le_bytes());
  bytes[layout.ids..layout.ids + n * 8].copy_from_slice(bytemuck::cast_slice(&rows.ids));
  bytes[layout.scales..layout.scales + n * 4].copy_from_slice(bytemuck::cast_slice(&rows.scales));
  bytes[layout.codes..layout.codes + n * dim].copy_from_slice(bytemuck::cast_slice(&rows.codes));
  bytes[layout.halves..layout.halves + n * dim * 2]
    .copy_from_slice(bytemuck::cast_slice(&rows.halves));
  let tmp = dir.join(format!("{SIDECAR_FILE}.tmp"));
  {
    let mut file = fs::File::create(&tmp).map_err(|e| format!("dense sidecar: {e}"))?;
    file.write_all(&bytes).map_err(|e| format!("dense sidecar: {e}"))?;
    file.sync_all().map_err(|e| format!("dense sidecar: {e}"))?;
  }
  fs::rename(&tmp, dir.join(SIDECAR_FILE)).map_err(|e| format!("dense sidecar: {e}"))?;
  Ok(layout.end)
}

/// Read a coherent sidecar's rows back for a resume. `None` (unreadable, or the
/// rows are not the coverage order's prefix — a foreign or corrupt file) means
/// start over.
fn read_rows(dir: &Path, stamp: u64, dim: usize, order: &[u64]) -> Option<Rows> {
  let sidecar = DenseSidecar::load(dir, stamp)?;
  if sidecar.dim != dim || sidecar.n > order.len() {
    return None;
  }
  let (ids, scales, codes, halves) = sidecar.sections()?;
  if ids != &order[..ids.len()] {
    return None;
  }
  Some(Rows {
    ids: ids.to_vec(),
    scales: scales.to_vec(),
    codes: codes.to_vec(),
    halves: halves.to_vec(),
  })
}

/// Commit a checkpoint: rows first, then the record (the record is the commit
/// point — a crash between leaves a header/record mismatch that `fresh_record`
/// rejects, and the next fill starts over).
fn checkpoint(
  dir: &Path,
  stamp: u64,
  dim: usize,
  rows: &Rows,
  record: &mut DenseRecord,
) -> Result<usize, String> {
  let bytes = write_sidecar(dir, stamp, dim, rows)?;
  record.coverage = rows.len();
  record.checkpoints += 1;
  write_record(dir, record).map_err(|e| format!("dense sidecar record: {e}"))?;
  Ok(bytes)
}

/// The background fill (module doc): embed the referenced population in coverage
/// order, RESUMING from a coherent checkpoint on the same stamp/model/recipe,
/// committing a checkpoint whenever the rows added since the last one match the
/// rows already committed (geometric doubling — the total rewrite volume stays
/// within 2× the final sidecar with no tunable interval; the first checkpoint
/// lands after the two rate-probe batches so a search sees coverage within
/// seconds), and stopping at the population's end or at `cap_secs` of this
/// round's wall clock (the explicit override). Returns the record as committed.
pub(crate) fn fill(
  kg: &Kg,
  dir: &Path,
  stamp: u64,
  encoder: &CodeEncoder,
  cap_secs: Option<f64>,
) -> Result<DenseRecord, String> {
  let round_started = std::time::Instant::now();
  let dim = encoder.dim();
  // Where rows are computed: the machine's shared encoder while it answers
  // (`VORPAL_QUERY_ENCODER=shared`), else the device ladder (GPU → platform sgemm →
  // fixed lanes), chosen once per encoder open; `rung.label()` is re-read at every
  // checkpoint so the record names the rung that built the rows — including a mid-fill
  // retirement or a server that stopped answering.
  let rung = encoder.doc_side();
  vorpal_kg::phase_stamp(&format!("dense: GEMM rung {}", rung.label()));
  let rule = active_coverage_rule();
  let Eligible { order, referenced: referenced_count, exported_only, population } =
    coverage_order(kg, rule);
  // `referenced` below is the stop rule's whole population under `rule`.
  let referenced = order.len();
  let surfaces = active_surface_pair();
  let mut builder = SurfaceBuilder::new(dir, surfaces.sidecar);
  let recipe = builder.recipe().label().to_string();
  // Resume: a coherent checkpoint on this stamp/model/recipe-pair/rule continues
  // (`fresh_record` demands both surface labels); anything else (older format,
  // other recipe or rule, torn pair) starts over.
  let resumed = fresh_record(dir, stamp, encoder)
    .filter(|record| record.coverage_rule == rule.label() && record.eligible == referenced)
    .and_then(|record| read_rows(dir, stamp, dim, &order).map(|rows| (record, rows)));
  let (mut record, mut rows) = match resumed {
    Some((record, rows)) => (record, rows),
    None => (
      DenseRecord {
        stamp,
        model_identity: encoder.model_identity(),
        weights_digest: encoder.weights_content_digest()?,
        surface: recipe.clone(),
        rerank_surface: surfaces.rerank.label().to_string(),
        gemm_path: rung.label(),
        coverage: 0,
        eligible: referenced,
        referenced: referenced_count,
        exported_only,
        coverage_rule: rule.label().to_string(),
        population,
        complete: referenced == 0,
        cap_secs: None,
        measured_s_per_token: 0.0,
        covered_tokens: 0,
        surface_fallbacks: 0,
        surface_truncations: 0,
        fill_secs: 0.0,
        checkpoints: 0,
        store_hits: 0,
        store_misses: 0,
      },
      Rows { ids: Vec::new(), scales: Vec::new(), codes: Vec::new(), halves: Vec::new() },
    ),
  };
  vorpal_kg::phase_stamp(&format!(
    "dense: eligible {referenced} of {population} definitions ({:.1}%: {referenced_count} referenced + {exported_only} exported-only; rule {}), resuming at {} (sidecar recipe {recipe:?}, rerank recipe {:?}{})",
    referenced as f64 * 100.0 / population.max(1) as f64,
    rule.label(),
    rows.len(),
    surfaces.rerank.label(),
    cap_secs.map_or(String::new(), |cap| format!(", cap {}", crate::duration::render_duration(cap))),
  ));
  if rows.len() >= referenced {
    record.complete = true;
    record.cap_secs = cap_secs;
    record.gemm_path = rung.label();
    checkpoint(dir, stamp, dim, &rows, &mut record)?;
    return Ok(record);
  }
  let mut committed = rows.len();
  let mut round_batches = 0usize;
  let mut round_tokens = 0u64;
  let mut round_embed_secs = 0.0f64;
  let mut fastest_per_token = f64::INFINITY;
  let mut cursor = rows.len();
  // Producer/consumer: while batch i runs its forward, batch i+1's surfaces are
  // built and tokenized on a scoped thread (the builder is the producer's; its
  // counters are folded in per batch), so the encoder never idles on surface
  // construction, file reads, or tokenization. Finished rows quantize in
  // parallel across rows (each row's quantization is independent — exact).
  let prepare = |builder: &mut SurfaceBuilder, from: usize| -> (Vec<String>, u64, usize, usize) {
    let end = (from + BATCH_SEQUENCES).min(referenced);
    let surfaces: Vec<String> = order[from..end]
      .iter()
      .map(|&id| builder.surface(kg, id, encoder))
      .collect();
    let tokens: u64 = surfaces.iter().map(|text| encoder.sequence_len(text) as u64).sum();
    let (fallbacks, truncations) = (builder.fallbacks, builder.truncations);
    builder.fallbacks = 0;
    builder.truncations = 0;
    (surfaces, tokens, fallbacks, truncations)
  };
  // The content-addressed vector store (`vecstore.rs`): rows already embedded for the
  // same surface text under this model and numeric path are read, not recomputed. The
  // partition follows the rung that actually computes the rows; any store failure
  // degrades to embedding every row, as before the store existed.
  let model = encoder.model_identity();
  let open_store = |family: &str| -> Option<crate::vecstore::VectorStore> {
    let root = crate::vecstore::store_root()?;
    match crate::vecstore::VectorStore::open(&root, model, dim, family) {
      Ok(store) => Some(store),
      Err(error) => {
        vorpal_kg::phase_stamp(&format!("dense: vector store unavailable ({error}); embedding every row"));
        None
      }
    }
  };
  let family_now = || rung.family();
  let mut store_family = family_now();
  let mut store = open_store(store_family);
  if let Some(store) = &store {
    vorpal_kg::phase_stamp(&format!("dense: vector store {store_family} holds {} rows", store.len()));
  }
  let mut next = prepare(&mut builder, cursor);
  loop {
    let end = (cursor + BATCH_SEQUENCES).min(referenced);
    let batch_ids = &order[cursor..end];
    let (surfaces, batch_tokens, fallbacks, truncations) = next;
    let texts: Vec<&str> = surfaces.iter().map(String::as_str).collect();
    if family_now() != store_family {
      store_family = family_now();
      store = open_store(store_family);
    }
    let keys: Vec<crate::vecstore::Key> =
      texts.iter().map(|text| crate::vecstore::key_of(&recipe, text)).collect();
    let mut cached: Vec<Option<Vec<f32>>> =
      store.as_ref().map_or_else(|| vec![None; keys.len()], |store| store.get_many(&keys));
    let misses: Vec<usize> = (0..keys.len()).filter(|&i| cached[i].is_none()).collect();
    let miss_texts: Vec<&str> = misses.iter().map(|&i| texts[i]).collect();
    let batch_started = std::time::Instant::now();
    let (computed, prepared) = std::thread::scope(|scope| {
      let producer = (end < referenced).then(|| {
        let builder = &mut builder;
        scope.spawn(move || prepare(builder, end))
      });
      let computed =
        if miss_texts.is_empty() { Ok(Vec::new()) } else { rung.embed(&miss_texts) };
      let prepared = producer.map(|handle| handle.join());
      (computed, prepared)
    });
    let computed = computed?;
    let elapsed = batch_started.elapsed().as_secs_f64();
    if computed.len() != misses.len() {
      return Err("dense sidecar: encoder returned a short batch (invariant)".to_string());
    }
    // The rows computed now go to the partition of the path that computed them (a GPU
    // fault during this batch files them as CPU rows), durably, before they are used.
    if !computed.is_empty() {
      if family_now() != store_family {
        store_family = family_now();
        store = open_store(store_family);
      }
      if let Some(open) = store.as_mut() {
        let rows: Vec<(crate::vecstore::Key, &[f32])> =
          misses.iter().zip(&computed).map(|(&i, row)| (keys[i], row.as_slice())).collect();
        if let Err(error) = open.append(&rows) {
          vorpal_kg::phase_stamp(&format!("dense: vector store append failed ({error}); continuing without it"));
          store = None;
        }
      }
    }
    record.store_hits += (keys.len() - misses.len()) as u64;
    record.store_misses += misses.len() as u64;
    let miss_tokens: u64 = miss_texts.iter().map(|text| encoder.sequence_len(text) as u64).sum();
    for (&i, row) in misses.iter().zip(computed) {
      cached[i] = Some(row);
    }
    let embedded: Vec<Vec<f32>> = cached.into_iter().map(Option::unwrap_or_default).collect();
    next = match prepared {
      Some(Ok(prepared)) => prepared,
      Some(Err(_)) => return Err("dense sidecar: surface producer panicked".to_string()),
      None => (Vec::new(), 0, 0, 0),
    };
    if embedded.len() != batch_ids.len() {
      return Err("dense sidecar: encoder returned a short batch (invariant)".to_string());
    }
    if embedded.iter().any(|row| row.len() != dim) {
      return Err("dense sidecar: encoder row width disagrees with dim (invariant)".to_string());
    }
    let at = rows.codes.len();
    let added = embedded.len();
    rows.codes.resize(at + added * dim, 0);
    rows.halves.resize(at + added * dim, 0);
    let mut scales = vec![0.0f32; added];
    {
      use rayon::prelude::*;
      rows.codes[at..]
        .par_chunks_exact_mut(dim)
        .zip(rows.halves[at..].par_chunks_exact_mut(dim))
        .zip(scales.par_iter_mut())
        .zip(embedded.par_iter())
        .for_each(|(((codes, halves), scale), row)| {
          *scale = quantize_row(row, codes);
          row_to_f16(row, halves);
        });
    }
    rows.scales.extend(scales);
    rows.ids.extend_from_slice(batch_ids);
    record.surface_fallbacks += fallbacks as u64;
    record.surface_truncations += truncations as u64;
    cursor = end;
    round_batches += 1;
    round_tokens += batch_tokens;
    round_embed_secs += elapsed;
    record.covered_tokens += batch_tokens;
    record.fill_secs += elapsed;
    // The second batch onward measures the rate (the first pays the weights' page-in).
    if round_batches >= 2 && miss_tokens > 0 {
      fastest_per_token = fastest_per_token.min(elapsed / miss_tokens as f64);
      record.measured_s_per_token = fastest_per_token;
    }
    let exhausted = cursor >= referenced;
    let capped = cap_secs.is_some_and(|cap| round_started.elapsed().as_secs_f64() >= cap);
    let due = rows.len() - committed >= committed.max(2 * BATCH_SEQUENCES);
    if exhausted || capped || due {
      record.complete = exhausted;
      record.cap_secs = if capped { cap_secs } else { None };
      record.gemm_path = rung.label();
      let bytes = checkpoint(dir, stamp, dim, &rows, &mut record)?;
      committed = rows.len();
      vorpal_kg::phase_stamp(&format!(
        "dense: checkpoint {} — {committed} of {referenced} rows ({:.1}%), {bytes} bytes, {:.0} tok/s this round, {:.1} tok/def{}",
        record.checkpoints,
        committed as f64 * 100.0 / referenced.max(1) as f64,
        round_tokens as f64 / round_embed_secs.max(1e-9),
        record.covered_tokens as f64 / committed.max(1) as f64,
        if exhausted { " — complete" } else if capped { " — cap reached" } else { "" },
      ));
      if exhausted || capped {
        break;
      }
    }
  }
  Ok(record)
}

/// Header check without mapping: `(n, dim)` when the file carries this format
/// and `stamp`.
fn peek_header(path: &Path, stamp: u64) -> Option<(usize, usize)> {
  let mut header = [0u8; HEADER_BYTES];
  let mut file = fs::File::open(path).ok()?;
  std::io::Read::read_exact(&mut file, &mut header).ok()?;
  if &header[0..4] != MAGIC || u32::from_le_bytes(header[4..8].try_into().ok()?) != VERSION {
    return None;
  }
  if u64::from_le_bytes(header[8..16].try_into().ok()?) != stamp {
    return None;
  }
  let n = u64::from_le_bytes(header[16..24].try_into().ok()?) as usize;
  let dim = u32::from_le_bytes(header[24..28].try_into().ok()?) as usize;
  Some((n, dim))
}

/// The record when the sidecar on disk is coherent for this generation, encoder
/// and surface pair (stamp, model identity, BOTH recipe labels, header row count
/// = record coverage, dim) — servable as-is at whatever coverage it holds, and
/// resumable. A record whose rerank label differs from the active pair's is
/// stale even though its rows would be identical: the pair is the sidecar's
/// identity, so a rerank-recipe flip in code retrains rather than serving a
/// pair nobody measured.
pub(crate) fn fresh_record(dir: &Path, stamp: u64, encoder: &CodeEncoder) -> Option<DenseRecord> {
  let record = read_record(dir)?;
  let (n, dim) = peek_header(&dir.join(SIDECAR_FILE), stamp)?;
  let surfaces = active_surface_pair();
  (record.stamp == stamp
    && record.model_identity == encoder.model_identity()
    && record.surface == surfaces.sidecar.label()
    && record.rerank_surface == surfaces.rerank.label()
    && record.coverage == n
    && dim == encoder.dim())
  .then_some(record)
}


/// How many dense rows the fusion's dense list carries, as a multiple of the
/// fusion pool — the candidate-generation lever measured in BENCHMARKS "Two-field
/// surfaces" (2026-09-03) and PINNED at the pool itself. Why depth cannot lift a
/// paraphrase answer on its own (the RRF bound, stated so the pin is not a guess):
/// the fusion truncates to the requested k before the rerank, every list is ≥ k
/// long, and a candidate only the dense list carries at rank r holds
/// `1/(K + r)` of fused mass while the k-th fused hit holds ≥ `1/(K + k − 1)` —
/// so r ≤ k − 1 is necessary, whatever the list's length. Rows beyond the pool
/// reach the fused top-k only through candidates another list ALSO carries,
/// which the sweep measured as a wash (vorpal / cpython, factors 1–4 and the
/// coverage-share projection). `VORPAL_DENSE_DEPTH=<factor>|share` re-selects a
/// sweep point under `bench-internals`: `<factor>` × pool, or `share` = pool ×
/// ⌈population / covered rows⌉ — the depth at which the dense list, scanning
/// only the covered share of the definition population, spends as many slots
/// per definition as the full-population lists spend with `pool`.
const DENSE_DEPTH_FACTOR: usize = 1;

/// The mapped sidecar: sections viewed zero-copy from the mapping.
pub(crate) struct DenseSidecar {
  store: vorpal_mem::MappedStore,
  n: usize,
  dim: usize,
  layout: Layout,
  /// The record's definition population (the `share` sweep point's numerator).
  #[cfg(feature = "bench-internals")]
  population: usize,
  /// The content key of the f16 rows, for the device cache; computed on the first
  /// GPU search only.
  device_key: std::sync::OnceLock<[u8; 32]>,
}

impl DenseSidecar {
  /// Map `dir`'s sidecar when its header carries `stamp` and its sections fit
  /// the file; `None` is always safe (the channel stays out).
  pub(crate) fn load(dir: &Path, stamp: u64) -> Option<DenseSidecar> {
    let path = dir.join(SIDECAR_FILE);
    let (n, dim) = peek_header(&path, stamp)?;
    let layout = layout(n, dim)?;
    let store = vorpal_mem::MappedStore::map_file(
      &path,
      vorpal_mem::StoreKind::AnnCodes,
      vorpal_mem::AccessPattern::Sequential,
      vorpal_mem::Hotness::Hot,
      &vorpal_mem::ResourcePolicy::probe(vorpal_mem::CorpusProbe::new(0, 0)),
    )
    .ok()?;
    if store.as_bytes().len() < layout.end {
      return None;
    }
    Some(DenseSidecar {
      store,
      n,
      dim,
      layout,
      #[cfg(feature = "bench-internals")]
      population: read_record(dir).map_or(n, |record| record.population),
      device_key: std::sync::OnceLock::new(),
    })
  }

  /// Row count — read by the bench-internals probes.
  #[cfg_attr(not(feature = "bench-internals"), allow(dead_code))]
  pub(crate) fn len(&self) -> usize {
    self.n
  }

  /// The dense list's length for a fusion pool of `pool` rows — see
  /// [`DENSE_DEPTH_FACTOR`].
  pub(crate) fn depth(&self, pool: usize) -> usize {
    #[cfg(feature = "bench-internals")]
    if let Ok(value) = std::env::var("VORPAL_DENSE_DEPTH") {
      if value == "share" {
        return pool.saturating_mul(self.population.div_ceil(self.n.max(1)));
      }
      if let Ok(factor) = value.parse::<usize>() {
        return pool.saturating_mul(factor);
      }
    }
    pool.saturating_mul(DENSE_DEPTH_FACTOR)
  }

  /// The four sections as typed slices — `None` if the mapping is misaligned.
  fn sections(&self) -> Option<Sections<'_>> {
    let bytes = self.store.as_bytes();
    let (n, dim) = (self.n, self.dim);
    let ids = bytemuck::try_cast_slice::<u8, u64>(&bytes[self.layout.ids..self.layout.ids + n * 8]).ok()?;
    let scales =
      bytemuck::try_cast_slice::<u8, f32>(&bytes[self.layout.scales..self.layout.scales + n * 4]).ok()?;
    let codes =
      bytemuck::try_cast_slice::<u8, i8>(&bytes[self.layout.codes..self.layout.codes + n * dim]).ok()?;
    let halves =
      bytemuck::try_cast_slice::<u8, u16>(&bytes[self.layout.halves..self.layout.halves + n * dim * 2])
        .ok()?;
    Some((ids, scales, codes, halves))
  }

  /// Every row: its node, and its vector's half-precision numbers, one vector after the other.
  pub(crate) fn rows(&self) -> Option<(&[u64], &[u16])> {
    self.sections().map(|(ids, _, _, halves)| (ids, halves))
  }

  /// The stored vector of a node, `None` where it has no row.
  pub(crate) fn vector(&self, id: u64) -> Option<Vec<f32>> {
    let (ids, _, _, halves) = self.sections()?;
    let row = ids.iter().position(|&row_id| row_id == id)?;
    let halves = &halves[row * self.dim..(row + 1) * self.dim];
    Some(halves.iter().map(|&half| vorpal_ann::encoder::f16_bits_to_f32(half)).collect())
  }

  /// The channel's ranked node ids for a fixed-order query embedding: int8 scan
  /// over `admit`ted rows to `RESCORE_OVERSAMPLE × pool`, f16 rescore, top `pool`.
  /// Serving cuts through [`DenseSidecar::search_scored`]; the bench-internals dense
  /// probe ranks the whole sidecar through this.
  #[cfg_attr(not(feature = "bench-internals"), allow(dead_code))]
  pub(crate) fn search(&self, query: &[f32], pool: usize, admit: &(dyn Fn(u64) -> bool + Sync)) -> Vec<u64> {
    self
      .search_scored(query, pool, admit)
      .into_iter()
      .take(pool)
      .map(|(id, _)| id)
      .collect()
  }

  /// [`DenseSidecar::search`] before the final `pool` cut, with each candidate's
  /// f16-rescored cosine: the whole rescored oversample (`RESCORE_OVERSAMPLE × pool`
  /// rows, cosine descending, row order breaking ties exactly as the rescore does).
  /// The fusion's dense-list laws (`DenseFusion` in `lib.rs`) decide the cut from
  /// these scores; taking the first `pool` ids reproduces `search` byte for byte.
  pub(crate) fn search_scored(
    &self,
    query: &[f32],
    pool: usize,
    admit: &(dyn Fn(u64) -> bool + Sync),
  ) -> Vec<(u64, f32)> {
    self.search_scored_on(gpu::wants(self.n), query, pool, admit)
  }

  /// [`DenseSidecar::search_scored`] with the backend chosen by the caller: `on_gpu`
  /// tries the device first.
  fn search_scored_on(
    &self,
    on_gpu: bool,
    query: &[f32],
    pool: usize,
    admit: &(dyn Fn(u64) -> bool + Sync),
  ) -> Vec<(u64, f32)> {
    if query.len() != self.dim || pool == 0 {
      return Vec::new();
    }
    let dim = self.dim;
    let Some((ids, scales, codes, halves)) = self.sections() else {
      return Vec::new();
    };
    let take = pool.saturating_mul(RESCORE_OVERSAMPLE);
    let found = if on_gpu { self.device_candidates(ids, halves, query, take, admit) } else { None };
    let candidates = match found {
      Some(found) => found,
      None => {
        let mut q_codes = vec![0i8; dim];
        let q_scale = quantize_row(query, &mut q_codes);
        scan_i8(codes, scales, dim, &q_codes, q_scale, take, |row| admit(ids[row]))
      }
    };
    rescore_f16(halves, dim, query, &candidates)
      .into_iter()
      .map(|(row, cosine)| (ids[row], cosine))
      .collect()
  }
}

impl DenseSidecar {
  /// The exact top `take` admitted rows from the GPU; `None` sends the query to the CPU
  /// scan. A GPU that fails is reported once and the CPU answers from then on.
  fn device_candidates(
    &self,
    ids: &[u64],
    halves: &[u16],
    query: &[f32],
    take: usize,
    admit: &(dyn Fn(u64) -> bool + Sync),
  ) -> Option<Vec<(usize, f32)>> {
    let key = *self.device_key.get_or_init(|| *blake3::hash(bytemuck::cast_slice(halves)).as_bytes());
    let matrix = gpu::matrix(key, halves, self.dim)?;
    let mut bits = vec![0u32; self.n.div_ceil(32)];
    let mut all = true;
    for (row, &id) in ids.iter().enumerate() {
      if admit(id) {
        bits[row / 32] |= 1 << (row % 32);
      } else {
        all = false;
      }
    }
    match matrix.search(query, take, (!all).then_some(&bits[..])) {
      Ok(found) => Some(found),
      Err(e) => {
        gpu::fail(&e);
        None
      }
    }
  }
}

/// The vector backend: where the dense channel's candidate scan runs.
///
/// `VORPAL_VECTOR_BACKEND` = `cpu` (the default: the int8 scan), `cuvs` (exact search on
/// the GPU through cuVS for every sidecar), or `auto` (the GPU from
/// [`gpu::AUTO_MIN_ROWS`] rows up, where it is measured to pay). Device matrices are
/// cached per process by the content of their rows, so every index root holding the
/// same rows (agents' copies seeded from one root) shares one device copy; the cache
/// keeps at most `VORPAL_CUVS_MAX_MB` (default 4096) and drops the matrix unused
/// longest first.
pub(crate) mod gpu {
  use std::collections::HashMap;
  use std::sync::{Arc, Mutex, OnceLock};

  use vorpal_ann::cuvs::DeviceMatrix;

  /// From this many rows `auto` sends a sidecar's scan to the GPU. Measured end to end
  /// (`examples/agents_bench.rs`, RTX 3080, the query encoder on the same GPU, both
  /// sharing it through `vorpal_ann::gpu`): from 25 530 rows the GPU is faster for one
  /// agent (13.9 against 11.2 ms per query) and ties or wins under 16 agents at once
  /// (p50 35 against 35 ms, p90 110 against 84, 282 against 339 queries a second); at
  /// 107 883 rows and beyond it wins clearly. Below, the CPU's scan takes about a
  /// millisecond and a device copy buys nothing.
  pub(crate) const AUTO_MIN_ROWS: usize = 25_000;

  #[derive(Clone, Copy, PartialEq, Eq, Debug)]
  pub(crate) enum Backend {
    Cpu,
    Cuvs,
    Auto,
  }

  pub(crate) fn backend() -> Backend {
    match std::env::var("VORPAL_VECTOR_BACKEND").as_deref() {
      Ok("cuvs") => Backend::Cuvs,
      Ok("auto") => Backend::Auto,
      _ => Backend::Cpu,
    }
  }

  static FAILED: OnceLock<String> = OnceLock::new();

  /// Whether a sidecar of `rows` rows should be scanned on the GPU.
  pub(crate) fn wants(rows: usize) -> bool {
    let wanted = match backend() {
      Backend::Cpu => false,
      Backend::Cuvs => true,
      Backend::Auto => rows >= AUTO_MIN_ROWS,
    };
    wanted && FAILED.get().is_none()
  }

  /// Report a GPU failure once; the CPU answers for the rest of the process.
  pub(crate) fn fail(error: &str) {
    if FAILED.set(error.to_string()).is_ok() {
      eprintln!("vorpal: vector search on the GPU is off for this process: {error}");
    }
  }

  struct Entry {
    matrix: Arc<DeviceMatrix>,
    used: u64,
  }

  #[derive(Default)]
  struct Cache {
    entries: HashMap<[u8; 32], Entry>,
    clock: u64,
  }

  static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();

  fn budget() -> usize {
    std::env::var("VORPAL_CUVS_MAX_MB")
      .ok()
      .and_then(|v| v.parse::<usize>().ok())
      .unwrap_or(4096)
      .saturating_mul(1 << 20)
  }

  /// The device matrix holding `halves`, uploaded on first use.
  pub(crate) fn matrix(key: [u8; 32], halves: &[u16], dim: usize) -> Option<Arc<DeviceMatrix>> {
    let cache = CACHE.get_or_init(Default::default);
    {
      let mut c = cache.lock().unwrap_or_else(|p| p.into_inner());
      c.clock += 1;
      let now = c.clock;
      if let Some(entry) = c.entries.get_mut(&key) {
        entry.used = now;
        return Some(entry.matrix.clone());
      }
    }
    if halves.len() * 2 > budget() {
      return None;
    }
    let matrix = match DeviceMatrix::upload(halves, dim) {
      Ok(m) => Arc::new(m),
      Err(e) => {
        fail(&e);
        return None;
      }
    };
    let mut c = cache.lock().unwrap_or_else(|p| p.into_inner());
    c.clock += 1;
    let now = c.clock;
    let entry = c.entries.entry(key).or_insert(Entry { matrix, used: now });
    entry.used = now;
    let found = entry.matrix.clone();
    let budget = budget();
    while c.entries.values().map(|e| e.matrix.bytes()).sum::<usize>() > budget {
      let Some(oldest) = c.entries.iter().filter(|(k, _)| **k != key).min_by_key(|(_, e)| e.used).map(|(k, _)| *k) else {
        break;
      };
      c.entries.remove(&oldest);
    }
    Some(found)
  }

  /// Device matrices held and their bytes, for measurements.
  #[allow(dead_code)]
  pub(crate) fn held() -> (usize, usize) {
    CACHE.get().map_or((0, 0), |cache| {
      let c = cache.lock().unwrap_or_else(|p| p.into_inner());
      (c.entries.len(), c.entries.values().map(|e| e.matrix.bytes()).sum())
    })
  }
}

#[cfg(test)]
mod record_tests {
  use super::{DenseRecord, SurfaceRecipe, read_record, write_record};

  fn record(surface: &str, rerank_surface: &str) -> DenseRecord {
    DenseRecord {
      stamp: 7,
      model_identity: 1,
      weights_digest: 2,
      surface: surface.to_string(),
      rerank_surface: rerank_surface.to_string(),
      gemm_path: "fixed-order".to_string(),
      coverage: 3,
      eligible: 4,
      referenced: 4,
      exported_only: 0,
      coverage_rule: "referenced".to_string(),
      population: 10,
      complete: false,
      cap_secs: None,
      measured_s_per_token: 0.5,
      covered_tokens: 60,
      surface_fallbacks: 1,
      surface_truncations: 0,
      fill_secs: 1.5,
      checkpoints: 1,
      store_hits: 0,
      store_misses: 0,
    }
  }

  #[test]
  fn both_surface_labels_round_trip_and_a_pre_two_field_record_reads_one_recipe() {
    let dir = std::env::temp_dir().join(format!("vorpal-dense-record-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let written = record(SurfaceRecipe::HeadDocBody.label(), SurfaceRecipe::Head.label());
    write_record(&dir, &written).unwrap();
    let read = read_record(&dir).unwrap();
    assert_eq!(read.surface, SurfaceRecipe::HeadDocBody.label());
    assert_eq!(read.rerank_surface, SurfaceRecipe::Head.label());
    // A record without the field (the one-recipe era) reads rerank = sidecar.
    let text = std::fs::read_to_string(dir.join(super::RECORD_FILE)).unwrap();
    let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
    value.as_object_mut().unwrap().remove("rerank_surface");
    std::fs::write(dir.join(super::RECORD_FILE), value.to_string()).unwrap();
    let legacy = read_record(&dir).unwrap();
    assert_eq!(legacy.rerank_surface, legacy.surface);
    std::fs::remove_dir_all(&dir).unwrap();
  }
}

#[cfg(test)]
mod surface_tests {
  use super::{body_head, leading_comment};

  #[test]
  fn an_over_long_head_is_cut_at_a_char_boundary_to_the_cap() {
    // One line of minified code: its signature is the whole line.
    let head = "λ=function(e){".repeat(400);
    let words = |text: &str| text.chars().count().div_ceil(3);
    let cut = super::cut_to_tokens(head.clone(), 398, words);
    assert!(words(&cut) <= 398 && words(&cut) > 300, "{}", words(&cut));
    assert!(head.starts_with(&cut));
    assert_eq!(super::cut_to_tokens("short".to_string(), 398, words), "short");
  }

  #[test]
  fn rust_doc_comment_block_is_collected_over_attributes() {
    let src = b"use x;\n\n/// Detect near-duplicate code.\n/// Second line.\n#[inline]\npub fn similar_pairs() {}\n";
    let at = String::from_utf8_lossy(src).find("pub fn").unwrap();
    assert_eq!(leading_comment(src, at, "a/b.rs"), "Detect near-duplicate code. Second line.");
  }

  #[test]
  fn blank_line_breaks_contiguity_and_unknown_family_yields_nothing() {
    let src = b"// far away\n\nfn f() {}\n";
    let at = String::from_utf8_lossy(src).find("fn f").unwrap();
    assert_eq!(leading_comment(src, at, "a.rs"), "");
    let py = b"# a hash comment\ndef g():\n    pass\n";
    let at = String::from_utf8_lossy(py).find("def g").unwrap();
    assert_eq!(leading_comment(py, at, "m.py"), "a hash comment");
    assert_eq!(leading_comment(py, at, "m.unknownext"), "");
    // A C preprocessor line is NOT a comment in the slash family.
    let c = b"#define X 1\nint h(void) {}\n";
    let at = String::from_utf8_lossy(c).find("int h").unwrap();
    assert_eq!(leading_comment(c, at, "h.c"), "");
  }

  #[test]
  fn c_block_comment_markers_are_stripped() {
    let src = b"/**\n * Allocate a socket buffer.\n * @size: bytes\n */\nstruct sk_buff *alloc_skb(void);\n";
    let at = String::from_utf8_lossy(src).find("struct sk_buff").unwrap();
    assert_eq!(leading_comment(src, at, "skbuff.h"), "Allocate a socket buffer. @size: bytes");
  }

  #[test]
  fn body_head_is_the_first_paragraph_of_the_span() {
    let src = b"def ingest(path):\n    \"\"\"Load folded stacks.\"\"\"\n    x = 1\n\n    return x\n";
    let end = src.len();
    assert_eq!(
      body_head(src, (0, end)),
      "def ingest(path): \"\"\"Load folded stacks.\"\"\" x = 1"
    );
    assert_eq!(body_head(src, (end, end)), "");
  }
}

#[cfg(test)]
mod rows_tests {
  use super::{DenseSidecar, Rows, quantize_row, row_to_f16, write_sidecar};

  /// What a host reads of the channel is what was written, row by row.
  #[test]
  fn every_row_comes_back_with_its_node() {
    let dim = 4;
    let mut rows = Rows { ids: vec![], scales: vec![], codes: vec![], halves: vec![] };
    for (id, row) in [(7u64, [1.0f32, 0.0, 0.0, 0.0]), (3, [0.0, 0.6, -0.8, 0.0])] {
      let (mut codes, mut halves) = (vec![0i8; dim], vec![0u16; dim]);
      rows.scales.push(quantize_row(&row, &mut codes));
      row_to_f16(&row, &mut halves);
      rows.ids.push(id);
      rows.codes.extend(codes);
      rows.halves.extend(halves);
    }
    let dir = tempfile::tempdir().unwrap();
    write_sidecar(dir.path(), 42, dim, &rows).unwrap();
    assert!(DenseSidecar::load(dir.path(), 41).is_none(), "another generation's");
    let sidecar = DenseSidecar::load(dir.path(), 42).unwrap();
    let (ids, halves) = sidecar.rows().unwrap();
    assert_eq!((ids, halves), (&rows.ids[..], &rows.halves[..]));
    let second: Vec<f32> = halves[4..].iter().map(|&h| vorpal_ann::encoder::f16_bits_to_f32(h)).collect();
    assert_eq!(sidecar.vector(3).unwrap(), second);
  }
}

#[cfg(test)]
mod gpu_tests {
  //! The GPU path against the CPU path on one sidecar. Runs only where cuVS loads
  //! (`VORPAL_CUVS_LIB_DIR`, an NVIDIA GPU); elsewhere it reports the skip and passes.
  use super::{DenseSidecar, Rows, quantize_row, row_to_f16, write_sidecar};

  fn unit_rows(n: usize, dim: usize, seed: u64) -> Vec<Vec<f32>> {
    let mut s = seed;
    let mut next = || {
      s ^= s << 13;
      s ^= s >> 7;
      s ^= s << 17;
      (s >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
    };
    (0..n)
      .map(|_| {
        let row: Vec<f64> = (0..dim).map(|_| next()).collect();
        let norm = row.iter().map(|v| v * v).sum::<f64>().sqrt();
        row.iter().map(|v| (v / norm) as f32).collect()
      })
      .collect()
  }

  #[test]
  fn the_gpu_answers_as_an_exact_cpu_scan_would() {
    if let Err(e) = vorpal_ann::cuvs::available() {
      eprintln!("cuVS not available, skipped: {e}");
      return;
    }
    let (n, dim) = (12_000, 768);
    let mut rows = Rows { ids: Vec::new(), scales: Vec::new(), codes: Vec::new(), halves: Vec::new() };
    for (i, row) in unit_rows(n, dim, 3).iter().enumerate() {
      let mut codes = vec![0i8; dim];
      let mut halves = vec![0u16; dim];
      rows.scales.push(quantize_row(row, &mut codes));
      row_to_f16(row, &mut halves);
      rows.ids.push(1_000 + i as u64);
      rows.codes.extend(codes);
      rows.halves.extend(halves);
    }
    let dir = tempfile::tempdir().unwrap();
    write_sidecar(dir.path(), 42, dim, &rows).unwrap();
    let sidecar = DenseSidecar::load(dir.path(), 42).expect("sidecar");
    let exact = |query: &[f32], admit: &dyn Fn(u64) -> bool| {
      // Rescoring every admitted row is the exact answer under the rescore's own law.
      let all: Vec<(usize, f32)> = (0..n).filter(|&r| admit(rows.ids[r])).map(|r| (r, 0.0)).collect();
      vorpal_ann::dense::rescore_f16(&rows.halves, dim, query, &all)
    };
    for (seed, admit) in [(5u64, &(|_: u64| true) as &(dyn Fn(u64) -> bool + Sync)), (6, &|id: u64| id % 5 != 0)] {
      let query = unit_rows(1, dim, seed).remove(0);
      let gpu = sidecar.search_scored_on(true, &query, 50, admit);
      let cpu = sidecar.search_scored_on(false, &query, 50, admit);
      let want: Vec<(u64, f32)> =
        exact(&query, &|id| admit(id)).into_iter().take(200).map(|(r, c)| (rows.ids[r], c)).collect();
      assert_eq!(gpu.len(), 200);
      // Scores are the host rescore's, bit for bit; the rows are the exact top (a row
      // may swap with one tied to f16 precision at the cut).
      for (g, w) in gpu.iter().zip(&want) {
        assert!(g.0 == w.0 || (g.1 - w.1).abs() < 1e-3, "gpu {g:?} vs exact {w:?}");
      }
      assert!(gpu.iter().all(|(id, _)| admit(*id)));
      // The CPU's int8 scan agrees on the head of the list.
      let head = |l: &[(u64, f32)]| l.iter().take(10).map(|e| e.0).collect::<Vec<_>>();
      assert_eq!(head(&gpu), head(&cpu), "top 10, gpu vs cpu");
    }
  }
}

