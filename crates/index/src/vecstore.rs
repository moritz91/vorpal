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
//! Size: the store keeps at most [`max_bytes`] over all partitions. Past it, whole segments go,
//! the one unused for longest first: a segment's modification time is when a row of it was last
//! written or asked for (to [`USE_GRAIN`]). What is dropped costs its embedding again, if its
//! text ever comes back; a partition's newest segment, which a writer may be appending to, stays.
//!
//! Every failure is a stated degradation: a store that cannot be opened or written makes
//! the fill embed everything itself (as before the store existed), never a failed warm.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use xxhash_rust::xxh3::xxh3_64;

const MAGIC: &[u8; 4] = b"VVEC";
const VERSION: u32 = 1;
const HEADER: usize = 16;
/// A segment stops accepting appends past this size (the next batch opens a new one).
/// ≈ 21 000 rows of 768 dimensions: the grain in which unused rows leave the store.
pub(crate) const SEGMENT_BYTES: u64 = 64 << 20;
/// How exactly a segment's last use is known: reading renews its time at most this often.
const USE_GRAIN: std::time::Duration = std::time::Duration::from_secs(3600);

/// The store's size limit: `VORPAL_VECTOR_STORE_MAX_MB`, else 4 GiB (≈ 1.3 million rows of 768
/// dimensions); 0 = none.
fn max_bytes() -> u64 {
  let mb = std::env::var("VORPAL_VECTOR_STORE_MAX_MB").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(4096);
  if mb == 0 { u64::MAX } else { mb.saturating_mul(1 << 20) }
}

/// The segments in `dir` as `(number, path, metadata)`, in number order.
fn segments_in(dir: &Path) -> std::io::Result<Vec<(u32, PathBuf, fs::Metadata)>> {
  let mut found: Vec<(u32, PathBuf, fs::Metadata)> = fs::read_dir(dir)?
    .filter_map(|entry| {
      let entry = entry.ok()?;
      let number = entry.file_name().to_str()?.strip_prefix("seg-")?.strip_suffix(".vec")?.parse().ok()?;
      Some((number, entry.path(), entry.metadata().ok()?))
    })
    .collect();
  found.sort_unstable_by_key(|(number, ..)| *number);
  Ok(found)
}

/// Remove the segments of the store at `root` unused for longest until it holds at most `limit`
/// bytes, each partition's newest one excepted. Returns the bytes removed.
fn evict(root: &Path, limit: u64) -> std::io::Result<u64> {
  let (mut total, mut removable) = (0u64, Vec::new());
  for partition in fs::read_dir(root)?.flatten().filter(|entry| entry.path().is_dir()) {
    let mut segments = segments_in(&partition.path())?;
    total += segments.iter().map(|(_, _, meta)| meta.len()).sum::<u64>();
    segments.pop();
    removable.extend(segments.into_iter().map(|(_, path, meta)| (meta.modified().ok(), path, meta.len())));
  }
  removable.sort();
  let mut removed = 0;
  for (_, path, size) in removable {
    if total - removed <= limit {
      break;
    }
    if fs::remove_file(&path).is_ok() {
      removed += size;
    }
  }
  Ok(removed)
}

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
  dir: PathBuf,
  dim: usize,
  /// key → (segment number, byte offset of the record).
  rows: HashMap<Key, (u32, u64)>,
  /// What has been read of each segment present.
  segments: BTreeMap<u32, Scanned>,
}

