//! Task-specific context assembly (docs/wip/SEMANTIC_ENGINE.md §4.4, milestone 3): the
//! smallest sufficient set of code for an engineering task, under a token budget.
//!
//! **Retrieval discovers where to look; the graph says what is connected.** Anchors are what
//! the caller names ([`ContextFocus`]: definitions, files) and the query planner's top hits
//! for its text (with their retrieval provenance). Around the strongest anchors
//! the graph adds what an engineer reads next — the callees (upstream), the callers
//! (downstream, with the call-site line), the nearest tests (through up to three calls,
//! [`crate::tests_for`]), and verified near-clones —
//! each labelled with the edge and its resolution grade. `similar` items come only from the
//! graph's MinHash `SIMILAR_TO` edges (measured token-shingle overlap).
//!
//! A definition the caller NAMES also brings `related` items: definitions of other files that
//! resemble it in wording and meaning though nothing links them ([`crate::related`]), such as its
//! counterpart in another language. They are a resemblance, not a relation: their `why` says so,
//! they carry no grade, enter as signatures only, and rank below every call and test.
//!
//! Definitions named in the focus are packed first, signature and source, the source cut to an
//! equal share of the budget where they don't all fit: they are what was asked for. The rest is
//! greedy by value per token: every candidate first enters as a one-line
//! signature (value order), then the most valuable are upgraded to their source while the
//! budget lasts. Values: a named definition = 1; the `r`-th most used definition of a named
//! file = 0.5/(1+r/4); anchor at fused rank `r` = 1/(1+r); a related item = its anchor's
//! value × the role factor (callee/caller 0.5, test 0.4 / calls between, similar 0.3, related 0.1), best kept. Tokens are
//! estimated as bytes / 4. Source text comes only through `read_indexed_source_with`
//! (verified against the generation), so line numbers and bodies match the graph that
//! answered; an unverifiable file contributes signatures only.
//!
//! Every pack names its generation: an answer is computed from exactly one generation
//! (the revision-consistency contract, §5).

use std::collections::HashMap;

use serde::Serialize;
use vorpal_kg::{EdgeType, Kg, NodeId};

use crate::records::{NodeRecord, node_record};
use crate::{SearchFilter, Searcher};

/// Anchors whose neighbourhoods are expanded.
const EXPANDED_ANCHORS: usize = 5;
/// Neighbours taken per relation per anchor (callers and tests most-used first; callees
/// most specific first).
const PER_RELATION: usize = 4;
/// Related definitions of one named definition; several named ones share [`RELATED_IN_ALL`].
const RELATED: usize = 5;
const RELATED_IN_ALL: usize = 8;
/// Source bytes of one item's body.
const BODY_BYTES: usize = 2400;
/// The anchors fetched from the planner: a floor, plus one per this many budget tokens —
/// a larger budget widens the search, not only the bodies.
const ANCHORS: usize = 20;
const TOKENS_PER_EXTRA_ANCHOR: usize = 200;
/// The value of a definition the caller names: the most a search hit can have, and more than
/// anything else a name brings in.
const NAMED_VALUE: f32 = 1.0;
/// A named definition's source is not cut below this; it then stays a signature.
const SHORTEST_CUT: usize = 160;

/// What a context is wanted for. Any part may be empty; with only `text` it is a question in
/// words.
#[derive(Debug, Clone, Default)]
pub struct ContextFocus {
  /// The task or question, searched by the query planner.
  pub text: String,
  /// Definitions the caller names, by durable id (`eid:<hex>`, as records carry it).
  pub definitions: Vec<String>,
  /// Files the caller names, by their path as the index records it (absolute, canonical).
  pub paths: Vec<String>,
}

impl ContextFocus {
  pub fn text(text: &str) -> ContextFocus {
    ContextFocus { text: text.to_string(), ..Default::default() }
  }
}

