//! `cargo xtask taskeval` — the task-level retrieval eval (one parent revision per call).
//!
//! `evals/taskmine.py` turns a repository's history into tasks: a commit's subject is the
//! question, the code the commit changed is the answer, and both refer to the commit's
//! PARENT revision. `evals/taskeval.py` checks each parent out, indexes it, and calls this
//! command with the tasks asked against that revision. Here:
//!
//! 1. Labels: every task's changed pre-image byte ranges map to the INNERMOST enclosing
//!    definitions of this index (callables, types, macros, aliases, constants — not
//!    fields, imports or files). The definition with the most changed bytes is grade 3,
//!    any other with >= 10 % of the task's changed bytes grade 2, the rest grade 1. A
//!    change outside every definition (a top-level statement, an import) labels nothing;
//!    a task with no label at all is reported as `unlabelled`, never scored as a miss.
//! 2. Arms: the production ranking (`Searcher::records`, exactly what `vorpal search` and
//!    the MCP `search` tool return) plus every channel's own list
//!    (`Searcher::channel_lists_for_eval`), each to depth `--depth`.
//! 3. Corpus (`--corpus-dir`): the definition rows of this revision (id, eid, kind, name,
//!    tree-relative path, signature, text hash), their outgoing structural edges, and the
//!    definition texts in a store addressed by blake3 of the text — shared by every
//!    revision of the run, so the offline embedding arms embed each distinct text once
//!    and the store's growth measures cross-revision reuse directly.
//!
//! Output: one JSON line per task appended to `--out`. Scoring and aggregation are in
//! `evals/taskeval.py`, so new arms can be scored against unchanged label files.
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;
use serde_json::json;
use vorpal_index::{SearchFilter, Searcher};
use vorpal_kg::{EdgeType, Kg, NodeId, SymbolKind};

#[derive(Deserialize)]
struct Task {
  id: String,
  query: String,
  #[serde(default)]
  query_clean: Option<String>,
  #[serde(default)]
  files: Vec<TaskFile>,
  /// Labels given directly as durable ids (`eid:<32 hex>`), each grade 3 — the knowledge
  /// class, whose answer is the definition a statement is anchored to.
  #[serde(default)]
  eids: Vec<String>,
}

#[derive(Deserialize)]
struct TaskFile {
  path: String,
  ranges: Vec<[u32; 2]>,
}

/// Definition kinds a localisation answer can name.
fn is_definition(kind: SymbolKind) -> bool {
  matches!(
    kind,
    SymbolKind::Class
      | SymbolKind::Struct
      | SymbolKind::Interface
      | SymbolKind::Enum
      | SymbolKind::Function
      | SymbolKind::Method
      | SymbolKind::Constructor
      | SymbolKind::Variable
      | SymbolKind::Constant
      | SymbolKind::Macro
      | SymbolKind::Union
      | SymbolKind::TypeAlias
      | SymbolKind::Route
  )
}

struct Def {
  id: u64,
  eid: String,
  kind: SymbolKind,
  name: String,
  path: String,
  signature: String,
  span: (u32, u32),
}