/// How far a segment was read.
#[derive(Clone, Copy)]
struct Scanned {
  /// The end of its valid prefix.
  valid: u64,
  /// Its file's length then. Longer than `valid`: a torn tail, never appended to again.
  length: u64,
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
    let mut store = VectorStore {
      root: root.to_path_buf(),
      dir,
      dim,
      rows: HashMap::new(),
      segments: BTreeMap::new(),
    };
    store.refresh()?;
    Ok(store)
  }

  /// Read what was added since the last look (by this process or another), and forget the rows of
  /// segments that are gone. Rows already known are not read again.
  fn refresh(&mut self) -> std::io::Result<()> {
    let present = segments_in(&self.dir)?;
    let gone: Vec<u32> =
      self.segments.keys().copied().filter(|known| !present.iter().any(|(number, ..)| number == known)).collect();
    if !gone.is_empty() {
      self.segments.retain(|number, _| !gone.contains(number));
      self.rows.retain(|_, (number, _)| !gone.contains(number));
    }
    for (number, path, meta) in present {
      let known = self.segments.get(&number).copied();
      if known.is_some_and(|scanned| scanned.length == meta.len()) {
        continue;
      }
      let scanned = self.scan(number, &path, known.map_or(0, |scanned| scanned.valid));
      self.segments.insert(number, scanned);
    }
    Ok(())
  }

  /// Index the valid records of one segment from `from` (the end of what is known of it; 0: its
  /// header first).
  fn scan(&mut self, number: u32, path: &Path, from: u64) -> Scanned {
    let mut bytes = Vec::new();
    let read = File::open(path).and_then(|mut file| {
      file.seek(SeekFrom::Start(from))?;
      file.read_to_end(&mut bytes)
    });
    let length = from + bytes.len() as u64;
    let mut at = 0;
    if from == 0 {
      let header = bytes.get(..HEADER).is_some_and(|h| {
        h[0..4] == *MAGIC && h[4..8] == VERSION.to_le_bytes() && h[8..12] == (self.dim as u32).to_le_bytes()
      });
      if read.is_err() || !header {
        // Unreadable, foreign or cut short before its header: nothing of it is used or appended to.
        return Scanned { valid: 0, length: length.max(1) };
      }
      at = HEADER;
    }
    let width = Self::record_bytes(self.dim);
    while let Some(record) = bytes.get(at..at + width) {
      let (body, sum) = record.split_at(width - 8);
      if xxh3_64(body) != u64::from_le_bytes(sum.try_into().unwrap_or_default()) {
        break;
      }
      let mut key = [0u8; 32];
      key.copy_from_slice(&body[..32]);
      self.rows.entry(key).or_insert((number, from + at as u64));
      at += width;
    }
    Scanned { valid: from + at as u64, length }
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
          std::collections::hash_map::Entry::Vacant(e) => {
            let path = self.segment_path(segment);
            // Writable where it can be: its time says when it was last used.
            let file = OpenOptions::new().read(true).write(true).open(&path).or_else(|_| File::open(&path)).ok()?;
            let used = file.metadata().and_then(|meta| meta.modified()).ok();
            if used.and_then(|time| time.elapsed().ok()).is_some_and(|age| age > USE_GRAIN) {
              let _ = file.set_modified(std::time::SystemTime::now());
            }
            e.insert(file)
          }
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
    // Read what another process appended since our last look, under the lock: its rows are
    // found (and skipped), and the tail segment is the true current one.
    self.refresh()?;
    let mut segment = match self.segments.last_key_value() {
      Some((&last, scanned)) if scanned.valid == scanned.length => last,
      Some((&last, _)) => last + 1,
      None => 1,
    };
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
    let end = size + out.len() as u64;
    self.segments.insert(segment, Scanned { valid: end, length: end });
    if !out.is_empty() && evict(&self.root, max_bytes()).is_ok_and(|removed| removed > 0) {
      self.refresh()?;
    }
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
    assert!(reopened.segments[&1].valid < reopened.segments[&1].length);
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

  /// A segment per call: a torn tail makes the next append start a new one.
  fn tear(store: &VectorStore, segment: u32) {
    OpenOptions::new().append(true).open(store.segment_path(segment)).unwrap().write_all(&[0xAB; 20]).unwrap();
  }

  fn age(store: &VectorStore, segment: u32, hours: u64) {
    let then = std::time::SystemTime::now() - std::time::Duration::from_secs(hours * 3600);
    File::options().write(true).open(store.segment_path(segment)).unwrap().set_modified(then).unwrap();
  }

  #[test]
  fn two_writers_find_each_others_rows_without_reading_again() {
    let root = temp_root("writers");
    let keys: Vec<Key> = (0..6).map(|i| key_of("r", &i.to_string())).collect();
    let row = |i: usize| (keys[i], [i as f32, 1.0]);
    let mut one = VectorStore::open(&root, 1, 2, "cpu").unwrap();
    let mut two = VectorStore::open(&root, 1, 2, "cpu").unwrap();
    for i in 0..6 {
      let writer = if i % 2 == 0 { &mut one } else { &mut two };
      let (key, vector) = row(i);
      assert_eq!(writer.append(&[(key, &vector)]).unwrap(), 1);
      // Everything written before is known to the writer, and not written twice.
      assert_eq!(writer.len(), i + 1);
      assert_eq!(writer.append(&[(key, &vector)]).unwrap(), 0);
    }
    two.refresh().unwrap();
    for store in [&one.get_many(&keys[..5]), &two.get_many(&keys[..5])] {
      assert!(store.iter().enumerate().all(|(i, got)| got.as_deref() == Some(&[i as f32, 1.0][..])));
    }
    assert_eq!(VectorStore::open(&root, 1, 2, "cpu").unwrap().len(), 6);
    let _ = fs::remove_dir_all(&root);
  }

  #[test]
  fn past_the_limit_the_segments_unused_for_longest_go() {
    let root = temp_root("evict");
    let mut store = VectorStore::open(&root, 1, 2, "cpu").unwrap();
    let keys: Vec<Key> = (0..4).map(|i| key_of("r", &i.to_string())).collect();
    for (i, key) in keys.iter().enumerate() {
      store.append(&[(*key, &[i as f32, 0.0])]).unwrap();
      tear(&store, i as u32 + 1);
    }
    let mut other = VectorStore::open(&root, 2, 2, "cuda").unwrap();
    other.append(&[(keys[0], &[9.0, 9.0])]).unwrap();
    for segment in 1..=4 {
      age(&store, segment, 100 - u64::from(segment));
    }
    age(&other, 1, 1000);
    // The oldest segment is asked for: it is the newest now.
    assert!(store.get_many(&keys[..1])[0].is_some());
    let each = fs::metadata(store.segment_path(1)).unwrap().len();
    assert_eq!(evict(&root, u64::MAX).unwrap(), 0);
    assert_eq!(evict(&root, each * 4).unwrap(), each, "one segment too many, with the other partition's");
    assert!(store.get_many(&keys[1..2])[0].is_none(), "the one unused for longest, gone under a reader: a miss");
    // Nothing a writer may be appending to goes, whatever the limit.
    assert_eq!(evict(&root, 0).unwrap(), each * 2);
    let left = |model, family| VectorStore::open(&root, model, 2, family).unwrap().len();
    assert_eq!((left(1, "cpu"), left(2, "cuda")), (1, 1));
    // A dropped row is written again when its text comes back.
    assert_eq!(store.append(&[(keys[1], &[1.0, 0.0])]).unwrap(), 1);
    assert_eq!(store.get_many(&keys[1..2])[0].as_deref(), Some(&[1.0, 0.0][..]));
    let _ = fs::remove_dir_all(&root);
  }
}
