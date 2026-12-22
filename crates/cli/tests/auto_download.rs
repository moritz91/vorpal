//! The automatic model download's decision and its hidden child mode, with no network: every
//! case here is one where nothing downloads. One test: it owns this binary's environment.

use std::fs;

use assert_cmd::{Command, cargo_bin};
use vorpal_index::autoinstall::{Decision, decision};

#[test]
fn the_download_starts_only_with_nothing_installed_selected_or_vetoed() {
  let home = tempfile::tempdir().unwrap();
  let models = home.path().join("models");
  unsafe {
    std::env::set_var("VORPAL_HOME", home.path());
    std::env::remove_var("VORPAL_MODELS_DIR");
    // The workspace sets it for every cargo run (.cargo/config.toml), and CI sets `CI`.
    std::env::remove_var("VORPAL_AUTO_DOWNLOAD");
    std::env::remove_var("CI");
  }
  assert_eq!(decision(), Decision::Start);

  for (name, value, want) in [
    ("VORPAL_AUTO_DOWNLOAD", "0", Decision::OptedOut),
    ("VORPAL_AUTO_DOWNLOAD", "Off", Decision::OptedOut),
    ("VORPAL_AUTO_DOWNLOAD", "1", Decision::Start),
    ("CI", "true", Decision::Ci),
    ("CI", "false", Decision::Start),
  ] {
    unsafe { std::env::set_var(name, value) };
    assert_eq!(decision(), want, "{name}={value}");
    unsafe { std::env::remove_var(name) };
  }

  // A download running elsewhere, then one that failed: neither starts another.
  fs::create_dir_all(&models).unwrap();
  fs::write(models.join(".auto-install.lock"), b"").unwrap();
  assert_eq!(decision(), Decision::Running);
  fs::remove_file(models.join(".auto-install.lock")).unwrap();
  fs::write(models.join(".auto-install.failed"), b"stand-in error\n").unwrap();
  assert_eq!(decision(), Decision::FailedRecently);
  fs::remove_file(models.join(".auto-install.failed")).unwrap();

  // A model installed: nothing to download.
  let f16 = models.join("coderankembed-f16");
  fs::create_dir_all(&f16).unwrap();
  fs::write(f16.join("model.safetensors"), b"stand-in").unwrap();
  fs::write(f16.join("tokenizer.json"), b"{}").unwrap();
  assert_eq!(decision(), Decision::Installed);
  fs::remove_dir_all(&f16).unwrap();

  // `vorpal disable` with nothing installed writes `off`, which holds the download off.
  Command::new(cargo_bin!())
    .env("VORPAL_HOME", home.path())
    .args(["disable", "semantic-f32"])
    .assert()
    .success();
  assert_eq!(fs::read_to_string(home.path().join("encoder.dir")).unwrap().trim(), "off");
  assert_eq!(decision(), Decision::Selected);
  fs::remove_file(home.path().join("encoder.dir")).unwrap();

  // The hidden child re-checks the decision and, vetoed, exits at once having fetched nothing.
  Command::new(cargo_bin!())
    .env("VORPAL_HOME", home.path())
    .env("VORPAL_AUTO_DOWNLOAD", "0")
    .arg(vorpal_index::autoinstall::INSTALL_SENTINEL)
    .assert()
    .success();
  assert!(fs::read_dir(&models).unwrap().next().is_none(), "nothing written to the models root");
  assert!(!home.path().join("model-install.log").exists());
}
