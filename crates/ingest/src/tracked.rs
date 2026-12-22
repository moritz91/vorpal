//! Files git tracks that the walk's `.gitignore` rules skip (git ignores only untracked files:
//! zod's `.gitignore` lists `**/package.json`, yet its manifest is tracked). Read from the
//! repository's index file (`.git/index`, versions 2 to 4), with no git process and no library.
//! A tree that is not a git repository, or whose index cannot be read, tracks nothing, and the
//! walk alone decides, as before.

use std::path::{Path, PathBuf};

/// Every regular file git tracks under `root`, as `root` joined with its path below it, that
/// exists on disk and sits in no hidden directory (the walk never enters those). Unsorted.
pub fn tracked_files(root: &Path) -> Vec<PathBuf> {
  let Some((top, index)) = repository(root) else {
    return Vec::new();
  };
  let Ok(bytes) = std::fs::read(&index) else {
    return Vec::new();
  };
  let Some(paths) = index_paths(&bytes) else {
    return Vec::new();
  };
  // `root` below the repository's top, as the index spells paths (`/`-separated).
  let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
  let canonical_top = top.canonicalize().unwrap_or(top);
  let Ok(below) = canonical_root.strip_prefix(&canonical_top) else {
    return Vec::new();
  };
  let mut prefix = below.to_string_lossy().replace('\\', "/");
  if !prefix.is_empty() {
    prefix.push('/');
  }
  paths
    .into_iter()
    .filter_map(|path| {
      let rel = path.strip_prefix(prefix.as_str())?;
      if rel.split('/').any(|part| part.starts_with('.')) {
        return None;
      }
      let file = root.join(rel);
      file.is_file().then_some(file)
    })
    .collect()
}

/// The repository holding `root`: its top directory and index file. `.git` may be a directory
/// or, in a linked worktree or submodule, a file naming the git directory (`gitdir: …`).
fn repository(root: &Path) -> Option<(PathBuf, PathBuf)> {
  let start = root.canonicalize().ok()?;
  for dir in start.ancestors() {
    let dotgit = dir.join(".git");
    if dotgit.is_dir() {
      return Some((dir.to_path_buf(), dotgit.join("index")));
    }
    if dotgit.is_file() {
      let text = std::fs::read_to_string(&dotgit).ok()?;
      let gitdir = text.lines().find_map(|line| line.strip_prefix("gitdir:"))?.trim();
      let gitdir = dir.join(gitdir);
      return Some((dir.to_path_buf(), gitdir.join("index")));
    }
  }
  None
}

