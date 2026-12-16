//! The definition-text lexical tier (`bm25text`, docs/wip/SEMANTIC_ENGINE.md §3–§4): an
//! Okapi BM25 posting index over what a definition SAYS — its name, signature, tree-relative
//! path, the comment block above it and its body (capped) — where the name tier
//! (`postings.rs`) indexes only what it is CALLED.
//!
//! Why it exists (measured, SEMANTIC_ENGINE §3.2): on descriptive questions the name-only
//! channels are nearly blind (concept → code MRR 0.035 on Loom's knowledge class), while
//! BM25 over the definition text reaches 0.551 with no model at all, and it is the half of
//! the hybrid that carries domain vocabulary embeddings miss (vcs-lab commits).
//!
//! Same discipline as the name tier: **generation-stamped, warm-built, fallback-safe**. The
//! file lives in the generation directory beside `postings.bin`, its header carries the
//! node-segment stamp, and a search uses it only when that stamp matches the loaded graph;
//! a missing, torn, foreign or stale file simply leaves the channel out (no exhaustive
//! fallback: reading every source file per query is not a search path). Source text comes
//! only through `read_indexed_source_with`, which verifies bytes against the indexed
//! product's digest — a file changed since the generation was built contributes its head
//! (name, signature, path) and nothing else, so the tier never indexes text the graph does
//! not describe (revision consistency).
//!
//! Layout (`textpostings.bin`), little-endian, deterministic (tokens sorted bytewise, ids
//! ascending):
//!   [VTXP][version u32 = 1][stamp u64][node_count u64][doc_count u64][avgdl f64][token_count u64]
//!   doc lengths: node_count × u32 (token count of the row's text; 0 = not a row)
//!   token_count × { token_len u16, token bytes, postings_offset u64, postings_count u64 }
//!   postings pool: (node id u32, tf u16) — 6 bytes per posting, ids ascending per token

use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::path::Path;

use vorpal_kg::{Kg, NodeId};

pub(crate) const FILE: &str = "textpostings.bin";
const MAGIC: &[u8; 4] = b"VTXP";
const VERSION: u32 = 1;
const HEADER: usize = 48;
const POSTING: usize = 6;
/// Body bytes indexed per definition (after the leading comment) — the same order of
/// magnitude as the encoder's surface cap, so both halves of the hybrid see the same text.
pub(crate) const BODY_CAP: usize = 4096;

const BM25_K1: f32 = 1.2;
const BM25_B: f32 = 0.75;

/// Function words that carry no retrieval signal in prose queries; code tokens that are
/// also English (`for`, `if`, `in`) are dropped on both sides alike, so a query can never
/// match on them.
const STOPWORDS: &[&str] = &[
  "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "if", "in", "into", "is", "it",
  "its", "no", "not", "of", "on", "or", "so", "that", "the", "this", "to", "when", "with",
];

/// Tokens of a text for this tier — the tokenizer `evals/embed_arms.py` measured
/// (SEMANTIC_ENGINE §3): each alphanumeric run is split into parts (an acronym before a
/// capitalised word, capitalised/lowercase words, all-caps runs, digit runs:
/// `HTTPServer2` → `http`, `server`, `2`), parts of one character are dropped, and a run
/// of several parts is ALSO kept whole (`finishDrains` → `finish`, `drains`,
/// `finishdrains`), so an identifier quoted in a question matches exactly while its words
/// still match prose. Lowercased; stopwords dropped on both sides alike.
pub(crate) fn text_tokens(text: &str) -> Vec<String> {
  let mut out = Vec::new();
  let chars: Vec<char> = text.chars().collect();
  let mut at = 0;
  while at < chars.len() {
    if !chars[at].is_ascii_alphanumeric() {
      at += 1;
      continue;
    }
    let start = at;
    while at < chars.len() && chars[at].is_ascii_alphanumeric() {
      at += 1;
    }
    let run = &chars[start..at];
    let parts = split_run(run);
    let whole = parts.len() > 1;
    for part in &parts {
      if part.len() > 1 {
        out.push(part.to_ascii_lowercase());
      }
    }
    if whole {
      out.push(run.iter().collect::<String>().to_ascii_lowercase());
    }
  }
  out.retain(|t| !STOPWORDS.contains(&t.as_str()));
  out
}