#[derive(Serialize, Debug, Clone)]
pub struct ContextItem {
  /// anchor | callee | caller | test | similar | related
  pub role: &'static str,
  #[serde(flatten)]
  pub node: NodeRecord,
  /// 1-based first and last line of the definition, when the source was verifiable.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub lines: Option<[u32; 2]>,
  /// Why the item is here: the retrieval channels of an anchor, or the edge to its anchor.
  pub why: String,
  /// Resolution grade of the edge to the anchor (related items only).
  #[serde(skip_serializing_if = "Option::is_none")]
  pub grade: Option<&'static str>,
  /// The anchor's node id (related items only).
  #[serde(skip_serializing_if = "Option::is_none")]
  pub anchor: Option<u64>,
  /// The definition's source (leading lines, capped) when the budget allowed it.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub source: Option<String>,
  pub value: f32,
  pub tokens: usize,
}

#[derive(Serialize, Debug)]
pub struct ContextPack {
  pub generation: String,
  /// The source revision and workspace that generation was built from, when recorded.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub source: Option<crate::source::SourceRecord>,
  pub budget_tokens: usize,
  pub used_tokens: usize,
  pub items: Vec<ContextItem>,
  /// Candidates that did not fit the budget even as a signature line, and definitions of a
  /// named file beyond its most used ones.
  pub omitted: usize,
  /// Named definitions and files this generation does not hold (deleted, renamed, excluded).
  #[serde(skip_serializing_if = "Vec::is_empty")]
  pub unresolved: Vec<String>,
}

/// One candidate's best offer: (value, role, why, edge grade, anchor).
type Offer = (f32, &'static str, String, Option<&'static str>, Option<u64>);

pub(crate) fn grade_label(confidence: u8) -> &'static str {
  match confidence {
    100.. => "exact",
    85..=99 => "constrained",
    1..=84 => "heuristic",
    0 => "structural",
  }
}

fn line_of(bytes: &[u8], offset: usize) -> u32 {
  1 + bytes[..offset.min(bytes.len())].iter().filter(|&&b| b == b'\n').count() as u32
}

/// `source` in at most `bytes`, cut after a whole line where one fits; `None` where the cut would
/// leave less than [`SHORTEST_CUT`].
fn cut_to(source: String, bytes: usize) -> Option<String> {
  const MARK: &str = "\n…";
  if source.len() <= bytes {
    return Some(source);
  }
  let mut end = bytes.checked_sub(MARK.len()).filter(|&end| end >= SHORTEST_CUT)?;
  while !source.is_char_boundary(end) {
    end -= 1;
  }
  let end = source[..end].rfind('\n').filter(|&line| line >= SHORTEST_CUT).unwrap_or(end);
  Some(format!("{}{MARK}", &source[..end]))
}

impl Searcher {
  /// The context pack for a task in words (see the module doc).
  pub fn context(
    &self,
    task: &str,
    budget_tokens: usize,
    filter: &SearchFilter,
  ) -> Result<ContextPack, Box<dyn std::error::Error>> {
    self.context_for(&ContextFocus::text(task), budget_tokens, filter)
  }

  /// The definitions `focus` names, as `(id, value, why)`, the names nothing answers to, and
  /// how many definitions of a named file went over its cap.
  #[allow(clippy::type_complexity)]
  fn named_anchors(&self, focus: &ContextFocus, is_row: impl Fn(u64) -> bool) -> (Vec<(u64, f32, String)>, Vec<String>, usize) {
    let kg: &Kg = &self.kg;
    let (mut named, mut unresolved, mut capped) = (Vec::new(), Vec::new(), 0);
    for eid in &focus.definitions {
      let nodes = eid
        .strip_prefix("eid:")
        .and_then(|hex| u128::from_str_radix(hex, 16).ok())
        .map(|id| kg.nodes_with_external_id(id))
        .unwrap_or_default();
      if nodes.is_empty() {
        unresolved.push(eid.clone());
      }
      named.extend(nodes.iter().map(|node| (node.raw(), NAMED_VALUE, "named".to_string())));
    }
    if focus.paths.is_empty() {
      return (named, unresolved, capped);
    }
    let mut in_file: HashMap<&str, Vec<NodeId>> = focus.paths.iter().map(|path| (path.as_str(), Vec::new())).collect();
    for id in 0..kg.node_count() as u64 {
      if let Some(view) = kg.node(NodeId::new(id))
        && let Some(nodes) = in_file.get_mut(view.path)
        && is_row(id)
      {
        nodes.push(NodeId::new(id));
      }
    }
    for path in &focus.paths {
      let mut nodes = in_file.remove(path.as_str()).unwrap_or_default();
      if nodes.is_empty() {
        unresolved.push(path.clone());
      }
      nodes.sort_by_key(|&n| (std::cmp::Reverse(kg.in_degree_referential(n)), n.raw()));
      capped += nodes.len().saturating_sub(ANCHORS);
      let file = path.rsplit('/').next().unwrap_or(path);
      named.extend(
        nodes.iter().take(ANCHORS).enumerate().map(|(r, n)| (n.raw(), 0.5 / (1.0 + r as f32 / 4.0), format!("in {file}"))),
      );
    }
    (named, unresolved, capped)
  }

