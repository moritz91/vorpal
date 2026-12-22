//! Definitions elsewhere that resemble one definition: a counterpart in another language, a second
//! implementation of the same rule, a sibling written after the same pattern. Nothing in the code
//! links them, so no traversal reaches them; changing one without looking at the other is how they
//! drift apart.
//!
//! **A resemblance, never an edge.** It is computed for the question, from the tiers search already
//! has, and is not stored in the graph: BM25 over the definition text (`textpostings.rs`) with the
//! definition's own text as the query, and the cosine of the vectors in the dense sidecar where it
//! is present (the definition's stored vector is the query, so no encoder runs). Without the text
//! tier there is no answer. The words decide what counts; the vectors help to order it: what they
//! alone brought up was right 0 to 10% of the time (docs/wip/SEMANTIC_ENGINE.md §10, related code).

use std::collections::{HashMap, HashSet};

use vorpal_kg::{EdgeType, Kg, NodeId, SymbolKind};

use crate::Searcher;
use crate::textpostings::TextPostings;

/// How far down each list a candidate may stand.
const DEPTH: usize = 50;
/// Rank fusion: 1/(this + rank) from each list.
const RANK_OFFSET: f32 = 10.0;

/// The least share of the definition's own BM25 score that counts as a resemblance. Without a floor
/// a definition that has no counterpart would be given its nearest strangers.
const MIN_WORDS: f32 = 0.2;

/// One definition that resembles the asked one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Related {
  pub id: u64,
  /// Its BM25 score for the asked definition's text, as a share of that definition's own score:
  /// 1 = as good a match as the definition itself.
  pub words: f32,
  /// Cosine of the two vectors, where the vectors rank it high too.
  pub meaning: Option<f32>,
}

/// Everything one structural step away from `node`: what it calls, uses, implements or contains,
/// what does so to it.
fn linked(kg: &Kg, node: NodeId) -> HashSet<u64> {
  const LINKS: [EdgeType; 8] = [
    EdgeType::CALLS,
    EdgeType::REFERENCES,
    EdgeType::IMPLEMENTS,
    EdgeType::OF_TYPE,
    EdgeType::OVERRIDES,
    EdgeType::HAS_METHOD,
    EdgeType::HAS_FIELD,
    EdgeType::REQUESTS,
  ];
  let mut out = HashSet::from([node.raw()]);
  for edge in LINKS {
    out.extend(kg.outgoing_with_confidence(node, edge).into_iter().map(|(n, _)| n.raw()));
    out.extend(kg.incoming_with_confidence(node, edge).into_iter().map(|(n, _)| n.raw()));
  }
  out
}

/// Callables answer for callables, types for types, values for values.
fn family(kind: SymbolKind) -> u8 {
  use SymbolKind as K;
  match kind {
    K::Class | K::Struct | K::Interface | K::Enum | K::Union | K::TypeAlias => 1,
    K::Variable | K::Constant => 2,
    _ => 0,
  }
}

impl Searcher {
  /// The definition-text tier, also where it was built after this handle was opened.
  fn text_tier(&self) -> Option<&TextPostings> {
    self.text.as_ref().or_else(|| {
      if self.late_text.get().is_none() {
        let stamp = crate::stamp_of(&self.kg);
        let tier = TextPostings::load(&self.generation_dir).filter(|tier| tier.stamp() == stamp)?;
        let _ = self.late_text.set(tier);
      }
      self.late_text.get()
    })
  }

  /// The definitions of other files that most resemble `node`, best first, at most `limit`: no test,
  /// vendored or generated code, and nothing that calls, uses, implements or contains it or the
  /// other way round. `near_clones`: whether its `SIMILAR_TO` partners count; a context pack gives
  /// them a role of their own. `None` where it can't be told: no text tier yet, or a source file
  /// that changed since it was indexed.
  pub fn related(&self, node: NodeId, limit: usize, near_clones: bool) -> Option<Vec<Related>> {
    let kg: &Kg = &self.kg;
    let (view, tier) = (kg.node(node)?, self.text_tier()?);
    if limit == 0 || !crate::textpostings::is_text_row(&view) {
      return Some(Vec::new());
    }
    let pack = crate::cached_pack(&self.generation_dir);
    let bytes = match crate::read_indexed_source_with(pack.as_deref(), view.path) {
      Ok(crate::IndexedRead::Verified(b)) => b,
      _ => return None,
    };
    let text = crate::textpostings::row_text(&view, &crate::embedding_root(kg), Some(&bytes));
    let mut known = linked(kg, node);
    if !near_clones {
      known.extend(kg.outgoing_with_confidence(node, EdgeType::SIMILAR_TO).into_iter().map(|(n, _)| n.raw()));
    }
    let admit = |id: u64| {
      !known.contains(&id)
        && kg.node(NodeId::new(id)).is_some_and(|v| {
          v.path != view.path
            && family(v.kind) == family(view.kind)
            && crate::textpostings::is_text_row(&v)
            && crate::path_class(v.path) == crate::PathClass::Source
        })
        && !crate::tests_for::is_test_code(kg, NodeId::new(id))
    };
    // Ranked whole and filtered from the top: a filter per posting would cost more than the ranking.
    let all = tier.ranked(&text, usize::MAX, |_| true);
    let Some(own) = all.iter().find(|&&(id, _)| id == node.raw()).map(|&(_, score)| score).filter(|&score| score > 0.0) else {
      return Some(Vec::new());
    };
    let words: Vec<(u64, f32)> = all.into_iter().take_while(|&(_, score)| score >= MIN_WORDS * own).filter(|&(id, _)| admit(id)).take(DEPTH).collect();
    let meaning: Vec<(u64, f32)> = match &self.dense {
      Some(sidecar) if self.dense_enabled => sidecar
        .vector(node.raw())
        .map(|vector| sidecar.search_scored(&vector, DEPTH, &|_| true))
        .unwrap_or_default()
        .into_iter()
        .filter(|&(id, _)| admit(id))
        .take(DEPTH)
        .collect(),
      _ => Vec::new(),
    };
    let mut found: HashMap<u64, (f32, Related)> = HashMap::new();
    for (rank, &(id, score)) in words.iter().enumerate() {
      found.insert(id, (1.0 / (RANK_OFFSET + rank as f32), Related { id, words: score / own, meaning: None }));
    }
    for (rank, &(id, cosine)) in meaning.iter().enumerate() {
      if let Some(entry) = found.get_mut(&id) {
        entry.0 += 1.0 / (RANK_OFFSET + rank as f32);
        entry.1.meaning = Some(cosine);
      }
    }
    let mut ranked: Vec<(f32, Related)> = found.into_values().collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.id.cmp(&b.1.id)));
    Some(ranked.into_iter().take(limit).map(|(_, related)| related).collect())
  }
}
