//! The content-addressed vector store (docs/wip/SEMANTIC_ENGINE.md §4.2): every embedding
//! the encoder ever computed on this machine, addressed by WHAT was embedded, shared by
//! every index root, every generation and every workspace.
//!
//! Why: a generation's dense sidecar is stamp-gated (any change of the graph rebuilds it),
//! but between neighbouring revisions 99.9 % of definition texts are unchanged (measured,
//! §3.2). The store turns a rebuild into a lookup: the fill computes each covered
//! definition's key, embeds only the misses, and materialises the sidecar from the store.
//! The sidecar stays the serving structure; the store is never read on the query path.
//!
//! Partitioning — one directory per `(model identity, dim, numeric family)`:
//! `<VORPAL_HOME>/vectors/<model hex>-<dim>-<family>/`. The family (`cpu`, `wgpu`, `cuda`)
//! is part of the identity because GEMM paths are not guaranteed bit-identical across
//! devices: a sidecar is never assembled from rows of two numeric paths, so a fill from
//! the store is byte-identical to a fresh fill on the same path.
//!
//! Row key: `blake3(recipe label ‖ 0x00 ‖ surface text)` — the recipe label versions the
//! text construction (what the surface contains); the surface is the exact text the
//! encoder saw. A renamed or moved definition with an unchanged surface reuses its row only
//! if the surface (which includes name and path) is unchanged — by construction.
//!
//! Format: append-only segments `seg-NNNNNN.vec`, each a 16-byte header
//! `[VVEC][version u32 = 1][dim u32][pad u32]` followed by fixed-width records
//! `key [32] ‖ f32 × dim (LE) ‖ xxh3-64(key ‖ payload) u64`. A record whose checksum fails,
//! or a short tail, ends that segment's valid prefix (a torn append after a crash is
//! ignored, never served); appends always start a NEW segment after such a tail, so a torn
//! tail is never overwritten in place. Writers serialise on `append.lock` (advisory, held
//! for one batch); each batch is written then `fsync`ed before the fill uses its rows, so a
//! row a sidecar was built from is durable. Readers take no lock: they read only whole
//! records with valid checksums. Segments roll at [`SEGMENT_BYTES`].
//!
//! Every failure is a stated degradation: a store that cannot be opened or written makes
//! the fill embed everything itself (as before the store existed), never a failed warm.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use xxhash_rust::xxh3::xxh3_64;

const MAGIC: &[u8; 4] = b"VVEC";
const VERSION: u32 = 1;
const HEADER: usize = 16;
/// A segment stops accepting appends past this size (the next batch opens a new one).
pub(crate) const SEGMENT_BYTES: u64 = 1 << 30;

pub(crate) type Key = [u8; 32];

/// The row key for `text` embedded under surface recipe `recipe`.
pub(crate) fn key_of(recipe: &str, text: &str) -> Key {
  let mut hasher = blake3::Hasher::new();
  hasher.update(recipe.as_bytes());
  hasher.update(&[0]);
  hasher.update(text.as_bytes());
  *hasher.finalize().as_bytes()
}

/// The store's root: `$VORPAL_VECTOR_STORE` if set (tests, relocations), else
/// `<VORPAL_HOME>/vectors`. `None` = no home directory: the fill runs without a store.
pub(crate) fn store_root() -> Option<PathBuf> {
  if let Some(dir) = std::env::var_os("VORPAL_VECTOR_STORE") {
    return Some(PathBuf::from(dir));
  }
  crate::models::vorpal_home().ok().map(|home| home.join("vectors"))
}

/// One partition of the store, opened for lookups and appends.
pub(crate) struct VectorStore {
  root: PathBuf,
  model: u128,
  family: String,
  dir: PathBuf,
  dim: usize,
  /// key → (segment number, byte offset of the record).
  rows: HashMap<Key, (u32, u64)>,
  /// The highest segment number present.
  last: u32,
  /// Segments whose valid prefix ended before their file did (a torn tail): never
  /// appended to again.
  torn: Vec<u32>,
}

impl VectorStore {
  fn record_bytes(dim: usize) -> usize {
    32 + dim * 4 + 8
  }

