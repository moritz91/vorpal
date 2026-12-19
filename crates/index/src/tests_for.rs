//! The tests that exercise a definition: walk its callers back to test code, nearest first.
//!
//! A test is a definition in test code: a test path ([`crate::path_class`]) or a Rust module
//! named `tests`/`test`. Test code that other test code calls (a helper, a fixture builder) is
//! walked through, not reported, so the answer names tests themselves: a `#[test]` function, or a
//! JavaScript test file whose top-level `it(...)` calls belong to the file. Measured against
//! coverage (docs/TEST_LINKS.md): within 3 steps the nearest tests named are tests that execute
//! the definition 82-86% of the time; within 1 step 98%, but for a third as many definitions.

use std::collections::{HashMap, VecDeque};

use serde::Serialize;
use vorpal_kg::{EdgeType, Kg, NodeId, SymbolKind};

/// Default steps back from the definition (1 = tests that call it directly).
pub const TESTS_DEPTH: u8 = 3;
/// Nodes visited before the walk stops (a hub's callers can be the whole program).
const VISIT_CAP: usize = 20_000;

/// One test reaching the definition.
#[derive(Debug, Clone, Serialize)]
pub struct TestHit {
  pub test: u64,
  /// Calls from the test to the definition (1 = the test calls it).
  pub depth: u8,
  /// The definitions between the test and the target, test side first.
  pub via: Vec<u64>,
  /// The weakest edge confidence on the path.
  pub confidence: u8,
}

/// Whether `id` is test code: a test path, or inside a module named `tests`/`test`.
pub fn is_test_code(kg: &Kg, id: NodeId) -> bool {
  let Some(view) = kg.node(id) else { return false };
  if crate::path_class(view.path) == crate::PathClass::Test {
    return true;
  }
  let mut at = id;
  for _ in 0..16 {
    let Some(container) = kg.container_of(at) else { return false };
    if kg.node(container).is_some_and(|v| v.kind == SymbolKind::Module && matches!(v.name, "tests" | "test")) {
      return true;
    }
    at = container;
  }
  false
}

/// The tests within `max_depth` calls of `target`, nearest first (then by node id), at most `limit`.
pub fn tests_for(kg: &Kg, target: NodeId, max_depth: u8, limit: usize) -> Vec<TestHit> {
  // parent[n] = (the node n calls on the way to the target, depth of n, weakest confidence so far)
  let mut parent: HashMap<NodeId, (Option<NodeId>, u8, u8)> = HashMap::new();
  parent.insert(target, (None, 0, 100));
  let mut queue = VecDeque::from([target]);
  let mut hits = Vec::new();
  while let Some(node) = queue.pop_front() {
    let (_, depth, confidence) = parent[&node];
    if depth >= max_depth || parent.len() >= VISIT_CAP {
      continue;
    }
    let mut callers = kg.incoming_with_confidence(node, EdgeType::CALLS);
    callers.sort_by_key(|&(n, _)| n.raw());
    for (caller, conf) in callers {
      if parent.contains_key(&caller) {
        continue;
      }
      let reached = (Some(node), depth + 1, confidence.min(conf));
      parent.insert(caller, reached);
      if is_test_code(kg, caller) {
        let called_by_tests = kg.incoming_with_confidence(caller, EdgeType::CALLS).iter().any(|&(n, _)| is_test_code(kg, n));
        if !called_by_tests {
          // A test: report it, and walk no further (its own callers are none, or not tests).
          let mut via = Vec::new();
          let mut at = reached.0;
          while let Some(n) = at {
            if n == target {
              break;
            }
            via.push(n.raw());
            at = parent[&n].0;
          }
          hits.push(TestHit { test: caller.raw(), depth: reached.1, via, confidence: reached.2 });
          if hits.len() >= limit {
            return hits;
          }
          continue;
        }
      }
      queue.push_back(caller);
    }
  }
  hits
}
