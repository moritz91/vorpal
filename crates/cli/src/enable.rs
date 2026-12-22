//! `vorpal enable <option>` / `vorpal disable <option>` — install/enable and
//! disable the advanced semantic embedder (semantic-tier Stage 6). Enable downloads
//! on request, checksum-pinned; without it the binary downloads the f32 weights in the
//! background once the encoder is wanted (`vorpal_index::autoinstall`). An installed model
//! is on by default; disable turns the global encoder off for exactly the named variant
//! (weights stay installed, per-index `encoderDir` selections are untouched and always
//! win), and with nothing installed it holds off the automatic download.

use std::process::ExitCode;

use anyhow::Result;
use clap::Parser;

use vorpal_index::models::{DisableOutcome, ModelVariant};

#[derive(Parser)]
pub struct EnableArg {
  /// What to enable: `semantic-f32` (pinned upstream weights, 547 MB) or
  /// `semantic-f16` (locally converted, ~274 MB on disk).
  pub option: String,
}

#[derive(Parser)]
pub struct DisableArg {
  /// What to disable: `semantic-f32` or `semantic-f16` — the variant currently
  /// enabled globally.
  pub option: String,
}

fn parse_variant(option: &str) -> Result<ModelVariant> {
  ModelVariant::parse(option).ok_or_else(|| {
    anyhow::anyhow!("unknown option '{option}': expected semantic-f32 or semantic-f16")
  })
}

pub fn run_enable(arg: EnableArg) -> Result<ExitCode> {
  let variant = parse_variant(&arg.option)?;
  let mut progress = |line: &str| println!("{line}");
  let model_dir = vorpal_index::models::install(variant, None, &mut progress)
    .map_err(|e| anyhow::anyhow!("install failed: {e}"))?;
  let selection = vorpal_index::models::enable_global(&model_dir)
    .map_err(|e| anyhow::anyhow!("enabling: {e}"))?;
  println!(
    "advanced embedder ENABLED globally\n  weights: {}\n  enable file: {}\n\
     per-index `encoderDir` in vorpalconfig.yml overrides this; `vorpal disable {}` reverts.",
    model_dir.display(),
    selection.display(),
    arg.option,
  );
  Ok(ExitCode::SUCCESS)
}

pub fn run_disable(arg: DisableArg) -> Result<ExitCode> {
  let variant = parse_variant(&arg.option)?;
  match vorpal_index::models::disable_variant(variant)
    .map_err(|e| anyhow::anyhow!("disabling: {e}"))?
  {
    DisableOutcome::Disabled(model_dir) => {
      println!(
        "advanced embedder DISABLED globally\n  weights kept: {}\n\
         re-enable with `vorpal enable {}`; per-index `encoderDir` selections are untouched.",
        model_dir.display(),
        arg.option,
      );
      Ok(ExitCode::SUCCESS)
    }
    DisableOutcome::NotEnabled => {
      println!("nothing is enabled globally; the automatic model download is off too");
      Ok(ExitCode::SUCCESS)
    }
    DisableOutcome::EnabledElsewhere(current) => {
      anyhow::bail!(
        "the global enable points at {}, not {} — nothing disabled \
         (disable the matching variant instead)",
        current.display(),
        arg.option,
      );
    }
  }
}

#[derive(Parser)]
pub struct ServeEncoderArg {
  /// The model directory; default: the globally enabled model (`vorpal enable`).
  #[clap(long)]
  pub model: Option<std::path::PathBuf>,
  /// The socket to listen on; default: `VORPAL_ENCODER_SOCKET`, else
  /// `$VORPAL_HOME/encoder.sock` (`~/.vorpal/encoder.sock`).
  #[clap(long)]
  pub socket: Option<std::path::PathBuf>,
}

/// `vorpal serve-encoder`: one copy of the query encoder on the GPU for every Vorpal
/// process on this machine that sets `VORPAL_QUERY_ENCODER=shared`. Runs until stopped.
pub fn run_serve_encoder(arg: ServeEncoderArg) -> Result<ExitCode> {
  let ready = |label: &str, socket: &std::path::Path| {
    eprintln!("serving query embeddings on {label} at {}", socket.display());
  };
  vorpal_index::models::serve_encoder(arg.model.as_deref(), arg.socket.as_deref(), ready)
    .map_err(|e| anyhow::anyhow!("serve-encoder: {e}"))?;
  Ok(ExitCode::SUCCESS)
}