  /// Open (creating if needed) the partition for `(model, dim, family)` under `root`,
  /// indexing every valid record of every segment.
  pub(crate) fn open(root: &Path, model: u128, dim: usize, family: &str) -> std::io::Result<VectorStore> {
    let dir = root.join(format!("{model:032x}-{dim}-{family}"));
    fs::create_dir_all(&dir)?;
    let mut segments: Vec<u32> = fs::read_dir(&dir)?
      .filter_map(|entry| {
        let name = entry.ok()?.file_name().into_string().ok()?;
        name.strip_prefix("seg-")?.strip_suffix(".vec")?.parse().ok()
      })
      .collect();
    segments.sort_unstable();
    let mut store = VectorStore { root: root.to_path_buf(), model, family: family.to_string(), dir, dim, rows: HashMap::new(), last: 0, torn: Vec::new() };
    let width = Self::record_bytes(dim);
    for &segment in &segments {
      store.last = store.last.max(segment);
      let bytes = match fs::read(store.segment_path(segment)) {
        Ok(bytes) => bytes,
        Err(_) => {
          store.torn.push(segment);
          continue;
        }
      };
      if bytes.len() < HEADER
        || &bytes[0..4] != MAGIC
        || u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) != VERSION
        || u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize != dim
      {
        store.torn.push(segment);
        continue;
      }
      let mut at = HEADER;
      while at + width <= bytes.len() {
        let record = &bytes[at..at + width];
        let (body, sum) = record.split_at(width - 8);
        if xxh3_64(body) != u64::from_le_bytes(sum.try_into().unwrap_or_default()) {
          break;
        }
        let mut key = [0u8; 32];
        key.copy_from_slice(&body[..32]);
        store.rows.entry(key).or_insert((segment, at as u64));
        at += width;
      }
      if at != bytes.len() {
        store.torn.push(segment);
      }
    }
    Ok(store)
  }

  fn segment_path(&self, segment: u32) -> PathBuf {
    self.dir.join(format!("seg-{segment:06}.vec"))
  }

  pub(crate) fn len(&self) -> usize {
    self.rows.len()
  }

  /// The stored rows for `keys` (`None` for a miss, or a row that no longer reads back
  /// whole and checksummed — then the caller embeds it again). One file handle per
  /// segment touched.
  pub(crate) fn get_many(&self, keys: &[Key]) -> Vec<Option<Vec<f32>>> {
    let width = Self::record_bytes(self.dim);
    let mut handles: HashMap<u32, File> = HashMap::new();
    let mut buf = vec![0u8; width];
    keys
      .iter()
      .map(|key| {
        let &(segment, offset) = self.rows.get(key)?;
        let file = match handles.entry(segment) {
          std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
          std::collections::hash_map::Entry::Vacant(e) => e.insert(File::open(self.segment_path(segment)).ok()?),
        };
        file.seek(SeekFrom::Start(offset)).ok()?;
        file.read_exact(&mut buf).ok()?;
        let (body, sum) = buf.split_at(width - 8);
        if xxh3_64(body) != u64::from_le_bytes(sum.try_into().ok()?) || &body[..32] != key {
          return None;
        }
        Some(body[32..].chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect())
      })
      .collect()
  }

  /// Append `rows` (key, vector) durably: one locked batch, written and fsynced before
  /// returning. Keys already present are skipped (another writer may have raced us).
  pub(crate) fn append(&mut self, rows: &[(Key, &[f32])]) -> std::io::Result<usize> {
    let width = Self::record_bytes(self.dim);
    let lock_file = OpenOptions::new().create(true).truncate(false).write(true).open(self.dir.join("append.lock"))?;
    let mut lock = fd_lock::RwLock::new(lock_file);
    let _guard = lock.write()?;
    // Re-read the partition under the lock: rows another process appended since our
    // open are found (and skipped), and the tail segment is the true current one.
    let reopened = VectorStore::open(&self.root, self.model, self.dim, &self.family)?;
    self.rows = reopened.rows;
    self.last = reopened.last;
    self.torn = reopened.torn;
    let mut segment = if self.last == 0 || self.torn.contains(&self.last) { self.last + 1 } else { self.last };
    let mut path = self.segment_path(segment);
    let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
    let mut size = file.metadata()?.len();
    if size >= SEGMENT_BYTES {
      segment += 1;
      path = self.segment_path(segment);
      file = OpenOptions::new().create(true).append(true).open(&path)?;
      size = file.metadata()?.len();
    }
    if size == 0 {
      let mut header = Vec::with_capacity(HEADER);
      header.extend_from_slice(MAGIC);
      header.extend_from_slice(&VERSION.to_le_bytes());
      header.extend_from_slice(&(self.dim as u32).to_le_bytes());
      header.extend_from_slice(&0u32.to_le_bytes());
      file.write_all(&header)?;
      size = HEADER as u64;
    }
    let mut out = Vec::with_capacity(rows.len() * width);
    let mut placed = Vec::with_capacity(rows.len());
    for (key, vector) in rows {
      if vector.len() != self.dim || self.rows.contains_key(key) || placed.iter().any(|(k, _)| k == key) {
        continue;
      }
      let at = size + out.len() as u64;
      let start = out.len();
      out.extend_from_slice(key);
      for value in *vector {
        out.extend_from_slice(&value.to_le_bytes());
      }
      let sum = xxh3_64(&out[start..]);
      out.extend_from_slice(&sum.to_le_bytes());
      placed.push((*key, at));
    }
    if !out.is_empty() {
      file.write_all(&out)?;
      file.sync_all()?;
      if size == HEADER as u64 {
        // A new segment's directory entry must be durable too.
        if let Ok(dir) = File::open(&self.dir) {
          let _ = dir.sync_all();
        }
      }
    }
    for (key, at) in &placed {
      self.rows.insert(*key, (segment, *at));
    }
    self.last = self.last.max(segment);
    Ok(placed.len())
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("vorpal-vecstore-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    dir
  }

  #[test]
  fn rows_round_trip_and_survive_reopen() {
    let root = temp_root("roundtrip");
    let mut store = VectorStore::open(&root, 7, 3, "cpu").unwrap();
    let (a, b) = (key_of("r", "alpha"), key_of("r", "beta"));
    assert_eq!(store.append(&[(a, &[1.0, 2.0, 3.0]), (b, &[4.0, 5.0, 6.0]), (a, &[9.0, 9.0, 9.0])]).unwrap(), 2);
    let again = VectorStore::open(&root, 7, 3, "cpu").unwrap();
    assert_eq!(again.len(), 2);
    let got = again.get_many(&[b, a, key_of("r", "gamma")]);
    assert_eq!(got[0].as_deref(), Some(&[4.0, 5.0, 6.0][..]));
    assert_eq!(got[1].as_deref(), Some(&[1.0, 2.0, 3.0][..]));
    assert!(got[2].is_none());
    // A different numeric family is a different partition.
    assert_eq!(VectorStore::open(&root, 7, 3, "cuda").unwrap().len(), 0);
    let _ = fs::remove_dir_all(&root);
  }

  #[test]
  fn a_torn_tail_is_ignored_and_never_appended_into() {
    let root = temp_root("torn");
    let mut store = VectorStore::open(&root, 1, 2, "cpu").unwrap();
    let (a, b) = (key_of("r", "a"), key_of("r", "b"));
    store.append(&[(a, &[1.0, 1.0])]).unwrap();
    // Simulate a crash mid-append: half a record at the end of the segment.
    let seg = store.segment_path(1);
    let mut file = OpenOptions::new().append(true).open(&seg).unwrap();
    file.write_all(&[0xAB; 20]).unwrap();
    drop(file);
    let mut reopened = VectorStore::open(&root, 1, 2, "cpu").unwrap();
    assert_eq!(reopened.len(), 1);
    assert!(reopened.torn.contains(&1));
    reopened.append(&[(b, &[2.0, 2.0])]).unwrap();
    let last = VectorStore::open(&root, 1, 2, "cpu").unwrap();
    assert_eq!(last.len(), 2, "the new row lands in a fresh segment, the torn one keeps its valid prefix");
    assert_eq!(last.get_many(&[b])[0].as_deref(), Some(&[2.0, 2.0][..]));
    let _ = fs::remove_dir_all(&root);
  }

  #[test]
  fn a_family_with_a_dash_appends_into_its_own_partition() {
    let root = temp_root("dash");
    let mut store = VectorStore::open(&root, 0xABC, 2, "cpu-throughput").unwrap();
    let (a, b) = (key_of("r", "a"), key_of("r", "b"));
    store.append(&[(a, &[1.0, 0.0])]).unwrap();
    store.append(&[(b, &[0.0, 1.0])]).unwrap();
    assert_eq!(store.len(), 2, "the second append keeps the first one's rows");
    let partitions: Vec<_> = fs::read_dir(&root).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(partitions.len(), 1, "no stray partition: {partitions:?}");
    assert_eq!(VectorStore::open(&root, 0xABC, 2, "cpu-throughput").unwrap().len(), 2);
    let _ = fs::remove_dir_all(&root);
  }

  #[test]
  fn a_corrupted_record_reads_as_a_miss() {
    let root = temp_root("corrupt");
    let mut store = VectorStore::open(&root, 2, 2, "cpu").unwrap();
    let a = key_of("r", "a");
    store.append(&[(a, &[3.0, 4.0])]).unwrap();
    let seg = store.segment_path(1);
    let mut bytes = fs::read(&seg).unwrap();
    let last = bytes.len() - 9;
    bytes[last] ^= 0xFF;
    fs::write(&seg, bytes).unwrap();
    assert!(store.get_many(&[a])[0].is_none(), "a checksum failure is never served");
    let _ = fs::remove_dir_all(&root);
  }
}