/// One alphanumeric run's parts, as the regex
/// `[A-Z]+(?=[A-Z][a-z])|[A-Z]?[a-z]+|[A-Z]+|[0-9]+` finds them (leftmost, first
/// alternative that matches).
fn split_run(run: &[char]) -> Vec<String> {
  let (upper, lower, digit) =
    (|c: char| c.is_ascii_uppercase(), |c: char| c.is_ascii_lowercase(), |c: char| c.is_ascii_digit());
  let mut parts = Vec::new();
  let mut i = 0;
  while i < run.len() {
    let c = run[i];
    if upper(c) {
      let mut j = i;
      while j < run.len() && upper(run[j]) {
        j += 1;
      }
      // Alternative 1: an acronym followed by a capitalised word — stop before its capital.
      if j - i >= 2 && j < run.len() && lower(run[j]) {
        parts.push(run[i..j - 1].iter().collect());
        i = j - 1;
        continue;
      }
      // Alternative 2: one capital + lowercase letters.
      if j - i == 1 && j < run.len() && lower(run[j]) {
        let mut k = j;
        while k < run.len() && lower(run[k]) {
          k += 1;
        }
        parts.push(run[i..k].iter().collect());
        i = k;
        continue;
      }
      // Alternative 3: an all-caps run.
      parts.push(run[i..j].iter().collect());
      i = j;
    } else if lower(c) {
      let mut k = i;
      while k < run.len() && lower(run[k]) {
        k += 1;
      }
      parts.push(run[i..k].iter().collect());
      i = k;
    } else if digit(c) {
      let mut k = i;
      while k < run.len() && digit(run[k]) {
        k += 1;
      }
      parts.push(run[i..k].iter().collect());
      i = k;
    } else {
      i += 1;
    }
  }
  parts
}

/// The indexed text of one row: head (name, signature, tree-relative path) + leading
/// comment + body (capped at a char boundary). `bytes` = the verified source, if any.
pub(crate) fn row_text(view: &vorpal_kg::NodeView<'_>, root: &str, bytes: Option<&[u8]>) -> String {
  let rel = vorpal_kg::identity::tree_relative(view.path, root);
  let mut text = format!("{} {} {}", view.name, view.signature, rel);
  let (start, end) = (view.span.0 as usize, view.span.1 as usize);
  if let Some(bytes) = bytes
    && start < end
    && end <= bytes.len()
  {
    let comment = crate::dense::leading_comment(bytes, start, view.path);
    if !comment.is_empty() {
      text.push(' ');
      text.push_str(&comment);
    }
    let mut cut = end.min(start + BODY_CAP);
    while cut > start && std::str::from_utf8(&bytes[start..cut]).is_err() {
      cut -= 1;
    }
    text.push(' ');
    text.push_str(&String::from_utf8_lossy(&bytes[start..cut]));
  }
  text
}

/// Whether a node is a row of this tier: definitions that carry their own text —
/// callables, types, constants, variables, macros, aliases, routes, and fields or
/// properties whose VALUE is callable (`onScroll = () => {…}`, `x = function…`,
/// `f = lambda …` — the methods of JavaScript class bodies and object literals, which
/// the extractor models as fields). Plain fields, properties and enum members are part
/// of their parent's text; files, modules and packages have no span of their own;
/// imports and type parameters say nothing about behaviour.
pub(crate) fn is_text_row(view: &vorpal_kg::NodeView<'_>) -> bool {
  use vorpal_kg::SymbolKind as K;
  match view.kind {
    K::Class
    | K::Struct
    | K::Interface
    | K::Enum
    | K::Function
    | K::Method
    | K::Constructor
    | K::Variable
    | K::Constant
    | K::Macro
    | K::Union
    | K::TypeAlias
    | K::Route => true,
    K::Field | K::Property => is_callable_value(view.signature),
    _ => false,
  }
}

/// A field/property signature whose value is a function.
pub(crate) fn is_callable_value(signature: &str) -> bool {
  signature.contains("=>") || signature.contains("function") || signature.contains("lambda")
}

