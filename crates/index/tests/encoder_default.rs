//! An installed encoder is ON by default: with no global `encoder.dir`, the model under
//! `$VORPAL_HOME/models` is the selection (f32 before f16); `disable_global` writes `off` (also with nothing on),
//! which shadows that default; an explicit enable wins again. One test: it owns this
//! binary's `VORPAL_HOME`. The model files are stand-ins, so every open fails, stated —
//! the status naming the stand-in proves which selection was in force.

use std::fs;

use vorpal_index::{Searcher, build_index, models};

#[test]
fn an_installed_model_is_selected_until_disabled() {
  let base = std::env::temp_dir().join(format!("vorpal-encoder-default-{}", std::process::id()));
  let _ = fs::remove_dir_all(&base);
  let home = base.join("home");
  let src = base.join("src");
  let out = base.join("index");
  fs::create_dir_all(&src).unwrap();
  fs::create_dir_all(&home).unwrap();
  unsafe {
    std::env::set_var("VORPAL_NO_AUTOWARM", "1");
    std::env::set_var("VORPAL_HOME", &home);
    std::env::remove_var("VORPAL_MODELS_DIR");
  }
  fs::write(src.join("lib.rs"), "pub fn socket_send(buf: u32) -> u32 { buf }\n").unwrap();
  build_index(&src, &out).unwrap();
  let status = || Searcher::open(&out).unwrap().encoder_status().map(|s| s.to_string());

  // Nothing installed: lexical, nothing stated.
  assert_eq!(models::installed_model(), None);
  assert_eq!(status(), None);
  assert!(!models::disable_global().unwrap(), "nothing was on");
  // `off` even so: it holds off the automatic download (`autoinstall`).
  let selection = models::global_selection_path().unwrap();
  assert_eq!(fs::read_to_string(&selection).unwrap().trim(), "off");
  fs::remove_file(&selection).unwrap();

  // A half-installed directory (weights only) is not a model.
  let f16 = home.join("models/coderankembed-f16");
  fs::create_dir_all(&f16).unwrap();
  fs::write(f16.join("model.safetensors"), b"stand-in").unwrap();
  assert_eq!(models::installed_model(), None);

  // Installed f16: selected by default.
  fs::write(f16.join("tokenizer.json"), b"{}").unwrap();
  assert_eq!(models::installed_model().as_deref(), Some(f16.as_path()));
  let said = status().expect("the default selection is opened");
  assert!(said.contains("encoder disabled:") && said.contains("coderankembed-f16"), "{said}");

  // f32 installed too: f32 first.
  let f32 = home.join("models/coderankembed-f32");
  fs::create_dir_all(&f32).unwrap();
  fs::write(f32.join("model.safetensors"), b"stand-in").unwrap();
  fs::write(f32.join("tokenizer.json"), b"{}").unwrap();
  assert!(status().unwrap().contains("coderankembed-f32"));

  // Disabled: `off` shadows the installed default, and stays off.
  assert!(models::disable_global().unwrap(), "the default was on");
  assert_eq!(fs::read_to_string(models::global_selection_path().unwrap()).unwrap().trim(), "off");
  assert_eq!(status(), None);
  assert!(!models::disable_global().unwrap(), "already off");

  // An explicit enable wins over `off`.
  models::enable_global(&f16).unwrap();
  assert!(status().unwrap().contains("coderankembed-f16"));

  let _ = fs::remove_dir_all(&base);
}
