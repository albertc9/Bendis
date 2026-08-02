use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Once;

use anyhow::{anyhow, bail, Context, Result};
use bender::config::{PartialManifest, PrefixPaths, Validate, ValidationContext};
use bender::diagnostic::Diagnostics;
use serde::Serialize;

static BENDER_DIAGNOSTICS: Once = Once::new();

#[derive(Serialize)]
struct LocalInputsOutput {
    schema_version: u8,
    active_for_update: bool,
    inputs: Vec<LocalInput>,
}

#[derive(Serialize)]
struct LocalInput {}

pub fn run(json: bool) -> Result<()> {
    BENDER_DIAGNOSTICS.call_once(|| Diagnostics::init(HashSet::new()));

    let project_root = Path::new(".");
    let manifest_path = project_root.join("bendis_workspace/Bender.yml");
    let manifest_bytes = fs::read(&manifest_path)
        .with_context(|| "Bendis is not configured: cannot read bendis_workspace/Bender.yml")?;
    if manifest_bytes.iter().all(u8::is_ascii_whitespace) {
        bail!("Bendis is not configured: bendis_workspace/Bender.yml is blank");
    }

    let partial: PartialManifest = serde_yaml_ng::from_slice(&manifest_bytes)
        .with_context(|| "Invalid authoritative bendis_workspace/Bender.yml")?;
    partial
        .prefix_paths(project_root)
        .map_err(|error| anyhow!("Failed to resolve authoritative Bender.yml paths: {error:?}"))?
        .validate(&ValidationContext::default())
        .map_err(|error| anyhow!("Invalid authoritative bendis_workspace/Bender.yml: {error:?}"))?;

    if !json {
        bail!("human-readable local-inputs output is not implemented yet");
    }

    let output = LocalInputsOutput {
        schema_version: 1,
        active_for_update: false,
        inputs: Vec::new(),
    };
    let stdout = io::stdout();
    let mut stdout = stdout.lock();
    serde_json::to_writer_pretty(&mut stdout, &output)
        .context("Failed to write local-inputs JSON output")?;
    writeln!(stdout).context("Failed to finish local-inputs JSON output")?;
    Ok(())
}
