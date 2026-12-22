//! Automatic model download: the semantic encoder on by default even on a fresh install.
//!
//! When a search or an index build wants the encoder and none is selected (no global
//! `encoder.dir`, no per-index selection, no installed model), the `vorpal` binary downloads
//! the pinned full-precision weights ([`ModelVariant::F32`]) in a **detached child process**,
//! the way [`crate::autowarm`] warms the ANN tier: the command at hand never waits, runs
//! lexically as before, and every command after the install uses the model (the installed-model
//! default, [`crate::models`]). Nothing is written to `encoder.dir`, so `vorpal disable` and an
//! explicit `vorpal enable` keep their meaning.
//!
//! Containment, each rule a veto:
//!
//! 1. **Only registered binaries download.** `register()` is called by the `vorpal` main only:
//!    never by `vorpal-index`, tests, the language bindings or embedding hosts.
//! 2. **Opt-outs:** `encoder.dir` saying `off` (what `vorpal disable` writes, also before any
//!    install), `VORPAL_AUTO_DOWNLOAD=0` (or `off`, `false`, `no`), a `CI` environment, and a
//!    read-only process ([`crate::set_read_only`]).
//! 3. **Once:** one spawn per process; across processes, a lock file in the models root while a
//!    download runs, and after a failure a marker that holds retries off for a day. The child
//!    logs to `$VORPAL_HOME/model-install.log`.
//!
//! The child is re-entered through an argv sentinel (`<exe> __install-model`), as the warm is.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use crate::models::{self, ModelVariant};

/// The argv sentinel a registered binary handles before any argument parsing.
pub const INSTALL_SENTINEL: &str = "__install-model";

/// The variant downloaded automatically: the published weights, unrounded.
pub const AUTO_VARIANT: ModelVariant = ModelVariant::F32;

/// A running download's lock older than this is taken to be a crashed child's.
const LOCK_STALE: Duration = Duration::from_secs(2 * 60 * 60);
/// After a failed download, no new attempt for this long.
const RETRY_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

static REGISTERED: AtomicBool = AtomicBool::new(false);
static SPAWNED: AtomicBool = AtomicBool::new(false);

/// Declare that this process's `main` handles [`INSTALL_SENTINEL`]: the `vorpal` binary only.
pub fn register() {
  REGISTERED.store(true, Ordering::Release);
}

/// Why no download starts (or `Start`): the decision [`maybe_spawn`] acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
  Start,
  /// `VORPAL_AUTO_DOWNLOAD` says no.
  OptedOut,
  /// A `CI` environment.
  Ci,
  /// A read-only process.
  ReadOnly,
  /// `encoder.dir` exists: `off`, or a model of its own.
  Selected,
  /// A model is installed already.
  Installed,
  /// Another process is downloading.
  Running,
  /// The last attempt failed less than a day ago.
  FailedRecently,
}

/// The decision for this process's environment and `$VORPAL_HOME`, without side effects.
pub fn decision() -> Decision {
  let env = |name: &str| std::env::var(name).ok();
  if env("VORPAL_AUTO_DOWNLOAD").is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no")) {
    return Decision::OptedOut;
  }
  if env("CI").is_some_and(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "" | "0" | "false")) {
    return Decision::Ci;
  }
  if crate::is_read_only() {
    return Decision::ReadOnly;
  }
  if models::global_selection_path().is_ok_and(|path| path.exists()) {
    return Decision::Selected;
  }
  if models::installed_model().is_some() {
    return Decision::Installed;
  }
  let Ok(root) = models::models_root() else {
    return Decision::Selected;
  };
  if younger_than(&lock_path(&root), LOCK_STALE) {
    return Decision::Running;
  }
  if younger_than(&failed_path(&root), RETRY_AFTER) {
    return Decision::FailedRecently;
  }
  Decision::Start
}

fn lock_path(root: &Path) -> PathBuf {
  root.join(".auto-install.lock")
}

fn failed_path(root: &Path) -> PathBuf {
  root.join(".auto-install.failed")
}

fn younger_than(path: &Path, age: Duration) -> bool {
  std::fs::metadata(path)
    .and_then(|meta| meta.modified())
    .is_ok_and(|at| SystemTime::now().duration_since(at).map_or(true, |elapsed| elapsed < age))
}

/// Start the background download if this process may (see the module rules). Best-effort:
/// every failure leaves the encoder off, as it was.
pub(crate) fn maybe_spawn() {
  if !REGISTERED.load(Ordering::Acquire) || decision() != Decision::Start {
    return;
  }
  if SPAWNED.swap(true, Ordering::AcqRel) {
    return;
  }
  let (Ok(exe), Ok(root)) = (std::env::current_exe(), models::models_root()) else {
    return;
  };
  let mut command = std::process::Command::new(exe);
  command
    .arg(INSTALL_SENTINEL)
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null());
  // Its own process group: Ctrl-C on this command leaves the download running.
  #[cfg(unix)]
  {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
  }
  if let Ok(mut child) = command.spawn() {
    eprintln!(
      "vorpal: downloading the semantic search model (CodeRankEmbed, 547 MB) in the background to {}; \
       searches use it once it is installed. To keep it off: `vorpal disable semantic-f32` or VORPAL_AUTO_DOWNLOAD=0.",
      root.join(AUTO_VARIANT.directory()).display()
    );
    // Reap the child from a detached thread, so a long-lived process gathers no zombie.
    std::thread::spawn(move || {
      let _ = child.wait();
    });
  }
}

/// If this process's argv is the install sentinel, download and exit the process. The `vorpal`
/// main calls this first thing.
pub fn run_if_sentinel() {
  if std::env::args_os().nth(1).as_deref() != Some(std::ffi::OsStr::new(INSTALL_SENTINEL)) {
    return;
  }
  std::process::exit(run_child());
}

fn run_child() -> i32 {
  // The parent decided a moment ago; another process may have since.
  if decision() != Decision::Start {
    return 0;
  }
  let Ok(root) = models::models_root() else { return 1 };
  if std::fs::create_dir_all(&root).is_err() {
    return 1;
  }
  let lock = lock_path(&root);
  // A stale lock (a crashed child's) passed `decision`: take it over.
  let _ = std::fs::remove_file(&lock);
  if std::fs::OpenOptions::new().write(true).create_new(true).open(&lock).is_err() {
    return 0;
  }
  let mut log = models::vorpal_home()
    .ok()
    .and_then(|home| std::fs::OpenOptions::new().create(true).append(true).open(home.join("model-install.log")).ok());
  let mut line = |text: &str| {
    if let Some(log) = log.as_mut() {
      use std::io::Write;
      let _ = writeln!(log, "{text}");
    }
  };
  line("automatic download of the semantic search model");
  let outcome = models::install(AUTO_VARIANT, None, &mut line);
  let code = match outcome {
    Ok(dir) => {
      let _ = std::fs::remove_file(failed_path(&root));
      line(&format!("installed: {}", dir.display()));
      0
    }
    Err(error) => {
      let _ = std::fs::write(failed_path(&root), format!("{error}\n"));
      line(&format!("failed (next attempt in a day): {error}"));
      1
    }
  };
  let _ = std::fs::remove_file(&lock);
  code
}
