//! Every bound call occurrence of an index as one JSON line, with the evidence that bound it:
//! what the resolver's rules are judged on (docs/CALL_EVIDENCE.md). `call_edges <src> <index>`.
use std::collections::HashMap;

use serde_json::json;
use vorpal_ingest::ResolveReason;
use vorpal_kg::{EdgeType, EvidenceOutcome, Kg, NodeId};

fn main() -> Result<(), Box<dyn std::error::Error>> {
  let args: Vec<String> = std::env::args().collect();
  let [_, src, out] = args.as_slice() else { return Err("usage: call_edges <src> <index>".into()) };
  let root = std::path::Path::new(src).canonicalize()?.to_string_lossy().into_owned();
  let kg = Kg::load(&vorpal_kg::resolve_index_dir(std::path::Path::new(out)))?;
  let rel = |path: &str| vorpal_kg::identity::tree_relative(path, &root).to_string();
  let mut files: HashMap<String, Vec<u8>> = HashMap::new();
  let mut seen = std::collections::HashSet::new();
  for id in 0..kg.node_count() as u64 {
    for row in kg.evidence_from(NodeId::new(id)) {
      if row.outcome != EvidenceOutcome::Edge || EdgeType(row.etype).base() != EdgeType::CALLS || !seen.insert((row.from, row.span_start, row.to)) {
        continue;
      }
      let paths = kg.evidence_paths(&row);
      let ([path], Some(from), Some(to)) = (paths.as_slice(), kg.node(NodeId::new(row.from.into())), kg.node(NodeId::new(row.to.into()))) else { continue };
      let bytes = files.entry(path.to_string()).or_insert_with(|| std::fs::read(path).unwrap_or_default());
      let (start, end) = (row.span_start as usize, (row.span_end as usize).min(bytes.len()));
      if start >= end {
        continue;
      }
      let line = 1 + bytes[..start].iter().filter(|&&b| b == b'\n').count();
      let text = |a: usize, b: usize| String::from_utf8_lossy(&bytes[a..b]).into_owned();
      let before = text(start.saturating_sub(60), start);
      let owner = kg.container_of(NodeId::new(row.to.into())).and_then(|c| kg.node(c).map(|v| (v.name.to_string(), format!("{:?}", v.kind))));
      println!("{}", json!({
        "caller": from.name, "callerPath": rel(path), "line": line, "before": before, "call": text(start, end.min(start + 200)),
        "target": to.name, "targetPath": rel(to.path), "targetKind": format!("{:?}", to.kind), "targetSig": to.signature.chars().take(160).collect::<String>(),
        "owner": owner.as_ref().map(|o| &o.0), "ownerKind": owner.as_ref().map(|o| &o.1),
        "confidence": row.confidence, "reason": ResolveReason::from_tag(row.reason).label(), "candidates": row.candidates,
      }));
    }
  }
  Ok(())
}