/// Text of a definition for the embedding arms: the contiguous comment block directly
/// above it (doc comments, attributes skipped through), then its source, capped.
fn definition_text(source: &[u8], span: (u32, u32), cap: usize) -> String {
  let (start, end) = (span.0 as usize, (span.1 as usize).min(source.len()));
  if start >= end {
    return String::new();
  }
  let mut lead_start = start;
  let mut cursor = source[..start].iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
  // Walk back over whole lines while they are comments or attributes.
  while cursor > 0 {
    let prev_end = cursor - 1; // the '\n' ending the previous line
    let prev_start = source[..prev_end].iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let line = String::from_utf8_lossy(&source[prev_start..prev_end]);
    let t = line.trim_start();
    let is_comment = t.starts_with("//")
      || t.starts_with('#')
      || t.starts_with("/*")
      || t.starts_with('*')
      || t.starts_with("--")
      || t.starts_with('@');
    if !is_comment || t.is_empty() {
      break;
    }
    lead_start = prev_start;
    cursor = prev_start;
  }
  let lead = if lead_start < start {
    String::from_utf8_lossy(&source[lead_start..start]).into_owned()
  } else {
    String::new()
  };
  let body_cap = cap.saturating_sub(lead.len().min(cap / 2));
  let body_end = (start + body_cap).min(end);
  let mut body_end_char = body_end;
  while body_end_char > start && std::str::from_utf8(&source[start..body_end_char]).is_err() {
    body_end_char -= 1;
  }
  let lead = if lead.len() > cap / 2 { lead[lead.len() - cap / 2..].to_string() } else { lead };
  format!("{}{}", lead, String::from_utf8_lossy(&source[start..body_end_char]))
}

pub struct Args {
  pub index: PathBuf,
  pub root: PathBuf,
  pub tasks: PathBuf,
  pub out: PathBuf,
  pub corpus_dir: Option<PathBuf>,
  pub revision: String,
  pub depth: usize,
  /// Warm the search tiers (ANN, postings, learned model, dense sidecar) first, as the
  /// daemon does after every refresh, so the arms measure the served path.
  pub warm: bool,
  /// Token budgets for the context-assembly arms (`context@B`, `fill@B`).
  pub context_budgets: Vec<usize>,
}