/// Build and atomically persist the tier for `kg` into `dir` (the generation directory),
/// stamped with `base_stamp`. Rows: [`is_text_row`] nodes.
pub fn build_text_postings(kg: &Kg, dir: &Path, base_stamp: u64) -> std::io::Result<()> {
  vorpal_kg::phase_stamp("textpostings: build start");
  let node_count = kg.node_count();
  let root = crate::embedding_root(kg);
  let pack = crate::cached_pack(dir);
  let mut files: HashMap<String, Option<Vec<u8>>> = HashMap::new();
  let mut lists: HashMap<String, Vec<(u32, u16)>> = HashMap::new();
  let mut lengths = vec![0u32; node_count];
  let (mut doc_count, mut length_sum) = (0u64, 0u64);
  for id in crate::semantic_row_ids(kg) {
    let Some(view) = kg.node(NodeId::new(id)) else { continue };
    if !is_text_row(&view) {
      continue;
    }
    let bytes = if view.span.0 < view.span.1 {
      files
        .entry(view.path.to_string())
        .or_insert_with(|| match crate::read_indexed_source_with(pack.as_deref(), view.path) {
          Ok(crate::IndexedRead::Verified(b)) | Ok(crate::IndexedRead::Unverified(b)) => Some(b),
          Ok(crate::IndexedRead::Changed) | Err(_) => None,
        })
        .as_deref()
    } else {
      None
    };
    let mut tokens = text_tokens(&row_text(&view, &root, bytes));
    if tokens.is_empty() {
      continue;
    }
    doc_count += 1;
    let length = tokens.len().min(u32::MAX as usize) as u32;
    lengths[id as usize] = length;
    length_sum += u64::from(length);
    tokens.sort_unstable();
    let mut index = 0;
    while index < tokens.len() {
      let mut run = 1;
      while index + run < tokens.len() && tokens[index + run] == tokens[index] {
        run += 1;
      }
      let tf = run.min(u16::MAX as usize) as u16;
      lists.entry(std::mem::take(&mut tokens[index])).or_default().push((id as u32, tf));
      index += run;
    }
  }
  let avgdl = if doc_count > 0 { length_sum as f64 / doc_count as f64 } else { 0.0 };
  let mut tokens: Vec<(String, Vec<(u32, u16)>)> = lists.into_iter().collect();
  tokens.sort_unstable_by(|a, b| a.0.cmp(&b.0));
  // Postings were pushed in semantic_row_ids order (ascending ids); keep the invariant
  // explicit for any future row order.
  for (_, postings) in &mut tokens {
    postings.sort_unstable_by_key(|p| p.0);
  }

  let mut out = Vec::with_capacity(HEADER + node_count * 4 + tokens.len() * 32);
  out.extend_from_slice(MAGIC);
  out.extend_from_slice(&VERSION.to_le_bytes());
  out.extend_from_slice(&base_stamp.to_le_bytes());
  out.extend_from_slice(&(node_count as u64).to_le_bytes());
  out.extend_from_slice(&doc_count.to_le_bytes());
  out.extend_from_slice(&avgdl.to_le_bytes());
  out.extend_from_slice(&(tokens.len() as u64).to_le_bytes());
  for length in &lengths {
    out.extend_from_slice(&length.to_le_bytes());
  }
  let mut offset = 0u64;
  for (token, postings) in &tokens {
    out.extend_from_slice(&(token.len() as u16).to_le_bytes());
    out.extend_from_slice(token.as_bytes());
    out.extend_from_slice(&offset.to_le_bytes());
    out.extend_from_slice(&(postings.len() as u64).to_le_bytes());
    offset += postings.len() as u64;
  }
  for (_, postings) in &tokens {
    for &(id, tf) in postings {
      out.extend_from_slice(&id.to_le_bytes());
      out.extend_from_slice(&tf.to_le_bytes());
    }
  }
  let tmp = dir.join(format!("{FILE}.tmp"));
  {
    let mut file = fs::File::create(&tmp)?;
    file.write_all(&out)?;
    file.sync_all()?;
  }
  fs::rename(&tmp, dir.join(FILE))?;
  vorpal_kg::phase_stamp("textpostings: build done");
  Ok(())
}

/// True iff `dir` holds a structurally valid tier stamped `stamp`.
pub fn text_postings_are_fresh(dir: &Path, stamp: u64) -> bool {
  let Ok(mut file) = fs::File::open(dir.join(FILE)) else { return false };
  let mut head = [0u8; 16];
  if std::io::Read::read_exact(&mut file, &mut head).is_err() {
    return false;
  }
  &head[0..4] == MAGIC
    && u32::from_le_bytes([head[4], head[5], head[6], head[7]]) == VERSION
    && u64::from_le_bytes(head[8..16].try_into().unwrap_or_default()) == stamp
}

/// A loaded definition-text posting index.
pub struct TextPostings {
  stamp: u64,
  tokens: HashMap<String, (u64, u64)>,
  pool: Vec<u8>,
  lengths: Vec<u32>,
  doc_count: u64,
  avgdl: f32,
}

