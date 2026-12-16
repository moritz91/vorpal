//! Which source revision a generation was built from (docs/wip/SEMANTIC_ENGINE.md §4.3,
//! §5): the caller that indexes a revision or a workspace says so, every answer can name
//! it, and a caller that needs a particular one can require it.
//!
//! The record is a root file, `sources.json`: generation id → the sources it was built
//! from. It is NOT a generation artifact: a generation's id is a function of the tree's
//! content, and the same content may be reached by two revisions (a revert), which must
//! stay one generation. Keying by the id the build itself committed — never by re-reading
//! `CURRENT` afterwards, which a concurrent build may have moved — is what makes a label
//! trustworthy: a generation nobody labelled (a watch rebuild, an unlabelled `index` run)
//! answers "unknown", never the label of the one before it.
//!
//! The label is the caller's statement about the tree it handed over; Vorpal does not
//! consult a VCS to verify it.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write as _};
use std::path::Path;

use serde::{Deserialize, Serialize};

pub const SOURCES_FILE: &str = "sources.json";

/// Where an indexed tree came from.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SourceRecord {
  /// The VCS revision (or tree/state id) the tree was taken from.
  pub revision: String,
  /// The workspace the tree belongs to; absent for the main tree.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub workspace: Option<String>,
  /// The tree carried changes on top of `revision` (an agent's uncommitted edits).
  #[serde(default)]
  pub dirty: bool,
}

/// What an answer must have been computed from. Empty = no requirement.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourcePin {
  pub generation: Option<String>,
  /// Satisfied only by a generation recorded CLEAN at this revision: a tree with further
  /// edits is not the revision.
  pub revision: Option<String>,
}

type Table = BTreeMap<String, Vec<SourceRecord>>;

fn read_table(root: &Path) -> io::Result<Table> {
  match fs::read(root.join(SOURCES_FILE)) {
    Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Table::new()),
    Err(error) => Err(error),
  }
}

/// Record that `generation` of `root` was built from `source` (the latest statement last;
/// repeating one moves it last). Generations no longer on disk are dropped. Serialised by
/// `sources.lock`, replaced by a synced tmp + rename.
pub fn record_source(root: &Path, generation: &str, source: &SourceRecord) -> io::Result<()> {
  let lock_file =
    fs::OpenOptions::new().create(true).truncate(false).write(true).open(root.join("sources.lock"))?;
  let mut lock = fd_lock::RwLock::new(lock_file);
  let _guard = lock.write()?;
  // An unreadable table only loses labels ("unknown"), so it is replaced, not fatal.
  let mut table = read_table(root).unwrap_or_default();
  table.retain(|id, _| root.join("gen").join(id).is_dir());
  let records = table.entry(generation.to_string()).or_default();
  records.retain(|known| known != source);
  records.push(source.clone());
  let tmp = root.join("sources.json.tmp");
  {
    let mut file = fs::File::create(&tmp)?;
    file.write_all(&serde_json::to_vec(&table).map_err(io::Error::other)?)?;
    file.sync_all()?;
  }
  fs::rename(&tmp, root.join(SOURCES_FILE))?;
  crate::sync_dir(root)
}

/// The sources `generation` was built from, latest statement last; empty = unknown.
pub fn sources_of(root: &Path, generation: &str) -> Vec<SourceRecord> {
  read_table(root).ok().and_then(|mut table| table.remove(generation)).unwrap_or_default()
}

impl SourcePin {
  /// `Err` states what is served instead. `generation` is the one actually opened.
  pub fn check(&self, root: &Path, generation: &str) -> Result<(), String> {
    if let Some(want) = &self.generation
      && want != generation
    {
      return Err(format!("generation {want} was required; this index serves {generation}"));
    }
    if let Some(want) = &self.revision {
      let sources = sources_of(root, generation);
      if !sources.iter().any(|s| s.revision == *want && !s.dirty) {
        let serves = match sources.last() {
          None => "an unrecorded revision".to_string(),
          Some(s) if s.dirty => format!("{} with uncommitted changes", s.revision),
          Some(s) => s.revision.clone(),
        };
        return Err(format!("revision {want} was required; generation {generation} was built from {serves}"));
      }
    }
    Ok(())
  }
}