pub fn run(a: Args) -> Result<()> {
  let root = a.root.canonicalize().with_context(|| format!("canonicalizing {}", a.root.display()))?;
  let root_s = root.to_string_lossy().into_owned();
  let mut warm_ms = 0u128;
  if a.warm {
    let t = Instant::now();
    vorpal_index::warm_ann_with(&a.index, vorpal_index::WarmOptions { dense_budget_secs: None, text_index: true })
      .map_err(|e| anyhow!("warming {}: {e}", a.index.display()))?;
    warm_ms = t.elapsed().as_millis();
  }
  let generation_dir = vorpal_kg::resolve_index_dir(&a.index);
  let kg = Kg::load(&generation_dir).map_err(|e| anyhow!("loading kg: {e}"))?;
  let generation = generation_dir.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();

  // Definitions by tree-relative path.
  let mut defs: Vec<Def> = Vec::new();
  let mut by_path: HashMap<String, Vec<usize>> = HashMap::new();
  for raw in 0..kg.node_count() as u64 {
    let Some(v) = kg.node(NodeId::new(raw)) else { continue };
    let callable_field = matches!(v.kind, SymbolKind::Field | SymbolKind::Property)
      && (v.signature.contains("=>") || v.signature.contains("function") || v.signature.contains("lambda"));
    if !is_definition(v.kind) && !callable_field {
      continue;
    }
    let rel = vorpal_kg::identity::tree_relative(v.path, &root_s).to_string();
    let eid = v.external_id.map(|e| format!("{e:032x}")).unwrap_or_default();
    by_path.entry(rel.clone()).or_default().push(defs.len());
    defs.push(Def {
      id: raw,
      eid,
      kind: v.kind,
      name: v.name.to_string(),
      path: rel,
      signature: v.signature.to_string(),
      span: v.span,
    });
  }

  let raw = std::fs::read_to_string(&a.tasks).with_context(|| format!("reading {}", a.tasks.display()))?;
  let tasks: Vec<Task> = serde_json::from_str(&raw).context("parsing tasks")?;
  let searcher = Searcher::open(&a.index).map_err(|e| anyhow!("opening {}: {e}", a.index.display()))?;
  let (ann_fresh, postings_fresh) = searcher.tiers();
  let dense = searcher.dense_status();

  let mut out = BufWriter::new(
    OpenOptions::new().create(true).append(true).open(&a.out).with_context(|| format!("opening {}", a.out.display()))?,
  );
  for task in &tasks {
    // Innermost-definition labelling.
    let mut weight: HashMap<usize, u64> = HashMap::new();
    let mut missing_files = Vec::new();
    for f in &task.files {
      let Some(candidates) = by_path.get(&f.path) else {
        missing_files.push(f.path.clone());
        continue;
      };
      for &[lo, hi] in &f.ranges {
        let overlapping: Vec<usize> = candidates
          .iter()
          .copied()
          .filter(|&d| {
            let (s, e) = defs[d].span;
            if lo == hi { s <= lo && lo < e } else { s < hi && lo < e }
          })
          .collect();
        for &d in &overlapping {
          let (s, e) = defs[d].span;
          // Innermost: drop d when another overlapping definition nests strictly inside it.
          let has_inner = overlapping.iter().any(|&o| {
            o != d && {
              let (os, oe) = defs[o].span;
              s <= os && oe <= e && (os, oe) != (s, e)
            }
          });
          if has_inner {
            continue;
          }
          let bytes = if lo == hi { 1 } else { u64::from(hi.min(e) - lo.max(s)) };
          *weight.entry(d).or_default() += bytes.max(1);
        }
      }
    }
    for e in &task.eids {
      let hex = e.strip_prefix("eid:").unwrap_or(e);
      if let Some(d) = defs.iter().position(|d| d.eid == hex) {
        *weight.entry(d).or_default() += 1_000_000;
      }
    }
    let total: u64 = weight.values().sum();
    let mut labelled: Vec<(usize, u64)> = weight.into_iter().collect();
    labelled.sort_by(|x, y| y.1.cmp(&x.1).then(defs[x.0].id.cmp(&defs[y.0].id)));
    let labels: Vec<_> = labelled
      .iter()
      .enumerate()
      .map(|(i, &(d, w))| {
        let grade = if i == 0 || w >= 1_000_000 { 3 } else if w * 10 >= total { 2 } else { 1 };
        let def = &defs[d];
        json!({"id": def.id, "eid": def.eid, "name": def.name, "kind": format!("{:?}", def.kind),
               "path": def.path, "grade": grade, "weight": w})
      })
      .collect();

    let mut arms = serde_json::Map::new();
    let mut latency = serde_json::Map::new();
    let variants: Vec<(&str, &str)> = std::iter::once(("subject", task.query.as_str()))
      .chain(task.query_clean.as_deref().filter(|c| *c != task.query).map(|c| ("clean", c)))
      .collect();
    for (variant, query) in &variants {
      let t = Instant::now();
      let hits = searcher
        .records(query, a.depth, &SearchFilter::default())
        .map_err(|e| anyhow!("search {query:?}: {e}"))?;
      latency.insert(format!("{variant}/vorpal"), json!(t.elapsed().as_micros() as u64));
      arms.insert(format!("{variant}/vorpal"), json!(hits.iter().map(|h| h.node.id).collect::<Vec<_>>()));
      let t = Instant::now();
      let lists = searcher.channel_lists_for_eval(query, a.depth).map_err(|e| anyhow!("channels {query:?}: {e}"))?;
      latency.insert(format!("{variant}/channels"), json!(t.elapsed().as_micros() as u64));
      for (name, list) in lists {
        let mut list = list;
        list.truncate(a.depth);
        arms.insert(format!("{variant}/{name}"), json!(list));
      }
      for &budget in &a.context_budgets {
        let t = Instant::now();
        let pack = searcher
          .context(query, budget, &SearchFilter::default())
          .map_err(|e| anyhow!("context {query:?}: {e}"))?;
        latency.insert(format!("{variant}/context@{budget}"), json!(t.elapsed().as_micros() as u64));
        arms.insert(
          format!("{variant}/context@{budget}"),
          json!(pack.items.iter().map(|i| i.node.id).collect::<Vec<_>>()),
        );
        // The naive alternative at the same budget: the ranking's hits in order, each
        // with its source (same cost model as the pack: head + body bytes / 4).
        let mut used = 0usize;
        let mut fill = Vec::new();
        for hit in &hits {
          let body = (hit.node.span[1].saturating_sub(hit.node.span[0]) as usize).min(2400);
          let cost = (hit.node.signature.len() + hit.node.path.len() + 40 + body).div_ceil(4);
          if used + cost > budget {
            break;
          }
          used += cost;
          fill.push(hit.node.id);
        }
        arms.insert(format!("{variant}/fill@{budget}"), json!(fill));
      }
    }
    let line = json!({
      "task": task.id, "revision": a.revision, "generation": generation,
      "labels": labels, "missing_files": missing_files,
      "tiers": {"ann": ann_fresh, "postings": postings_fresh, "dense": dense.map(|(rows, on)| json!({"rows": rows, "on": on}))},
      "arms": arms, "latency_us": latency, "warm_ms": warm_ms,
    });
    writeln!(out, "{line}")?;
  }
  out.flush()?;

  if let Some(dir) = &a.corpus_dir {
    dump_corpus(&kg, &defs, &root, dir, &a.revision)?;
  }
  println!("taskeval: {} tasks, {} definitions, generation {generation}", tasks.len(), defs.len());
  Ok(())
}

