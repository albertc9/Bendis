use anyhow::{bail, Context, Result};
use colored::Colorize;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::fs;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use super::hardening::{self, HardeningStatus};
use super::local_inputs::{self, LocalInput, LocalInputKind};
use crate::converter::format;
use crate::source_policy::{GitGateEnvironment, SourcePolicy};
use crate::utils::config::{self, BendisConfig};

const TRACKED_TRANSACTION_PATHS: &[&str] = &[
    "Bender.yml",
    ".bender.yml",
    "Bender.lock",
    ".gitignore",
    "bendis_workspace/Bender.lock",
    "bendis_workspace/Bender.yml",
    "bendis_workspace/.bender.yml",
    "bendis_workspace/source-policy.toml",
    "bendis_workspace/.gitignore",
];

#[derive(Default)]
struct ConflictCleanupResult {
    removed: usize,
    preserved: Vec<String>,
}

struct ActiveConfigSnapshot {
    bender: Vec<u8>,
    overrides: Vec<u8>,
    lock: Vec<u8>,
}

impl ActiveConfigSnapshot {
    fn capture(root: &Path) -> Result<Self> {
        Ok(Self {
            bender: fs::read(root.join("Bender.yml"))
                .context("Failed to snapshot normal Bender.yml")?,
            overrides: fs::read(root.join(".bender.yml"))
                .context("Failed to snapshot normal .bender.yml")?,
            lock: fs::read(root.join("Bender.lock"))
                .context("Failed to snapshot normal Bender.lock")?,
        })
    }

    fn restore(&self, root: &Path) -> Result<()> {
        fs::write(root.join("Bender.yml"), &self.bender)
            .context("Failed to restore normal Bender.yml")?;
        fs::write(root.join(".bender.yml"), &self.overrides)
            .context("Failed to restore normal .bender.yml")?;
        fs::write(root.join("Bender.lock"), &self.lock)
            .context("Failed to restore normal Bender.lock")?;
        Ok(())
    }
}

struct FileSnapshot {
    path: PathBuf,
    contents: Option<Vec<u8>>,
}

#[derive(Deserialize, Serialize)]
struct TransactionJournal {
    files: Vec<TransactionJournalEntry>,
}

#[derive(Deserialize, Serialize)]
struct TransactionJournalEntry {
    path: String,
    existed: bool,
    backup: Option<String>,
}

struct TrackedConfigurationSnapshot {
    root: PathBuf,
    files: Vec<FileSnapshot>,
}