impl TextPostings {
  /// Load the tier from `dir`, if present and structurally sound (`None` = leave the
  /// channel out). Counts are bounds-checked against the byte length before allocating.
  pub fn load(dir: &Path) -> Option<TextPostings> {
    let bytes = fs::read(dir.join(FILE)).ok()?;
    if bytes.len() < HEADER || &bytes[0..4] != MAGIC {
      return None;
    }
    let u64_at = |at: usize| -> Option<u64> { Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?)) };
    if u32::from_le_bytes(bytes[4..8].try_into().ok()?) != VERSION {
      return None;
    }
    let stamp = u64_at(8)?;
    let node_count = usize::try_from(u64_at(16)?).ok()?;
    let doc_count = u64_at(24)?;
    let avgdl = f64::from_le_bytes(bytes.get(32..40)?.try_into().ok()?) as f32;
    let token_count = usize::try_from(u64_at(40)?).ok()?;
    if node_count > bytes.len() / 4 || token_count > bytes.len() / 18 {
      return None;
    }
    let mut at = HEADER;
    let lengths: Vec<u32> = bytes
      .get(at..at.checked_add(node_count.checked_mul(4)?)?)?
      .chunks_exact(4)
      .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
      .collect();
    at += node_count * 4;
    let mut tokens = HashMap::with_capacity(token_count);
    for _ in 0..token_count {
      let len = u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?) as usize;
      at += 2;
      let token = std::str::from_utf8(bytes.get(at..at + len)?).ok()?.to_string();
      at += len;
      let offset = u64_at(at)?;
      let count = u64_at(at + 8)?;
      at += 16;
      tokens.insert(token, (offset, count));
    }
    let pool = bytes.get(at..)?.to_vec();
    Some(TextPostings { stamp, tokens, pool, lengths, doc_count, avgdl })
  }

  pub fn stamp(&self) -> u64 {
    self.stamp
  }

  fn list(&self, token: &str) -> Option<&[u8]> {
    let &(offset, len) = self.tokens.get(token)?;
    let start = usize::try_from(offset).ok()?.checked_mul(POSTING)?;
    let end = start.checked_add(usize::try_from(len).ok()?.checked_mul(POSTING)?)?;
    self.pool.get(start..end)
  }

  /// BM25 over the definition text: every ADMITTED row matching ANY query token (union),
  /// scored in sorted, deduplicated token order, ranked (score desc, id asc), truncated to
  /// `pool`. Scores are returned for score-level fusion. Empty when the query has no
  /// indexable token.
  pub fn ranked(&self, query: &str, pool: usize, admit: impl Fn(u32) -> bool) -> Vec<(u64, f32)> {
    let mut query_tokens = text_tokens(query);
    query_tokens.sort_unstable();
    query_tokens.dedup();
    if query_tokens.is_empty() || self.avgdl <= 0.0 || pool == 0 {
      return Vec::new();
    }
    let mut scores: HashMap<u32, f32> = HashMap::new();
    for token in &query_tokens {
      let Some(list) = self.list(token) else { continue };
      let df = (list.len() / POSTING) as f64;
      let idf = (1.0 + (self.doc_count as f64 - df + 0.5) / (df + 0.5)).ln() as f32;
      for record in list.chunks_exact(POSTING) {
        let id = u32::from_le_bytes([record[0], record[1], record[2], record[3]]);
        let length = self.lengths.get(id as usize).copied().unwrap_or(0);
        if length == 0 || !admit(id) {
          continue;
        }
        let tf = f32::from(u16::from_le_bytes([record[4], record[5]]));
        let dl = length as f32;
        *scores.entry(id).or_insert(0.0) +=
          idf * tf * (BM25_K1 + 1.0) / (tf + BM25_K1 * (1.0 - BM25_B + BM25_B * dl / self.avgdl));
      }
    }
    let mut ranked: Vec<(u32, f32)> = scores.into_iter().collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    ranked.truncate(pool);
    ranked.into_iter().map(|(id, s)| (u64::from(id), s)).collect()
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn tokens_split_identifiers_and_drop_noise() {
    assert_eq!(
      text_tokens("Pack writer: feed appends while finish_drains in the PackWriter"),
      vec!["pack", "writer", "feed", "appends", "while", "finish", "drains", "pack", "writer", "packwriter"]
    );
    assert_eq!(text_tokens("HTTPServer2 x"), vec!["http", "server", "httpserver2"]);
    assert_eq!(text_tokens("landedConflictPaths"), vec!["landed", "conflict", "paths", "landedconflictpaths"]);
  }
}