/// Rows + edges of this revision, and any not-yet-stored texts.
fn dump_corpus(kg: &Kg, defs: &[Def], root: &Path, dir: &Path, revision: &str) -> Result<()> {
  std::fs::create_dir_all(dir.join("rev"))?;
  let texts_path = dir.join("texts.jsonl");
  let mut known: HashSet<String> = HashSet::new();
  if let Ok(f) = File::open(&texts_path) {
    for line in BufReader::new(f).lines() {
      let line = line?;
      if let Some(h) = line.get(6..70) {
        known.insert(h.to_string()); // {"h":"<64 hex>",...}
      }
    }
  }
  let mut texts = BufWriter::new(OpenOptions::new().create(true).append(true).open(&texts_path)?);
  let mut rows = BufWriter::new(File::create(dir.join("rev").join(format!("{revision}.rows.jsonl")))?);
  let mut sources: HashMap<&str, Vec<u8>> = HashMap::new();
  let def_ids: HashSet<u64> = defs.iter().map(|d| d.id).collect();
  let (mut new_texts, mut reused) = (0usize, 0usize);
  for d in defs {
    let src = sources
      .entry(d.path.as_str())
      .or_insert_with(|| std::fs::read(root.join(&d.path)).unwrap_or_default());
    let text = definition_text(src, d.span, 4096);
    let h = blake3::hash(text.as_bytes()).to_hex().to_string();
    if known.insert(h.clone()) {
      writeln!(texts, "{}", json!({"h": h, "t": text}))?;
      new_texts += 1;
    } else {
      reused += 1;
    }
    let mut edges: Vec<(u64, &str)> = Vec::new();
    for (et, label) in [
      (EdgeType::CALLS, "calls"),
      (EdgeType::REFERENCES, "refs"),
      (EdgeType::IMPLEMENTS, "implements"),
      (EdgeType::OF_TYPE, "of_type"),
      (EdgeType::OVERRIDES, "overrides"),
      (EdgeType::HAS_METHOD, "has_method"),
    ] {
      for (to, _conf) in kg.outgoing_with_confidence(NodeId::new(d.id), et) {
        let to = to.raw();
        if def_ids.contains(&to) {
          edges.push((to, label));
        }
      }
    }
    writeln!(
      rows,
      "{}",
      json!({"id": d.id, "eid": d.eid, "kind": format!("{:?}", d.kind), "name": d.name, "path": d.path,
             "sig": d.signature, "h": h, "deg": kg.in_degree_referential(NodeId::new(d.id)), "out": edges})
    )?;
  }
  texts.flush()?;
  rows.flush()?;
  println!("corpus: {} rows, {new_texts} new texts, {reused} reused", defs.len());
  Ok(())
}