  /// Assemble the context pack for `focus` within `budget_tokens` (see the module doc).
  pub fn context_for(
    &self,
    focus: &ContextFocus,
    budget_tokens: usize,
    filter: &SearchFilter,
  ) -> Result<ContextPack, Box<dyn std::error::Error>> {
    let kg: &Kg = &self.kg;
    let hits = if focus.text.trim().is_empty() {
      Vec::new()
    } else {
      self.records(&focus.text, ANCHORS + budget_tokens / TOKENS_PER_EXTRA_ANCHOR, filter)?
    };
    let is_row = |id: u64| kg.node(NodeId::new(id)).is_some_and(|view| crate::textpostings::is_text_row(&view));
    // candidate id → (value, role, why, grade, anchor)
    let mut best: HashMap<u64, Offer> = HashMap::new();
    // A test that is a whole file (a JavaScript test file: its `it(...)` calls belong to the file)
    // → the definition it calls on the way to the anchor: its item shows that call's line.
    let mut file_tests: HashMap<u64, u64> = HashMap::new();
    let mut offer = |id: u64, value: f32, role: &'static str, why: String, grade: Option<&'static str>, anchor: Option<u64>| {
      let slot = best.entry(id).or_insert((f32::MIN, role, String::new(), None, None));
      if value > slot.0 {
        *slot = (value, role, why, grade, anchor);
      }
    };
    let (named, unresolved, capped) = self.named_anchors(focus, is_row);
    let asked: std::collections::HashSet<u64> =
      named.iter().filter(|(_, value, _)| *value == NAMED_VALUE).map(|&(id, ..)| id).collect();
    let mut anchors: Vec<(u64, f32)> = hits
      .iter()
      .enumerate()
      .filter(|(_, hit)| is_row(hit.node.id))
      .map(|(rank, hit)| (hit.node.id, 1.0 / (1.0 + rank as f32)))
      .collect();
    for (hit, &(id, value)) in hits.iter().filter(|h| is_row(h.node.id)).zip(&anchors) {
      let channels: Vec<String> = hit.channels.iter().map(|c| format!("{}#{}", c.channel, c.rank)).collect();
      offer(id, value, "anchor", format!("search: {}", channels.join(" ")), None, None);
    }
    if !named.is_empty() {
      for (id, value, why) in named {
        anchors.push((id, value));
        offer(id, value, "anchor", why, None, None);
      }
      // Strongest first, each definition once, at its best value.
      anchors.sort_by(|a, b| b.1.total_cmp(&a.1));
      let mut seen = std::collections::HashSet::new();
      anchors.retain(|&(id, _)| seen.insert(id));
    }
    let by_degree = |mut ids: Vec<(NodeId, u8)>| {
      ids.sort_by_key(|&(n, _)| (std::cmp::Reverse(kg.in_degree_referential(n)), n.raw()));
      ids
    };
    // `VORPAL_CONTEXT_EXPAND=off`: anchors only (the graph-expansion ablation).
    let expanded = if std::env::var_os("VORPAL_CONTEXT_EXPAND").is_some_and(|v| v == "off") { 0 } else { EXPANDED_ANCHORS };
    // `VORPAL_CONTEXT_RELATED=off`: without them (their ablation).
    let related = std::env::var_os("VORPAL_CONTEXT_RELATED").is_none_or(|v| v != "off");
    for &(anchor, value) in anchors.iter().take(expanded) {
      let node = NodeId::new(anchor);
      let name = kg.node(node).map(|v| v.name.to_string()).unwrap_or_default();
      // Callees: exact before constrained, then the LEAST used first — the helpers
      // specific to this code, not the ubiquitous utilities every function calls.
      let mut callees = kg.outgoing_with_confidence(node, EdgeType::CALLS);
      callees.sort_by_key(|&(n, conf)| (std::cmp::Reverse(conf), kg.in_degree_referential(n), n.raw()));
      for (n, conf) in callees.into_iter().filter(|&(n, c)| c >= 85 && is_row(n.raw())).take(PER_RELATION) {
        offer(n.raw(), value * 0.5, "callee", format!("called by {name}"), Some(grade_label(conf)), Some(anchor));
      }
      let callers = by_degree(kg.incoming_with_confidence(node, EdgeType::CALLS));
      let users = callers.into_iter().filter(|&(n, _)| is_row(n.raw()) && !crate::tests_for::is_test_code(kg, n));
      for (n, conf) in users.filter(|&(_, c)| c >= 85).take(PER_RELATION) {
        offer(n.raw(), value * 0.5, "caller", format!("calls {name}"), Some(grade_label(conf)), Some(anchor));
      }
      // The nearest tests, through up to TESTS_DEPTH calls; a farther test is worth less.
      let tests = crate::tests_for::tests_for(kg, node, crate::tests_for::TESTS_DEPTH, PER_RELATION * 4);
      let is_file = |id: u64| kg.node(NodeId::new(id)).is_some_and(|v| v.kind == vorpal_kg::SymbolKind::File);
      for hit in tests.into_iter().filter(|hit| is_row(hit.test) || is_file(hit.test)).take(PER_RELATION) {
        if is_file(hit.test) {
          file_tests.entry(hit.test).or_insert(hit.via.first().copied().unwrap_or(anchor));
        }
        let why = match hit.via.first().and_then(|&v| kg.node(NodeId::new(v))) {
          Some(first) => format!("tests {name} through {} ({} calls)", first.name, hit.depth),
          None => format!("tests {name}"),
        };
        offer(hit.test, value * 0.4 / f32::from(hit.depth), "test", why, Some(grade_label(hit.confidence)), Some(anchor));
      }
      for (n, conf) in kg.outgoing_with_confidence(node, EdgeType::SIMILAR_TO).into_iter().take(PER_RELATION) {
        if is_row(n.raw()) {
          offer(n.raw(), value * 0.3, "similar", format!("near-clone of {name} ({conf}% shingles)"), None, Some(anchor));
        }
      }
      if related && asked.contains(&anchor) {
        let share = (RELATED_IN_ALL / asked.len()).clamp(1, RELATED);
        for (rank, hit) in self.related(node, share, false).unwrap_or_default().into_iter().enumerate() {
          // Best first among themselves, all below the farthest test.
          let value = value * 0.1 / (1.0 + rank as f32 / 10.0);
          offer(hit.id, value, "related", format!("similar to {name}, but nothing links them"), None, Some(anchor));
        }
      }
    }

    // Render each candidate: signature line always, source when upgraded.
    let pack = crate::cached_pack(&self.generation_dir);
    let mut files: HashMap<String, Option<Vec<u8>>> = HashMap::new();
    let mut candidates: Vec<ContextItem> = Vec::new();
    for (id, (value, role, why, grade, anchor)) in best {
      let Some(node) = node_record(kg, NodeId::new(id)) else { continue };
      let bytes = files
        .entry(node.path.clone())
        .or_insert_with(|| match crate::read_indexed_source_with(pack.as_deref(), &node.path) {
          Ok(crate::IndexedRead::Verified(b)) => Some(b),
          _ => None,
        })
        .as_deref();
      let (start, end) = (node.span[0] as usize, node.span[1] as usize);
      // A test file: the line of its first call toward the anchor, as its lines and source.
      let site = file_tests.get(&id).and_then(|&callee| {
        let at = kg
          .evidence_from(NodeId::new(id))
          .into_iter()
          .filter(|row| row.outcome == vorpal_kg::EvidenceOutcome::Edge && u64::from(row.to) == callee && EdgeType(row.etype).base() == EdgeType::CALLS)
          .map(|row| row.span_start as usize)
          .min()?;
        let b = bytes?;
        (at < b.len()).then(|| {
          let line_start = b[..at].iter().rposition(|&c| c == b'\n').map_or(0, |i| i + 1);
          let line_end = b[at..].iter().position(|&c| c == b'\n').map_or(b.len(), |i| at + i);
          let line = line_of(b, at);
          ([line, line], String::from_utf8_lossy(&b[line_start..line_end]).trim().to_string())
        })
      });
      let (lines, source) = match bytes {
        _ if site.is_some() => site.map(|(lines, text)| (Some(lines), Some(text))).unwrap_or_default(),
        Some(b) if start < end && end <= b.len() => {
          let mut cut = end.min(start + BODY_BYTES);
          while cut > start && std::str::from_utf8(&b[start..cut]).is_err() {
            cut -= 1;
          }
          let mut text = String::from_utf8_lossy(&b[start..cut]).into_owned();
          if cut < end {
            text.push_str("\n…");
          }
          (Some([line_of(b, start), line_of(b, end.saturating_sub(1))]), (role != "related").then_some(text))
        }
        _ => (None, None),
      };
      let head = node.signature.len() + node.path.len() + why.len() + 24;
      candidates.push(ContextItem {
        role,
        node,
        lines,
        why,
        grade,
        anchor,
        source,
        value,
        tokens: head.div_ceil(4),
      });
    }
    candidates.sort_by(|a, b| b.value.total_cmp(&a.value).then(a.node.id.cmp(&b.node.id)));

    let (named, related): (Vec<_>, Vec<_>) = candidates.into_iter().partition(|item| asked.contains(&item.node.id));
    let mut used = 0usize;
    let mut chosen: Vec<ContextItem> = Vec::new();
    let mut omitted = capped;
    let mut enter = |items: Vec<ContextItem>, chosen: &mut Vec<ContextItem>, used: &mut usize| {
      for item in items {
        if *used + item.tokens <= budget_tokens {
          *used += item.tokens;
          chosen.push(item);
        } else {
          omitted += 1;
        }
      }
    };
    // What was asked for: every signature, then the sources, each with an equal share of what is
    // left (what a short one leaves goes to those after it).
    enter(named, &mut chosen, &mut used);
    let asked_for = chosen.len();
    for (i, item) in chosen.iter_mut().enumerate() {
      let share = (budget_tokens - used) / (asked_for - i);
      item.source = item.source.take().and_then(|source| cut_to(source, share * 4));
      let extra = item.source.as_ref().map_or(0, |source| source.len().div_ceil(4));
      used += extra;
      item.tokens += extra;
    }
    // Around it: signatures in value order, then upgrades to source in value order.
    enter(related, &mut chosen, &mut used);
    for item in &mut chosen[asked_for..] {
      let extra = item.source.as_ref().map_or(0, |source| source.len().div_ceil(4));
      if used + extra <= budget_tokens {
        used += extra;
        item.tokens += extra;
      } else {
        item.source = None;
      }
    }
    // Present anchors in rank order, each followed by its related items.
    let anchor_order: HashMap<u64, usize> = anchors.iter().enumerate().map(|(r, &(id, _))| (id, r)).collect();
    chosen.sort_by_key(|item| {
      let group = item.anchor.or(Some(item.node.id)).and_then(|a| anchor_order.get(&a).copied()).unwrap_or(usize::MAX);
      (group, item.role != "anchor", std::cmp::Reverse((item.value * 1e6) as i64), item.node.id)
    });
    Ok(ContextPack {
      generation: self.generation(),
      source: None,
      budget_tokens,
      used_tokens: used,
      items: chosen,
      omitted,
      unresolved,
    })
  }
}