impl TrackedConfigurationSnapshot {
    fn capture(root: &Path, workspace: &Path) -> Result<Self> {
        let root = root
            .canonicalize()
            .with_context(|| format!("Failed to resolve {}", root.display()))?;
        workspace
            .canonicalize()
            .with_context(|| format!("Failed to resolve {}", workspace.display()))?;
        let files = TRACKED_TRANSACTION_PATHS
            .iter()
            .map(|relative| root.join(relative))
            .map(|path| {
                let contents = if path.exists() {
                    Some(
                        fs::read(&path)
                            .with_context(|| format!("Failed to snapshot {}", path.display()))?,
                    )
                } else {
                    None
                };
                Ok(FileSnapshot { path, contents })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { root, files })
    }

    fn restore(&self) -> Result<()> {
        for file in &self.files {
            match &file.contents {
                Some(contents) => fs::write(&file.path, contents)
                    .with_context(|| format!("Failed to restore {}", file.path.display()))?,
                None if file.path.exists() => fs::remove_file(&file.path)
                    .with_context(|| format!("Failed to remove {}", file.path.display()))?,
                None => {}
            }
        }
        Ok(())
    }

    fn journal(&self) -> Result<TransactionJournal> {
        let files = self
            .files
            .iter()
            .enumerate()
            .map(|(index, file)| {
                let path = file
                    .path
                    .strip_prefix(&self.root)
                    .with_context(|| {
                        format!("Tracked path is outside project: {}", file.path.display())
                    })?
                    .to_string_lossy()
                    .replace('\\', "/");
                Ok(TransactionJournalEntry {
                    path,
                    existed: file.contents.is_some(),
                    backup: file.contents.as_ref().map(|_| format!("{index}.backup")),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(TransactionJournal { files })
    }

    fn changed_path(&self) -> Result<Option<String>> {
        for file in &self.files {
            let current = if file.path.exists() {
                Some(
                    fs::read(&file.path)
                        .with_context(|| format!("Failed to compare {}", file.path.display()))?,
                )
            } else {
                None
            };
            if current != file.contents {
                let relative = file
                    .path
                    .strip_prefix(&self.root)
                    .unwrap_or(&file.path)
                    .to_string_lossy()
                    .replace('\\', "/");
                return Ok(Some(relative));
            }
        }
        Ok(None)
    }
}

struct TrackedConfigurationTransaction {
    snapshot: TrackedConfigurationSnapshot,
    journal_path: PathBuf,
    backup_dir: PathBuf,
    committed: bool,
}

impl TrackedConfigurationTransaction {
    fn recover(root: &Path, workspace: &Path) -> Result<bool> {
        let state_dir = workspace.join(".bendis");
        let journal_path = state_dir.join("transaction.json");
        let backup_dir = state_dir.join("transaction-backups");
        let temporary_journal = state_dir.join("transaction.json.tmp");
        if !journal_path.is_file() {
            if backup_dir.exists() {
                fs::remove_dir_all(&backup_dir)
                    .context("Failed to remove orphaned transaction backups")?;
            }
            if temporary_journal.exists() {
                fs::remove_file(&temporary_journal)
                    .context("Failed to remove orphaned transaction journal")?;
            }
            return Ok(false);
        }

        let root = root
            .canonicalize()
            .with_context(|| format!("Failed to resolve {}", root.display()))?;
        let journal: TransactionJournal = serde_json::from_slice(
            &fs::read(&journal_path).context("Failed to read interrupted transaction journal")?,
        )
        .context("Failed to parse interrupted transaction journal")?;
        for entry in journal.files {
            if !TRACKED_TRANSACTION_PATHS.contains(&entry.path.as_str()) {
                bail!(
                    "transaction journal contains an unsupported path: {}",
                    entry.path
                );
            }
            let target = root.join(&entry.path);
            if entry.existed {
                let backup = entry.backup.context("transaction backup name is missing")?;
                if backup.contains('/') || backup.contains('\\') {
                    bail!("transaction journal contains an invalid backup name");
                }
                let contents = fs::read(backup_dir.join(backup))
                    .with_context(|| format!("Failed to read backup for {}", entry.path))?;
                fs::write(&target, contents)
                    .with_context(|| format!("Failed to recover {}", target.display()))?;
            } else if target.exists() {
                fs::remove_file(&target)
                    .with_context(|| format!("Failed to recover {}", target.display()))?;
            }
        }
        fs::remove_file(&journal_path).context("Failed to clear recovered transaction journal")?;
        if backup_dir.exists() {
            fs::remove_dir_all(&backup_dir)
                .context("Failed to clear recovered transaction backups")?;
        }
        Ok(true)
    }

    fn begin(root: &Path, workspace: &Path) -> Result<Self> {
        let snapshot = TrackedConfigurationSnapshot::capture(root, workspace)?;
        let state_dir = workspace.join(".bendis");
        let journal_path = state_dir.join("transaction.json");
        let temporary_journal = state_dir.join("transaction.json.tmp");
        let backup_dir = state_dir.join("transaction-backups");
        if backup_dir.exists() {
            fs::remove_dir_all(&backup_dir)
                .context("Failed to clear previous transaction backups")?;
        }
        fs::create_dir_all(&backup_dir).context("Failed to create transaction backup directory")?;

        let journal = snapshot.journal()?;
        for (file, entry) in snapshot.files.iter().zip(&journal.files) {
            if let (Some(contents), Some(backup)) = (&file.contents, &entry.backup) {
                fs::write(backup_dir.join(backup), contents)
                    .with_context(|| format!("Failed to back up {}", entry.path))?;
            }
        }
        let journal_bytes = serde_json::to_vec_pretty(&journal)
            .context("Failed to serialize transaction journal")?;
        fs::write(&temporary_journal, journal_bytes)
            .context("Failed to stage transaction journal")?;
        fs::rename(&temporary_journal, &journal_path)
            .context("Failed to activate transaction journal")?;

        Ok(Self {
            snapshot,
            journal_path,
            backup_dir,
            committed: false,
        })
    }

    fn commit(&mut self) -> Result<()> {
        fs::remove_file(&self.journal_path).context("Failed to commit transaction journal")?;
        self.committed = true;
        if self.backup_dir.exists() {
            fs::remove_dir_all(&self.backup_dir)
                .context("Failed to remove committed transaction backups")?;
        }
        Ok(())
    }

    fn ensure_unchanged(&self) -> Result<()> {
        if let Some(path) = self.snapshot.changed_path()? {
            bail!("tracked dependency input changed during update: {path}");
        }
        Ok(())
    }

    fn cancel_without_restore(&mut self) -> Result<()> {
        fs::remove_file(&self.journal_path).context("Failed to cancel transaction journal")?;
        self.committed = true;
        if self.backup_dir.exists() {
            fs::remove_dir_all(&self.backup_dir)
                .context("Failed to remove cancelled transaction backups")?;
        }
        Ok(())
    }

    fn clear_journal(&self) {
        let _ = fs::remove_file(&self.journal_path);
        let _ = fs::remove_dir_all(&self.backup_dir);
    }
}

impl Drop for TrackedConfigurationTransaction {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.snapshot.restore();
            self.clear_journal();
        }
    }
}

struct ProjectUpdateLock {
    _file: File,
}

impl ProjectUpdateLock {
    fn acquire(workspace: &Path) -> Result<Self> {
        let state_dir = workspace.join(".bendis");
        fs::create_dir_all(&state_dir)
            .context("Failed to create bendis_workspace/.bendis transaction directory")?;
        let path = state_dir.join("update.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("Failed to open {}", path.display()))?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Self { _file: file }),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                bail!("another Bendis update is already running for this project")
            }
            Err(error) => Err(error).context("Failed to acquire the Bendis project update lock"),
        }
    }
}

fn cleanup_stale_candidates(workspace: &Path) -> Result<usize> {
    let state_dir = workspace.join(".bendis");
    if !state_dir.is_dir() {
        return Ok(0);
    }

    let mut removed = 0;
    for entry in fs::read_dir(&state_dir)
        .with_context(|| format!("Failed to scan {}", state_dir.display()))?
    {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(identifier) = name.strip_prefix("candidate-") else {
            continue;
        };
        let mut components = identifier.split('-');
        let generated_name = matches!(
            (components.next(), components.next(), components.next()),
            (Some(pid), Some(nonce), None)
                if !pid.is_empty()
                    && pid.bytes().all(|byte| byte.is_ascii_digit())
                    && !nonce.is_empty()
                    && nonce.bytes().all(|byte| byte.is_ascii_digit())
        );
        if !generated_name {
            continue;
        }

        let path = entry.path();
        fs::remove_dir_all(&path)
            .with_context(|| format!("Failed to remove stale candidate {}", path.display()))?;
        removed += 1;
    }
    Ok(removed)
}

struct CandidateState {
    root: PathBuf,
    workspace: PathBuf,
}

#[derive(Deserialize)]
struct EffectiveBenderConfig {
    db_dir: Option<PathBuf>,
    git: String,
}

impl CandidateState {
    fn create(root: &Path, workspace: &Path, inputs: &[LocalInput]) -> Result<Self> {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("system clock is before the Unix epoch")?
            .as_nanos();
        let candidate_root = workspace
            .join(".bendis")
            .join(format!("candidate-{}-{nonce}", std::process::id()));
        let candidate_workspace = candidate_root.join("bendis_workspace");
        fs::create_dir_all(&candidate_workspace)
            .context("Failed to create candidate dependency workspace")?;

        for name in ["Bender.yml", ".bender.yml", "Bender.lock"] {
            let source = workspace.join(name);
            if source.is_file() {
                fs::copy(&source, candidate_workspace.join(name))
                    .with_context(|| format!("Failed to stage bendis_workspace/{name}"))?;
            }
        }
        fs::copy(
            candidate_workspace.join(".bender.yml"),
            candidate_root.join(".bender.yml"),
        )
        .context("Failed to stage candidate root .bender.yml")?;

        for input in inputs {
            copy_project_local_input(root, &candidate_workspace, input)?;
            copy_project_local_input(root, &candidate_root, input)?;
        }

        Ok(Self {
            root: candidate_root,
            workspace: candidate_workspace,
        })
    }
}

impl Drop for CandidateState {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub fn run(hard: bool) -> Result<()> {
    verify_bender_version()?;

    // Check for legacy structure and offer migration
    if config::check_and_migrate_if_needed()? {
        // Migration was performed or user declined
        // If migration was successful, continue with update
        // If user declined, exit
        if !config::get_bendis_dir().exists() {
            // User declined migration and no new structure exists
            bail!(
                "error: bendis_workspace directory not found\nrun `bendis init` to migrate or initialize the project"
            );
        }
    }

    println!("Updating dependencies...");

    // Load configuration
    let cfg = BendisConfig::load()?;

    let bendis_dir = config::get_bendis_dir();
    let root_dir = config::get_root_dir();

    // Check if bendis_workspace directory exists
    if !bendis_dir.exists() {
        bail!(
            "error: bendis_workspace directory not found\nrun `bendis init` first to initialize the project"
        );
    }
    let project_local_inputs = local_inputs::recognize(&root_dir)?;
    println!(
        "Project-local inputs: {}",
        project_local_input_summary(&project_local_inputs)
    );
    let _project_lock = ProjectUpdateLock::acquire(&bendis_dir)?;
    if TrackedConfigurationTransaction::recover(&root_dir, &bendis_dir)? {
        println!("Recovered an interrupted Bendis update");
    }
    let removed_candidates = cleanup_stale_candidates(&bendis_dir)?;
    if removed_candidates == 1 {
        println!("Removed 1 stale dependency candidate");
    } else if removed_candidates > 1 {
        println!("Removed {removed_candidates} stale dependency candidates");
    }
    let source_policy_path = bendis_dir.join("source-policy.toml");
    if !source_policy_path.is_file() {
        bail!(
            "source policy not found: bendis_workspace/source-policy.toml\n\
             update the project repository or create the policy file"
        );
    }
    let mut source_policy = SourcePolicy::load(&source_policy_path)?;
    let git_gate = GitGateEnvironment::create(&root_dir, &source_policy_path, &mut source_policy)?;
    let mut transaction = TrackedConfigurationTransaction::begin(&root_dir, &bendis_dir)?;

    // Step 1: Synchronize ignored local dependencies and create a disposable candidate.
    println!("  Syncing project-local inputs to bendis_workspace/...");
    sync_project_local_inputs(&root_dir, &bendis_dir, &project_local_inputs)?;
    let candidate = CandidateState::create(&root_dir, &bendis_dir, &project_local_inputs)?;
    verify_bender_configuration(&candidate.workspace, &git_gate)?;

    // Step 2: Resolve and convert entirely inside the candidate root.
    println!("  Preparing cache files (it may take long)...");
    run_bender_update_in_bendis(
        &candidate.root,
        &candidate.workspace,
        cfg.silent_mode == 1,
        &git_gate,
    )?;
    println!("  Converting URLs...");
    let configs_changed = format::convert(
        &candidate.workspace,
        &candidate.root,
        &root_dir,
        &source_policy,
    )?;

    // Step 3: Materialize and verify the candidate before touching active files.
    println!("  Checking for changes...");
    if configs_changed {
        println!("  Detected changes, checking out dependencies...");
    } else {
        println!("  No changes detected, checking local dependency cache...");
    }
    run_bender_checkout_in_root_with_gate(
        &candidate.root,
        Path::new("bender"),
        Some(&git_gate),
        true,
    )?;
    git_gate.verify_lfs_support_in(&candidate.root)?;
    verify_completion(&candidate.root)?;
    let source_summary = git_gate.summarize_sources(&source_policy, &candidate.root)?;

    // Step 4: Refuse to overwrite tracked inputs changed during resolution.
    if let Err(error) = transaction.ensure_unchanged() {
        transaction.cancel_without_restore()?;
        return Err(error);
    }

    // Step 5: Activate the complete candidate under the recovery journal.
    for name in ["Bender.yml", ".bender.yml", "Bender.lock"] {
        fs::copy(candidate.root.join(name), root_dir.join(name))
            .with_context(|| format!("Failed to activate {name}"))?;
    }
    fs::copy(
        candidate.workspace.join("Bender.lock"),
        bendis_dir.join("Bender.lock"),
    )
    .context("Failed to activate bendis_workspace/Bender.lock")?;
    git_gate.commit_policy_transition()?;

    let mut gitignore_warning = None;
    if cfg.gitignore_check == 1 {
        if let Err(e) = config::check_bendis_gitignore() {
            gitignore_warning = Some(e.to_string());
        }
    }
    println!("  Updating bendis_workspace/.gitignore...");
    config::ensure_bendis_workspace_gitignore_entries()?;
    println!("  Updating root .gitignore...");
    config::ensure_root_gitignore_excludes_hw_target()?;

    // The candidate proved remote materialization; activate the root checkout locally.
    run_bender_checkout_in_root_with_gate(&root_dir, Path::new("bender"), Some(&git_gate), false)?;
    println!("  Cleaning up cache...");
    cleanup_bendis_workspace_bender_dir(&bendis_dir, cfg.storage_saving_mode == 1)?;
    verify_completion(&root_dir)?;
    transaction.commit()?;
    drop(candidate);
    println!(
        "Source policy: {} IHEP, {} GitHub exception, {} outside scope",
        source_summary.ihep,
        source_summary.github_exceptions.len(),
        source_summary.outside_scope.len()
    );
    for repository in git_gate.retired_exceptions() {
        println!("Switched to IHEP: {repository}");
    }
    for repository in &source_summary.github_exceptions {
        println!("GitHub exception: {repository}");
    }
    for repository in &source_summary.outside_scope {
        println!("Outside scope: {repository}");
    }

    // Display gitignore warning if there was an issue
    if let Some(warning_msg) = gitignore_warning {
        eprintln!("\n{}", "warning:".yellow().bold());
        eprintln!("  {}", warning_msg);
        eprintln!("  Some files in bendis_workspace/ may be tracked by git unexpectedly.");
        eprintln!("  Please review bendis_workspace/.gitignore and ensure it contains the required entries.");
        eprintln!(
            "  To disable this check, set 'gitignore_check = 0' in: {}",
            "bendis config".cyan()
        );
    }

    if hard {
        let project_local_input_paths: Vec<_> = project_local_inputs
            .iter()
            .map(|input| input.path.clone())
            .collect();
        let normal_config = ActiveConfigSnapshot::capture(&root_dir)?;
        println!("Preparing AegisRTL workspace...");
        let result = match hardening::run(&root_dir, &git_gate, &project_local_input_paths) {
            Ok(result) => result,
            Err(error) => {
                if let Err(restore_error) = normal_config.restore(&root_dir) {
                    eprintln!(
                        "Hardening failed; normal dependency configuration could not be restored"
                    );
                    return Err(error.context(format!(
                        "failed to restore normal dependency configuration: {restore_error:#}"
                    )));
                }
                eprintln!("Hardening failed; normal dependency configuration restored");
                return Err(error);
            }
        };
        for message in hardening_completion_messages(&result) {
            println!("{message}");
        }
    }

    let cleanup = cleanup_generated_conflict_copies(&root_dir, &bendis_dir, hard)?;
    if cleanup.removed > 0 {
        println!("Removed generated conflict copies: {}", cleanup.removed);
    }
    for path in cleanup.preserved {
        eprintln!("Warning: possible workspace conflict copy was not removed: {path}");
    }

    println!("Done");

    Ok(())
}

fn sync_project_local_inputs(root: &Path, workspace: &Path, inputs: &[LocalInput]) -> Result<()> {
    for input in inputs {
        let destination = workspace.join(&input.path);
        if destination.exists() {
            match input.kind {
                LocalInputKind::File => fs::remove_file(&destination),
                LocalInputKind::Directory => fs::remove_dir_all(&destination),
            }
            .with_context(|| format!("Failed to replace Workspace Input Mirror {}", input.path))?;
        }
        copy_project_local_input(root, workspace, input)?;
    }
    Ok(())
}

fn project_local_input_summary(inputs: &[LocalInput]) -> String {
    if inputs.is_empty() {
        return "(none)".to_string();
    }
    inputs
        .iter()
        .map(|input| match input.kind {
            LocalInputKind::Directory => format!("{}/", input.path),
            LocalInputKind::File => input.path.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn copy_project_local_input(
    root: &Path,
    destination_root: &Path,
    input: &LocalInput,
) -> Result<()> {
    let source = root.join(&input.path);
    let destination = destination_root.join(&input.path);
    match input.kind {
        LocalInputKind::Directory => config::copy_dir_recursive(&source, &destination),
        LocalInputKind::File => {
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("Failed to create directory {}", parent.display()))?;
            }
            fs::copy(&source, &destination)
                .map(|_| ())
                .with_context(|| {
                    format!(
                        "Failed to copy project-local input {} to {}",
                        source.display(),
                        destination.display()
                    )
                })
        }
    }
}

fn verify_bender_version() -> Result<()> {
    let output = Command::new("bender")
        .arg("--version")
        .output()
        .context("Failed to run bender. Is bender installed and in PATH?")?;
    if !output.status.success() {
        bail!(
            "failed to query Bender version: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let (major, minor, patch) = text
        .split_whitespace()
        .find_map(parse_bender_version)
        .context("failed to parse `bender --version` output")?;
    if (major, minor, patch) < (0, 32, 1) || (major, minor, patch) >= (0, 33, 0) {
        bail!("Bender >=0.32.1 and <0.33.0 is required; found {major}.{minor}.{patch}");
    }
    Ok(())
}

fn verify_bender_configuration(
    candidate_workspace: &Path,
    git_gate: &GitGateEnvironment,
) -> Result<()> {
    let mut command = Command::new("bender");
    command.arg("config").current_dir(candidate_workspace);
    git_gate.apply(&mut command)?;
    let output = command
        .output()
        .context("failed to inspect effective Bender configuration")?;
    if !output.status.success() {
        bail!(
            "failed to inspect effective Bender configuration: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let config: EffectiveBenderConfig = serde_json::from_slice(&output.stdout)
        .context("failed to parse effective Bender configuration")?;
    if config.git != "git" {
        bail!(
            "Bender Git command must be the interceptable basename `git`; found {}",
            config.git
        );
    }
    if config.db_dir.as_deref() != Some(git_gate.database_dir()) {
        bail!(
            "Bender db_dir must use the isolated source-policy database; found {}",
            config
                .db_dir
                .as_deref()
                .map_or_else(|| "<unset>".into(), |path| path.display().to_string())
        );
    }
    Ok(())
}

fn parse_bender_version(token: &str) -> Option<(u64, u64, u64)> {
    let token = token.strip_prefix('v').unwrap_or(token);
    let mut parts = token.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts
        .next()?
        .split(|character: char| !character.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    Some((major, minor, patch))
}

fn hardening_completion_messages(result: &hardening::HardeningResult) -> Vec<String> {
    match result.status {
        HardeningStatus::Completed => vec![
            format!(
                "Hardening completed. Changed RTL files: {}",
                result.changed_files.len()
            ),
            "Hardened RTL dependencies activated".to_string(),
        ],
        HardeningStatus::Skipped => vec![
            "Hardening skipped: aegisrtl/scripts/harden.sh was not found".to_string(),
            "Local RTL dependencies activated without hardening".to_string(),
        ],
    }
}

#[cfg(test)]
fn restore_root_override_for_workspace_update(bendis_dir: &Path, root_dir: &Path) -> Result<()> {
    let source = bendis_dir.join(".bender.yml");
    if !source.is_file() {
        bail!("error: bendis_workspace/.bender.yml not found");
    }
    fs::copy(&source, root_dir.join(".bender.yml"))
        .context("Failed to restore root .bender.yml from bendis_workspace")?;
    Ok(())
}

fn run_bender_update_in_bendis(
    candidate_root: &Path,
    bendis_dir: &Path,
    silent: bool,
    git_gate: &GitGateEnvironment,
) -> Result<()> {
    let mut cmd = Command::new("bender");
    cmd.args(["-d", "./bendis_workspace", "update"])
        .current_dir(candidate_root);
    git_gate.apply(&mut cmd)?;

    // Always capture output for error logging
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .context("Failed to run bender. Is bender installed and in PATH?")?;

    // Drain both pipes concurrently so one full pipe cannot block the child.
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let stdout_thread = thread::spawn(move || read_bender_lines(stdout, silent, false));
    let stderr_thread = thread::spawn(move || read_bender_lines(stderr, silent, true));

    let status = child.wait().context("Failed to wait for bender process")?;
    let mut log_buffer = stdout_thread
        .join()
        .map_err(|_| anyhow::anyhow!("stdout reader thread panicked"))??;
    log_buffer.extend(
        stderr_thread
            .join()
            .map_err(|_| anyhow::anyhow!("stderr reader thread panicked"))??,
    );

    if !status.success() {
        // Always display full log on error, regardless of silent mode
        eprintln!(
            "\n{}",
            "Error: bender update failed in bendis_workspace/".red()
        );
        eprintln!("\nCommand output:");
        for log_line in &log_buffer {
            eprint!("{}", log_line);
        }

        // Check for specific fetch/version error pattern
        let has_fetch_error = log_buffer.iter().any(|line| {
            line.contains("Fetching Dependency")
                && line.contains("cannot satisfy requirement")
                && line.contains("may need fetch")
        });

        if has_fetch_error {
            eprintln!("\n{}", "Possible solution:".yellow());
            eprintln!(
                "  1. Delete {} directory",
                "bendis_workspace/.bender/".cyan()
            );
            eprintln!("  2. Check your internet connection");
            eprintln!("  3. Run {} again", "bendis update".cyan());
        }

        bail!("error: bender update in bendis_workspace/ failed");
    }

    // Check if Bender.lock was created
    let lock_file = bendis_dir.join("Bender.lock");
    if !lock_file.exists() {
        bail!("error: failed to generate bendis_workspace/Bender.lock");
    }

    Ok(())
}

fn read_bender_lines<R: Read>(reader: R, silent: bool, stderr: bool) -> io::Result<Vec<String>> {
    let mut reader = BufReader::new(reader);
    let mut lines = Vec::new();
    let mut line = String::new();
    loop {
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        if !silent {
            if stderr {
                eprint!("{line}");
            } else {
                print!("{line}");
            }
        }
        lines.push(std::mem::take(&mut line));
    }
    Ok(lines)
}

#[cfg(test)]
fn run_bender_checkout_in_root(root_dir: &Path, bender: &Path) -> Result<()> {
    run_bender_checkout_in_root_with_gate(root_dir, bender, None, true)
}

fn run_bender_checkout_in_root_with_gate(
    root_dir: &Path,
    bender: &Path,
    git_gate: Option<&GitGateEnvironment>,
    discard_local_checkouts_before_remote: bool,
) -> Result<()> {
    let mut local = Command::new(bender);
    local
        .args(["--local", "--git-submodules", "false", "checkout"])
        .current_dir(root_dir);
    if let Some(git_gate) = git_gate {
        git_gate.apply(&mut local)?;
    }
    let local = local
        .output()
        .context("Failed to run bender. Is bender installed and in PATH?")?;
    if local.status.success() && incomplete_checkout_submodule(root_dir, git_gate)?.is_none() {
        return Ok(());
    }

    println!("  Local checkout could not be completed; retrying with remote access");
    if discard_local_checkouts_before_remote {
        let checkouts = root_dir.join(".bender/git/checkouts");
        if checkouts.is_dir() {
            fs::remove_dir_all(&checkouts).with_context(|| {
                format!(
                    "Failed to discard incomplete candidate checkouts: {}",
                    checkouts.display()
                )
            })?;
        }
    }
    let mut remote = Command::new(bender);
    remote.arg("checkout").current_dir(root_dir);
    if let Some(git_gate) = git_gate {
        git_gate.apply(&mut remote)?;
    }
    let remote = remote
        .output()
        .context("Failed to retry bender checkout with remote access")?;
    if !remote.status.success() {
        eprint!("{}", String::from_utf8_lossy(&remote.stdout));
        eprint!("{}", String::from_utf8_lossy(&remote.stderr));
        bail!("bender checkout failed in root directory");
    }
    if let Some(detail) = incomplete_checkout_submodule(root_dir, git_gate)? {
        bail!("bender checkout did not produce complete dependency submodules: {detail}");
    }
    Ok(())
}

fn incomplete_checkout_submodule(
    root_dir: &Path,
    git_gate: Option<&GitGateEnvironment>,
) -> Result<Option<String>> {
    let checkouts = root_dir.join(".bender/git/checkouts");
    if !checkouts.is_dir() {
        return Ok(None);
    }
    for entry in fs::read_dir(&checkouts)
        .with_context(|| format!("Failed to read {}", checkouts.display()))?
    {
        let path = entry?.path();
        if !path.is_dir() || !path.join(".git").exists() {
            continue;
        }
        let mut command = Command::new("git");
        command
            .args(["submodule", "status", "--recursive"])
            .current_dir(&path);
        if let Some(git_gate) = git_gate {
            git_gate.apply(&mut command)?;
        }
        let submodules = command
            .output()
            .with_context(|| format!("Failed to inspect submodules in {}", path.display()))?;
        let package = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("<unknown>");
        if !submodules.status.success() {
            let detail = String::from_utf8_lossy(&submodules.stderr);
            return Ok(Some(format!("{package}: {}", detail.trim())));
        }
        if let Some(line) = submodules
            .stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .find(|line| line.first() != Some(&b' '))
        {
            return Ok(Some(format!(
                "{package}: {}",
                String::from_utf8_lossy(line)
            )));
        }
    }
    Ok(None)
}

fn cleanup_bendis_workspace_bender_dir(bendis_dir: &Path, full_cleanup: bool) -> Result<()> {
    if full_cleanup {
        // storage_saving_mode = 1: delete entire bendis_workspace/.bender/
        let bender_dir = bendis_dir.join(".bender");
        if bender_dir.exists() {
            fs::remove_dir_all(&bender_dir)
                .context("Failed to remove bendis_workspace/.bender/")?;
        }
    } else {
        // storage_saving_mode = 0: don't delete anything (keep cache)
        // Do nothing
    }

    Ok(())
}

fn verify_completion(root_dir: &Path) -> Result<()> {
    let mut missing = Vec::new();

    // Check required files
    if !root_dir.join("Bender.yml").exists() {
        missing.push("Bender.yml");
    }
    if !root_dir.join(".bender.yml").exists() {
        missing.push(".bender.yml");
    }
    if !root_dir.join("Bender.lock").exists() {
        missing.push("Bender.lock");
    }
    if !root_dir.join(".bender").exists() {
        missing.push(".bender/");
    }

    if !missing.is_empty() {
        bail!(
            "error: verification failed, missing: {}",
            missing.join(", ")
        );
    }

    Ok(())
}

fn cleanup_generated_conflict_copies(
    root_dir: &Path,
    bendis_dir: &Path,
    hard: bool,
) -> Result<ConflictCleanupResult> {
    let mut result = ConflictCleanupResult::default();
    for canonical in ["Bender.yml", ".bender.yml", "Bender.lock"] {
        result.removed += remove_numbered_file_copies(root_dir, canonical)?;
    }
    result.removed += remove_numbered_file_copies(bendis_dir, "Bender.lock")?;
    for canonical in ["Bender.yml", ".bender.yml"] {
        for path in numbered_file_copies(bendis_dir, canonical)? {
            let directory = bendis_dir
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("bendis_workspace");
            let file_name = path.file_name().and_then(|name| name.to_str()).unwrap();
            result.preserved.push(format!("{directory}/{file_name}"));
        }
    }
    if hard {
        let root = root_dir
            .canonicalize()
            .with_context(|| format!("Failed to resolve {}", root_dir.display()))?;
        let aegis = root
            .parent()
            .context("project root has no parent directory")?
            .join("aegisrtl");
        for canonical in ["Bender.yml", ".bender.yml", "Bender.lock"] {
            result.removed += remove_numbered_file_copies(&aegis, canonical)?;
        }
    }
    result.preserved.sort();
    Ok(result)
}

fn remove_numbered_file_copies(directory: &Path, canonical: &str) -> Result<usize> {
    let copies = numbered_file_copies(directory, canonical)?;
    for path in &copies {
        fs::remove_file(path)?;
    }
    Ok(copies.len())
}

fn numbered_file_copies(directory: &Path, canonical: &str) -> Result<Vec<std::path::PathBuf>> {
    if !directory.join(canonical).is_file() {
        return Ok(Vec::new());
    }

    let (stem, extension) = canonical
        .rsplit_once('.')
        .context("generated file name has no extension")?;
    let mut copies = Vec::new();
    for entry in fs::read_dir(directory)
        .with_context(|| format!("Failed to scan {}", directory.display()))?
    {
        let entry = entry?;
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        let Some(number) = file_name
            .strip_prefix(stem)
            .and_then(|suffix| suffix.strip_prefix(' '))
            .and_then(|suffix| suffix.strip_suffix(&format!(".{extension}")))
        else {
            continue;
        };
        let metadata = fs::symlink_metadata(entry.path())?;
        let mut digits = number.bytes();
        if digits
            .next()
            .is_some_and(|byte| byte.is_ascii_digit() && byte != b'0')
            && digits.all(|byte| byte.is_ascii_digit())
            && metadata.file_type().is_file()
        {
            copies.push(entry.path());
        }
    }
    copies.sort();
    Ok(copies)
}

#[cfg(test)]
mod tests {
    use super::{
        cleanup_generated_conflict_copies, hardening_completion_messages,
        restore_root_override_for_workspace_update, run_bender_checkout_in_root,
    };
    use crate::commands::hardening::{HardeningResult, HardeningStatus};
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn successful_update_removes_numbered_root_override_copy() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root: PathBuf =
            std::env::temp_dir().join(format!("bendis-conflict-root-override-{nonce}"));
        let workspace = root.join("bendis_workspace");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(root.join(".bender.yml"), "overrides: {}\n").unwrap();
        fs::write(root.join(".bender 2.yml"), "stale\n").unwrap();

        let result = cleanup_generated_conflict_copies(&root, &workspace, false).unwrap();

        assert_eq!(result.removed, 1);
        assert!(root.join(".bender.yml").is_file());
        assert!(!root.join(".bender 2.yml").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cleanup_removes_workspace_lock_copy_but_preserves_workspace_config_copy() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root: PathBuf = std::env::temp_dir().join(format!("bendis-conflict-workspace-{nonce}"));
        let workspace = root.join("bendis_workspace");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join("Bender.lock"), "packages: {}\n").unwrap();
        fs::write(workspace.join("Bender 2.lock"), "stale\n").unwrap();
        fs::write(workspace.join("Bender.yml"), "dependencies: {}\n").unwrap();
        fs::write(workspace.join("Bender 2.yml"), "possible user changes\n").unwrap();

        let result = cleanup_generated_conflict_copies(&root, &workspace, false).unwrap();

        assert_eq!(result.removed, 1);
        assert_eq!(result.preserved, vec!["bendis_workspace/Bender 2.yml"]);
        assert!(!workspace.join("Bender 2.lock").exists());
        assert!(workspace.join("Bender 2.yml").is_file());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn hard_cleanup_removes_numbered_aegis_generated_file_copy() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base: PathBuf = std::env::temp_dir().join(format!("bendis-conflict-hard-{nonce}"));
        let root = base.join("heris-soc");
        let workspace = root.join("bendis_workspace");
        let aegis = base.join("aegisrtl");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&aegis).unwrap();
        fs::write(aegis.join("Bender.lock"), "packages: {}\n").unwrap();
        fs::write(aegis.join("Bender 3.lock"), "stale\n").unwrap();

        let normal = cleanup_generated_conflict_copies(&root, &workspace, false).unwrap();
        assert_eq!(normal.removed, 0);
        assert!(aegis.join("Bender 3.lock").is_file());

        let hard = cleanup_generated_conflict_copies(&root, &workspace, true).unwrap();
        assert_eq!(hard.removed, 1);
        assert!(!aegis.join("Bender 3.lock").exists());
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_ignores_non_conflict_names_directories_and_symlinks() {
        use std::os::unix::fs::symlink;

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root: PathBuf = std::env::temp_dir().join(format!("bendis-conflict-ignore-{nonce}"));
        let workspace = root.join("bendis_workspace");
        fs::create_dir_all(root.join("Bender 4.yml")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::write(root.join("Bender.yml"), "dependencies: {}\n").unwrap();
        fs::write(root.join("Bender 02.yml"), "keep\n").unwrap();
        fs::write(root.join("Bender copy.yml"), "keep\n").unwrap();
        symlink(root.join("Bender.yml"), root.join("Bender 5.yml")).unwrap();

        let result = cleanup_generated_conflict_copies(&root, &workspace, false).unwrap();

        assert_eq!(result.removed, 0);
        assert!(root.join("Bender 02.yml").is_file());
        assert!(root.join("Bender copy.yml").is_file());
        assert!(root.join("Bender 4.yml").is_dir());
        assert!(fs::symlink_metadata(root.join("Bender 5.yml"))
            .unwrap()
            .file_type()
            .is_symlink());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn workspace_update_restores_root_override_before_running_bender() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root: PathBuf = std::env::temp_dir().join(format!("bendis-restore-{nonce}"));
        let workspace = root.join("bendis_workspace");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            root.join(".bender.yml"),
            "overrides:\n  core: { path: '../aegisrtl/core' }\n",
        )
        .unwrap();
        fs::write(
            workspace.join(".bender.yml"),
            "overrides:\n  core: { git: 'ssh://ihep/core.git', rev: abc }\n",
        )
        .unwrap();

        restore_root_override_for_workspace_update(&workspace, &root).unwrap();

        assert_eq!(
            fs::read_to_string(root.join(".bender.yml")).unwrap(),
            fs::read_to_string(workspace.join(".bender.yml")).unwrap()
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn root_checkout_uses_local_cache_without_removing_it() {
        use std::os::unix::fs::PermissionsExt;

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("bendis-root-checkout-{nonce}"));
        let bin = root.join("fake-bender");
        let log = root.join("calls.log");
        fs::create_dir_all(root.join(".bender/git/db/core")).unwrap();
        fs::write(root.join(".bender/git/db/core/marker"), "keep\n").unwrap();
        fs::write(
            &bin,
            format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n", log.display()),
        )
        .unwrap();
        let mut permissions = fs::metadata(&bin).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&bin, permissions).unwrap();

        run_bender_checkout_in_root(&root, &bin).unwrap();

        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            "--local --git-submodules false checkout\n"
        );
        assert!(root.join(".bender/git/db/core/marker").is_file());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn root_checkout_retries_once_with_remote_access() {
        use std::os::unix::fs::PermissionsExt;

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("bendis-root-retry-{nonce}"));
        let bin = root.join("fake-bender");
        let log = root.join("calls.log");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            &bin,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n[ \"$1\" != \"--local\" ]\n",
                log.display()
            ),
        )
        .unwrap();
        let mut permissions = fs::metadata(&bin).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&bin, permissions).unwrap();

        run_bender_checkout_in_root(&root, &bin).unwrap();

        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            "--local --git-submodules false checkout\ncheckout\n"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn root_checkout_removes_incomplete_candidate_before_remote_retry() {
        use std::os::unix::fs::PermissionsExt;

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("bendis-root-incomplete-{nonce}"));
        let bin = root.join("fake-bender");
        let log = root.join("calls.log");
        fs::create_dir_all(root.join(".bender/git/db/core")).unwrap();
        fs::write(root.join(".bender/git/db/core/marker"), "keep\n").unwrap();
        fs::write(
            &bin,
            format!(
                "#!/bin/sh\n\
                 set -eu\n\
                 printf '%s\\n' \"$*\" >> '{}'\n\
                 if [ \"$1\" = \"--local\" ]; then\n\
                   mkdir -p .bender/git/checkouts/core/.git\n\
                   exit 0\n\
                 fi\n\
                 [ ! -e .bender/git/checkouts/core ]\n\
                 mkdir -p .bender/git/checkouts\n",
                log.display()
            ),
        )
        .unwrap();
        let mut permissions = fs::metadata(&bin).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&bin, permissions).unwrap();

        run_bender_checkout_in_root(&root, &bin).unwrap();

        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            "--local --git-submodules false checkout\ncheckout\n"
        );
        assert!(root.join(".bender/git/db/core/marker").is_file());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn skipped_hardening_reports_unmodified_local_rtl_activation() {
        let result = HardeningResult {
            status: HardeningStatus::Skipped,
            changed_files: Vec::new(),
        };

        assert_eq!(
            hardening_completion_messages(&result),
            vec![
                "Hardening skipped: aegisrtl/scripts/harden.sh was not found".to_string(),
                "Local RTL dependencies activated without hardening".to_string(),
            ]
        );
    }
}