/// The paths of an index file's regular-file entries (blobs, mode 100644 or 100755), stage 0.
/// `None` for anything but a well-formed version 2, 3 or 4 index.
fn index_paths(bytes: &[u8]) -> Option<Vec<String>> {
  let u32_at = |at: usize| bytes.get(at..at + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
  if bytes.get(..4)? != b"DIRC" {
    return None;
  }
  let version = u32_at(4)?;
  if !(2..=4).contains(&version) {
    return None;
  }
  let count = u32_at(8)? as usize;
  let mut paths = Vec::with_capacity(count.min(1 << 20));
  let mut at = 12;
  let mut previous: Vec<u8> = Vec::new();
  for _ in 0..count {
    let start = at;
    let mode = u32_at(start + 24)?;
    let flags = u16::from_be_bytes(bytes.get(start + 60..start + 62)?.try_into().ok()?);
    at = start + 62;
    if flags & 0x4000 != 0 {
      if version < 3 {
        return None;
      }
      at += 2; // extended flags
    }
    let stage = (flags >> 12) & 0x3;
    let path = if version == 4 {
      // Prefix compression: a varint of bytes to drop from the previous path, then the rest.
      let (mut strip, mut byte) = (0usize, *bytes.get(at)?);
      at += 1;
      strip = (strip << 7) | usize::from(byte & 0x7f);
      while byte & 0x80 != 0 {
        byte = *bytes.get(at)?;
        at += 1;
        strip = ((strip + 1) << 7) | usize::from(byte & 0x7f);
      }
      let end = at + bytes.get(at..)?.iter().position(|&b| b == 0)?;
      let mut path = previous.get(..previous.len().checked_sub(strip)?)?.to_vec();
      path.extend_from_slice(&bytes[at..end]);
      at = end + 1;
      path
    } else {
      let end = at + bytes.get(at..)?.iter().position(|&b| b == 0)?;
      let path = bytes[at..end].to_vec();
      // Entries pad with 1 to 8 NULs to a multiple of 8 bytes from their start.
      at = start + (end - start + 8) / 8 * 8;
      path
    };
    if mode & 0o170000 == 0o100000 && stage == 0 {
      if let Ok(text) = std::str::from_utf8(&path) {
        paths.push(text.to_string());
      }
    }
    previous = path;
  }
  Some(paths)
}

#[cfg(test)]
mod tests {
  use super::*;

  /// One index entry, as git writes it (version 2 or 3: padded; 4: prefix-compressed).
  fn entry(version: u32, mode: u32, path: &str, previous: &str) -> Vec<u8> {
    let mut e = vec![0u8; 24];
    e.extend_from_slice(&mode.to_be_bytes());
    e.extend_from_slice(&[0u8; 12]); // uid, gid, size
    e.extend_from_slice(&[0u8; 20]); // object id
    e.extend_from_slice(&(path.len().min(0xfff) as u16).to_be_bytes());
    if version == 4 {
      let common = previous.bytes().zip(path.bytes()).take_while(|(a, b)| a == b).count();
      e.push((previous.len() - common) as u8); // < 128 in these tests
      e.extend_from_slice(&path.as_bytes()[common..]);
      e.push(0);
    } else {
      e.extend_from_slice(path.as_bytes());
      let len = 62 + path.len();
      e.resize((len + 8) / 8 * 8, 0);
    }
    e
  }

  fn index(version: u32, entries: &[(u32, &str)]) -> Vec<u8> {
    let mut bytes = b"DIRC".to_vec();
    bytes.extend_from_slice(&version.to_be_bytes());
    bytes.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    let mut previous = "";
    for (mode, path) in entries {
      bytes.extend(entry(version, *mode, path, previous));
      previous = path;
    }
    bytes.extend_from_slice(&[0u8; 20]); // checksum, unread
    bytes
  }

  #[test]
  fn every_index_version_gives_its_regular_files() {
    let entries = [
      (0o100644, "a.js"),
      (0o120000, "link"),
      (0o100755, "bin/mocha.js"),
      (0o160000, "sub"),
      (0o100644, "packages/zod/package.json"),
      (0o100644, "packages/zod/src/index.ts"),
    ];
    for version in [2, 3, 4] {
      assert_eq!(
        index_paths(&index(version, &entries)).unwrap(),
        ["a.js", "bin/mocha.js", "packages/zod/package.json", "packages/zod/src/index.ts"],
        "version {version}"
      );
    }
    assert!(index_paths(b"DIRC\0\0\0\x09\0\0\0\0").is_none());
    assert!(index_paths(&index(2, &entries)[..40]).is_none());
  }

  #[test]
  fn tracked_files_below_the_root_on_disk_outside_hidden_directories() {
    let base = std::env::temp_dir().join(format!("vorpal-tracked-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(base.join(".git")).unwrap();
    std::fs::create_dir_all(base.join("pkg/.hidden")).unwrap();
    for file in ["top.js", "pkg/package.json", "pkg/.hidden/x.js"] {
      std::fs::write(base.join(file), "").unwrap();
    }
    let entries = [(0o100644, "pkg/.hidden/x.js"), (0o100644, "pkg/gone.js"), (0o100644, "pkg/package.json"), (0o100644, "top.js")];
    std::fs::write(base.join(".git/index"), index(2, &entries)).unwrap();
    let mut whole = tracked_files(&base);
    whole.sort();
    assert_eq!(whole, [base.join("pkg/package.json"), base.join("top.js")]);
    assert_eq!(tracked_files(&base.join("pkg")), [base.join("pkg").join("package.json")]);
    // A linked worktree's `.git` file names its git directory.
    let linked = base.join("linked");
    std::fs::create_dir_all(linked.join("gitdir")).unwrap();
    std::fs::write(linked.join(".git"), "gitdir: gitdir\n").unwrap();
    std::fs::write(linked.join("w.js"), "").unwrap();
    std::fs::write(linked.join("gitdir/index"), index(3, &[(0o100644, "w.js")])).unwrap();
    assert_eq!(tracked_files(&linked), [linked.join("w.js")]);
    let _ = std::fs::remove_dir_all(&base);
  }
}
