use anyhow::{bail, Context, Result};
use colored::Colorize;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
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
const MANAGED_IGNORE_BEGIN: &str = "# BEGIN BENDIS MANAGED INPUTS";
const MANAGED_IGNORE_END: &str = "# END BENDIS MANAGED INPUTS";
const TRANSACTION_COMMIT_MARKER: &str = "transaction-committed";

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

    fn accept_commit(&mut self) {
        self.committed = true;
    }

    fn cleanup_committed(&self) -> Result<()> {
        if self.journal_path.exists() {
            fs::remove_file(&self.journal_path).context("Failed to commit transaction journal")?;
        }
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

struct ProjectInputSnapshot {
    digests: Vec<(String, [u8; 32])>,
}

impl ProjectInputSnapshot {
    fn capture(root: &Path, inputs: &[LocalInput]) -> Result<Self> {
        let digests = inputs
            .iter()
            .map(|input| {
                digest_project_input(root, input).map(|digest| (input.path.clone(), digest))
            })
            .collect::<Result<_>>()?;
        Ok(Self { digests })
    }

    fn changed_path(&self, root: &Path, inputs: &[LocalInput]) -> Result<Option<String>> {
        for ((path, expected), input) in self.digests.iter().zip(inputs) {
            if path != &input.path {
                return Ok(Some(input.path.clone()));
            }
            match digest_project_input(root, input) {
                Ok(actual) if actual == *expected => {}
                Ok(_) | Err(_) => return Ok(Some(path.clone())),
            }
        }
        if self.digests.len() != inputs.len() {
            return Ok(Some("Project-Local Input Set".to_string()));
        }
        Ok(None)
    }
}

struct ActivatedMirror {
    path: String,
    had_previous: bool,
}

#[derive(Serialize, Deserialize)]
struct MirrorJournal {
    staging: String,
    backup: String,
    entries: Vec<MirrorJournalEntry>,
}

#[derive(Clone, Serialize, Deserialize)]
struct MirrorJournalEntry {
    path: String,
    had_previous: bool,
    activate_new: bool,
}

#[derive(Deserialize)]
struct CompletionLock {
    packages: serde_yaml::Mapping,
}

struct OwnedMirror {
    path: String,
    directory: bool,
}

struct WorkspaceIgnorePlan {
    updated: String,
    stale: Vec<OwnedMirror>,
    unknown: Vec<String>,
    migration_warnings: Vec<String>,
}

struct WorkspaceMirrorTransaction {
    workspace: PathBuf,
    staging: PathBuf,
    backup: PathBuf,
    journal: PathBuf,
    activated: Vec<ActivatedMirror>,
    committed: bool,
}

impl WorkspaceMirrorTransaction {
    fn stage(
        root: &Path,
        workspace: &Path,
        inputs: &[LocalInput],
        snapshot: &ProjectInputSnapshot,
    ) -> Result<Self> {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("system clock is before the Unix epoch")?
            .as_nanos();
        let state_dir = workspace.join(".bendis");
        let staging = state_dir.join(format!("mirror-stage-{}-{nonce}", std::process::id()));
        let backup = state_dir.join(format!("mirror-backup-{}-{nonce}", std::process::id()));
        fs::create_dir(&staging).context("Failed to create Workspace Input Mirror staging")?;

        let result = (|| {
            for input in inputs {
                copy_project_local_input(root, &staging, input)?;
            }
            if let Some(path) = snapshot.changed_path(&staging, inputs)? {
                bail!("staged Workspace Input Mirror does not match project-local input: {path}");
            }
            Ok(())
        })();
        if let Err(error) = result {
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }

        Ok(Self {
            workspace: workspace.to_path_buf(),
            staging,
            backup,
            journal: state_dir.join("mirror-transaction.json"),
            activated: Vec::new(),
            committed: false,
        })
    }

    fn activate(&mut self, inputs: &[LocalInput], stale: &[OwnedMirror]) -> Result<()> {
        let mut entries = Vec::with_capacity(inputs.len() + stale.len());
        for input in inputs {
            entries.push(MirrorJournalEntry {
                path: input.path.clone(),
                had_previous: path_exists_without_following(&self.workspace.join(&input.path))?,
                activate_new: true,
            });
        }
        for owned in stale {
            entries.push(MirrorJournalEntry {
                path: owned.path.clone(),
                had_previous: path_exists_without_following(&self.workspace.join(&owned.path))?,
                activate_new: false,
            });
        }
        write_mirror_journal(
            &self.journal,
            &MirrorJournal {
                staging: generated_state_name(&self.staging)?,
                backup: generated_state_name(&self.backup)?,
                entries: entries.clone(),
            },
        )?;
        fs::create_dir(&self.backup).context("Failed to create Workspace Input Mirror backup")?;
        for entry in entries {
            let destination = self.workspace.join(&entry.path);
            let backup = self.backup.join(&entry.path);
            if entry.had_previous {
                fs::rename(&destination, &backup).with_context(|| {
                    format!("Failed to activate Workspace Input Mirror {}", entry.path)
                })?;
            }
            if entry.activate_new {
                if let Err(error) = fs::rename(self.staging.join(&entry.path), &destination) {
                    if entry.had_previous {
                        let _ = fs::rename(&backup, &destination);
                    }
                    let rollback_error = self.rollback().err();
                    let mut error = anyhow::Error::new(error).context(format!(
                        "Failed to activate Workspace Input Mirror {}",
                        entry.path
                    ));
                    if let Some(rollback_error) = rollback_error {
                        error = error.context(format!(
                            "failed to restore previous Workspace Input Mirror: {rollback_error:#}"
                        ));
                    }
                    return Err(error);
                }
            }
            if entry.had_previous || entry.activate_new {
                self.activated.push(ActivatedMirror {
                    path: entry.path,
                    had_previous: entry.had_previous,
                });
            }
        }
        Ok(())
    }

    fn rollback(&mut self) -> Result<()> {
        let mut rollback_error = None;
        for activated in self.activated.drain(..).rev() {
            let destination = self.workspace.join(&activated.path);
            if let Err(error) = remove_path_without_following(&destination) {
                rollback_error.get_or_insert(error);
                continue;
            }
            if activated.had_previous {
                if let Err(error) = fs::rename(self.backup.join(&activated.path), &destination) {
                    rollback_error.get_or_insert_with(|| {
                        anyhow::Error::new(error).context(format!(
                            "Failed to restore Workspace Input Mirror {}",
                            activated.path
                        ))
                    });
                }
            }
        }
        match rollback_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn accept_commit(&mut self) {
        self.committed = true;
    }

    fn cleanup_committed(&self) -> Result<()> {
        if self.journal.exists() {
            fs::remove_file(&self.journal)
                .context("Failed to commit Workspace Input Mirror journal")?;
        }
        if self.backup.exists() {
            fs::remove_dir_all(&self.backup)
                .context("Failed to remove committed Workspace Input Mirror backup")?;
        }
        if self.staging.exists() {
            fs::remove_dir_all(&self.staging)
                .context("Failed to remove committed Workspace Input Mirror staging")?;
        }
        Ok(())
    }
}

impl Drop for WorkspaceMirrorTransaction {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.rollback();
        }
        let _ = fs::remove_file(&self.journal);
        let _ = fs::remove_dir_all(&self.staging);
        let _ = fs::remove_dir_all(&self.backup);
    }
}

fn generated_state_name(path: &Path) -> Result<String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
        .context("generated Workspace Input Mirror state name is not valid UTF-8")
}

fn write_mirror_journal(path: &Path, journal: &MirrorJournal) -> Result<()> {
    let temporary = path.with_extension("json.tmp");
    if path_exists_without_following(&temporary)? {
        let metadata = fs::symlink_metadata(&temporary)?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            bail!(
                "workspace-owned path is not an ordinary file: {}",
                temporary.display()
            );
        }
        fs::remove_file(&temporary)
            .with_context(|| format!("Failed to remove stale {}", temporary.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(journal)
        .context("Failed to serialize Workspace Input Mirror journal")?;
    fs::write(&temporary, bytes).context("Failed to stage Workspace Input Mirror journal")?;
    fs::rename(&temporary, path).context("Failed to activate Workspace Input Mirror journal")?;
    Ok(())
}

fn activate_transaction_commit_marker(workspace: &Path) -> Result<()> {
    let state_dir = workspace.join(".bendis");
    let marker = state_dir.join(TRANSACTION_COMMIT_MARKER);
    let temporary = state_dir.join(format!("{TRANSACTION_COMMIT_MARKER}.tmp"));
    remove_owned_state_file(&temporary, "transaction commit marker staging")?;
    fs::write(&temporary, b"committed\n")
        .context("Failed to stage Bendis transaction commit marker")?;
    fs::rename(&temporary, &marker).context("Failed to commit Bendis transaction")?;
    Ok(())
}

fn finish_committed_transaction(workspace: &Path) -> Result<bool> {
    let state_dir = workspace.join(".bendis");
    let marker = state_dir.join(TRANSACTION_COMMIT_MARKER);
    if !path_exists_without_following(&marker)? {
        return Ok(false);
    }
    validate_owned_state_file(&marker, "transaction commit marker")?;

    for (name, label) in [
        ("transaction.json", "transaction journal"),
        ("transaction.json.tmp", "transaction journal staging"),
        ("mirror-transaction.json", "Workspace Input Mirror journal"),
        (
            "mirror-transaction.json.tmp",
            "Workspace Input Mirror journal staging",
        ),
    ] {
        remove_owned_state_file(&state_dir.join(name), label)?;
    }
    remove_owned_state_directory(
        &state_dir.join("transaction-backups"),
        "transaction backups",
    )?;
    cleanup_stale_mirror_state(&state_dir)?;
    fs::remove_file(&marker).context("Failed to finish committed Bendis transaction")?;
    Ok(true)
}

fn cleanup_transaction_commit_marker_staging(workspace: &Path) -> Result<bool> {
    let path = workspace
        .join(".bendis")
        .join(format!("{TRANSACTION_COMMIT_MARKER}.tmp"));
    if !path_exists_without_following(&path)? {
        return Ok(false);
    }
    remove_owned_state_file(&path, "transaction commit marker staging")?;
    Ok(true)
}

fn validate_owned_state_file(path: &Path, label: &str) -> Result<()> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("Failed to inspect {label}: {}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        bail!(
            "workspace-owned {label} is not an ordinary file: {}",
            path.display()
        );
    }
    Ok(())
}

fn remove_owned_state_file(path: &Path, label: &str) -> Result<()> {
    if !path_exists_without_following(path)? {
        return Ok(());
    }
    validate_owned_state_file(path, label)?;
    fs::remove_file(path).with_context(|| format!("Failed to remove {label}: {}", path.display()))
}

fn remove_owned_state_directory(path: &Path, label: &str) -> Result<()> {
    if !path_exists_without_following(path)? {
        return Ok(());
    }
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("Failed to inspect {label}: {}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        bail!(
            "workspace-owned {label} is not a real directory: {}",
            path.display()
        );
    }
    fs::remove_dir_all(path)
        .with_context(|| format!("Failed to remove {label}: {}", path.display()))
}

fn recover_interrupted_mirror_transaction(workspace: &Path) -> Result<bool> {
    let state_dir = workspace.join(".bendis");
    let journal_path = state_dir.join("mirror-transaction.json");
    let mut recovered = false;
    if path_exists_without_following(&journal_path)? {
        let metadata = fs::symlink_metadata(&journal_path)?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            bail!(
                "workspace-owned path is not an ordinary file: bendis_workspace/.bendis/mirror-transaction.json"
            );
        }
        let journal: MirrorJournal = serde_json::from_slice(
            &fs::read(&journal_path)
                .context("Failed to read interrupted Workspace Input Mirror journal")?,
        )
        .context("Failed to parse interrupted Workspace Input Mirror journal")?;
        validate_generated_state_component(&journal.staging, "mirror-stage-")?;
        validate_generated_state_component(&journal.backup, "mirror-backup-")?;
        let staging = state_dir.join(&journal.staging);
        let backup = state_dir.join(&journal.backup);
        validate_generated_state_directory(&staging)?;
        validate_generated_state_directory(&backup)?;

        for entry in &journal.entries {
            validate_mirror_entry_name(&entry.path)?;
            let destination = workspace.join(&entry.path);
            let staged = staging.join(&entry.path);
            let previous = backup.join(&entry.path);
            if path_exists_without_following(&previous)? {
                reject_symlink_path(&previous)?;
                reject_symlink_path(&destination)?;
                remove_path_without_following(&destination)?;
                fs::rename(&previous, &destination).with_context(|| {
                    format!("Failed to recover Workspace Input Mirror {}", entry.path)
                })?;
            } else if entry.activate_new
                && !entry.had_previous
                && !path_exists_without_following(&staged)?
            {
                reject_symlink_path(&destination)?;
                remove_path_without_following(&destination)?;
            }
        }
        fs::remove_file(&journal_path)
            .context("Failed to finish Workspace Input Mirror recovery")?;
        remove_generated_state_directory(&staging)?;
        remove_generated_state_directory(&backup)?;
        recovered = true;
    }

    recovered |= cleanup_stale_mirror_state(&state_dir)? > 0;
    Ok(recovered)
}

fn cleanup_stale_mirror_state(state_dir: &Path) -> Result<usize> {
    if !state_dir.is_dir() {
        return Ok(0);
    }
    let mut removed = 0;
    for entry in fs::read_dir(state_dir)
        .with_context(|| format!("Failed to scan {}", state_dir.display()))?
    {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if ["mirror-stage-", "mirror-backup-"]
            .iter()
            .any(|prefix| is_generated_state_component(name, prefix))
        {
            remove_generated_state_directory(&entry.path())?;
            removed += 1;
        } else if name == "mirror-transaction.json.tmp" {
            reject_symlink_path(&entry.path())?;
            if !entry.file_type()?.is_file() {
                bail!(
                    "workspace-owned path is not an ordinary file: {}",
                    entry.path().display()
                );
            }
            fs::remove_file(entry.path())
                .context("Failed to remove stale mirror journal staging")?;
            removed += 1;
        }
    }
    Ok(removed)
}

fn validate_generated_state_component(name: &str, prefix: &str) -> Result<()> {
    if !is_generated_state_component(name, prefix) {
        bail!("invalid Workspace Input Mirror state name: {name}");
    }
    Ok(())
}

fn is_generated_state_component(name: &str, prefix: &str) -> bool {
    let Some(identifier) = name.strip_prefix(prefix) else {
        return false;
    };
    let mut components = identifier.split('-');
    matches!(
        (components.next(), components.next(), components.next()),
        (Some(pid), Some(nonce), None)
            if !pid.is_empty()
                && pid.bytes().all(|byte| byte.is_ascii_digit())
                && !nonce.is_empty()
                && nonce.bytes().all(|byte| byte.is_ascii_digit())
    )
}

fn validate_generated_state_directory(path: &Path) -> Result<()> {
    if !path_exists_without_following(path)? {
        return Ok(());
    }
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        bail!(
            "workspace-owned state path is not a real directory: {}",
            path.display()
        );
    }
    Ok(())
}

fn remove_generated_state_directory(path: &Path) -> Result<()> {
    validate_generated_state_directory(path)?;
    if path_exists_without_following(path)? {
        fs::remove_dir_all(path)
            .with_context(|| format!("Failed to remove interrupted state {}", path.display()))?;
    }
    Ok(())
}

fn validate_mirror_entry_name(path: &str) -> Result<()> {
    let mut components = Path::new(path).components();
    if !matches!(components.next(), Some(std::path::Component::Normal(_)))
        || components.next().is_some()
    {
        bail!("invalid Workspace Input Mirror journal entry: {path}");
    }
    Ok(())
}

fn reject_symlink_path(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            bail!("workspace-owned path is a symlink: {}", path.display())
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error)
            .with_context(|| format!("Failed to inspect workspace-owned path {}", path.display())),
    }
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
        let candidate_overrides = candidate_workspace.join(".bender.yml");
        if !candidate_overrides.is_file() {
            fs::write(&candidate_overrides, "")
                .context("Failed to create disposable candidate workspace .bender.yml")?;
        }
        fs::copy(&candidate_overrides, candidate_root.join(".bender.yml"))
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
    if hard {
        let current = std::env::current_dir().context("Failed to resolve the project root")?;
        if current.file_name().and_then(|name| name.to_str()) != Some("heris-soc") {
            bail!("bendis update --hard is supported only in heris-soc");
        }
    }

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
            "bendis_workspace directory not found\nrun `bendis init` first to initialize the project"
        );
    }
    let project_local_inputs = local_inputs::recognize(&root_dir)?;
    let project_input_snapshot = ProjectInputSnapshot::capture(&root_dir, &project_local_inputs)?;
    validate_workspace_write_targets(&bendis_dir, &project_local_inputs)?;
    let workspace_ignore_plan = plan_workspace_gitignore(&bendis_dir, &project_local_inputs)?;
    for stale in &workspace_ignore_plan.stale {
        validate_workspace_write_target(&bendis_dir, &stale.path, stale.directory)?;
    }
    println!(
        "Project-local inputs: {}",
        project_local_input_summary(&project_local_inputs)
    );
    let _project_lock = ProjectUpdateLock::acquire(&bendis_dir)?;
    if finish_committed_transaction(&bendis_dir)? {
        println!("Completed cleanup from a previous update");
    }
    if TrackedConfigurationTransaction::recover(&root_dir, &bendis_dir)? {
        println!("Recovered files from an interrupted update");
    }
    if recover_interrupted_mirror_transaction(&bendis_dir)? {
        println!("Recovered local input files from an interrupted update");
    }
    if cleanup_transaction_commit_marker_staging(&bendis_dir)? {
        println!("Removed incomplete update state");
    }
    let removed_candidates = cleanup_stale_candidates(&bendis_dir)?;
    if removed_candidates == 1 {
        println!("Removed 1 incomplete update workspace");
    } else if removed_candidates > 1 {
        println!("Removed {removed_candidates} incomplete update workspaces");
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
    let mut mirror_transaction = WorkspaceMirrorTransaction::stage(
        &root_dir,
        &bendis_dir,
        &project_local_inputs,
        &project_input_snapshot,
    )?;

    // Step 1: Stage project-local inputs and create a disposable candidate.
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
    if let Some(path) = project_input_snapshot.changed_path(&root_dir, &project_local_inputs)? {
        bail!("project-local input changed during update: {path}");
    }

    // Step 5: Activate the complete candidate under the recovery journal.
    println!("  Syncing project-local inputs to bendis_workspace/...");
    mirror_transaction.activate(&project_local_inputs, &workspace_ignore_plan.stale)?;
    for name in ["Bender.yml", ".bender.yml", "Bender.lock"] {
        activate_file_atomically(&candidate.root.join(name), &root_dir.join(name))
            .with_context(|| format!("Failed to activate {name}"))?;
    }
    activate_file_atomically(
        &candidate.workspace.join("Bender.lock"),
        &bendis_dir.join("Bender.lock"),
    )
    .context("Failed to activate bendis_workspace/Bender.lock")?;
    git_gate.commit_policy_transition()?;

    println!("  Updating bendis_workspace/.gitignore...");
    activate_workspace_gitignore_plan(&bendis_dir, &workspace_ignore_plan)?;
    for warning in &workspace_ignore_plan.migration_warnings {
        eprintln!("{warning}");
    }
    for entry in &workspace_ignore_plan.unknown {
        eprintln!("Preserved unknown workspace entry: {entry}");
    }

    // The candidate proved remote materialization; activate the root checkout locally.
    run_bender_checkout_in_root_with_gate(&root_dir, Path::new("bender"), Some(&git_gate), false)?;
    println!("  Cleaning up cache...");
    cleanup_bendis_workspace_bender_dir(&bendis_dir, cfg.storage_saving_mode == 1)?;
    verify_completion(&root_dir)?;
    activate_transaction_commit_marker(&bendis_dir)?;
    transaction.accept_commit();
    mirror_transaction.accept_commit();
    transaction.cleanup_committed()?;
    mirror_transaction.cleanup_committed()?;
    fs::remove_file(bendis_dir.join(".bendis").join(TRANSACTION_COMMIT_MARKER))
        .context("Failed to finish committed Bendis transaction")?;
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

fn validate_workspace_write_targets(workspace: &Path, inputs: &[LocalInput]) -> Result<()> {
    for (name, expect_directory) in [
        ("Bender.yml", false),
        (".bender.yml", false),
        ("Bender.lock", false),
        (".gitignore", false),
        ("source-policy.toml", false),
        (".bender", true),
        (".bendis", true),
    ] {
        validate_workspace_write_target(workspace, name, expect_directory)?;
    }
    for input in inputs {
        validate_workspace_write_target(
            workspace,
            &input.path,
            matches!(input.kind, LocalInputKind::Directory),
        )?;
    }
    Ok(())
}

fn validate_workspace_write_target(
    workspace: &Path,
    relative: &str,
    expect_directory: bool,
) -> Result<()> {
    let path = workspace.join(relative);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Failed to inspect workspace-owned path {relative}"));
        }
    };
    if metadata.file_type().is_symlink() {
        bail!("workspace-owned path is a symlink: bendis_workspace/{relative}");
    }
    if expect_directory && !metadata.is_dir() {
        bail!("workspace-owned path must be a directory: bendis_workspace/{relative}");
    }
    if !expect_directory && !metadata.is_file() {
        bail!("workspace-owned path must be a file: bendis_workspace/{relative}");
    }
    Ok(())
}

fn plan_workspace_gitignore(
    workspace: &Path,
    inputs: &[LocalInput],
) -> Result<WorkspaceIgnorePlan> {
    let path = workspace.join(".gitignore");
    let existing = match fs::read_to_string(&path) {
        Ok(existing) => existing,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).context("Failed to read bendis_workspace/.gitignore"),
    };
    let managed = render_managed_ignore_block(inputs);
    let lines: Vec<_> = existing.split_inclusive('\n').collect();
    let begin: Vec<_> = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| marker_line(line, MANAGED_IGNORE_BEGIN).then_some(index))
        .collect();
    let end: Vec<_> = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| marker_line(line, MANAGED_IGNORE_END).then_some(index))
        .collect();

    let (updated, previous_owned, migration_warnings) = match (begin.as_slice(), end.as_slice()) {
        ([], []) => {
            let (mut updated, previous_owned, warnings) =
                migrate_legacy_workspace_ignore(&existing, inputs)?;
            if !updated.is_empty() {
                if !updated.ends_with('\n') {
                    updated.push('\n');
                }
                if !updated.ends_with("\n\n") {
                    updated.push('\n');
                }
            }
            updated.push_str(&managed);
            (updated, previous_owned, warnings)
        }
        ([begin], [end]) if begin < end => {
            let previous_owned = parse_owned_mirrors(&lines[begin + 1..*end])?;
            let start = lines[..*begin].iter().map(|line| line.len()).sum::<usize>();
            let finish = lines[..=*end].iter().map(|line| line.len()).sum::<usize>();
            let mut updated = String::with_capacity(existing.len() + managed.len());
            updated.push_str(&existing[..start]);
            updated.push_str(&managed);
            updated.push_str(&existing[finish..]);
            (updated, previous_owned, Vec::new())
        }
        _ => bail!(
            "malformed Bendis managed block in bendis_workspace/.gitignore; expected exactly one ordered begin/end pair"
        ),
    };

    let current: BTreeSet<_> = inputs.iter().map(|input| input.path.as_str()).collect();
    let stale: Vec<_> = previous_owned
        .iter()
        .filter(|owned| !current.contains(owned.path.as_str()))
        .map(|owned| OwnedMirror {
            path: owned.path.clone(),
            directory: owned.directory,
        })
        .collect();
    let mut known: BTreeSet<String> = [
        "Bender.yml",
        ".bender.yml",
        "Bender.lock",
        ".gitignore",
        "source-policy.toml",
        "bendis_workspace",
        ".git",
        ".bender",
        ".bendis",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    known.extend(inputs.iter().map(|input| input.path.clone()));
    known.extend(previous_owned.iter().map(|owned| owned.path.clone()));
    let mut unknown = Vec::new();
    for entry in fs::read_dir(workspace)
        .with_context(|| format!("Failed to scan {}", workspace.display()))?
    {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_str().with_context(|| {
            format!(
                "Workspace entry is not valid UTF-8: {}",
                entry.path().display()
            )
        })?;
        if known.contains(name) {
            continue;
        }
        let suffix = if entry.file_type()?.is_dir() { "/" } else { "" };
        unknown.push(format!("{name}{suffix}"));
    }
    unknown.sort();

    Ok(WorkspaceIgnorePlan {
        updated,
        stale,
        unknown,
        migration_warnings,
    })
}

fn migrate_legacy_workspace_ignore(
    existing: &str,
    inputs: &[LocalInput],
) -> Result<(String, Vec<OwnedMirror>, Vec<String>)> {
    const LEGACY_HEADER: &str = "# Auto-managed by bendis";
    const LEGACY_WARNING: &str =
        "# WARNING: Do not remove the entries below, they are required for proper git tracking";
    const LEGACY_USER_NOTE: &str = "# You can add your own entries after this section";
    if !existing.lines().any(|line| line.trim() == LEGACY_HEADER) {
        return Ok((existing.to_string(), Vec::new(), Vec::new()));
    }

    let mut owned_patterns: Vec<(String, bool)> =
        vec![("hw/".to_string(), true), ("target/".to_string(), true)];
    owned_patterns.extend(inputs.iter().map(|input| {
        (
            format!(
                "{}{}",
                input.path,
                if matches!(input.kind, LocalInputKind::Directory) {
                    "/"
                } else {
                    ""
                }
            ),
            matches!(input.kind, LocalInputKind::Directory),
        )
    }));

    let mut preserved = Vec::new();
    let mut previous_owned = Vec::new();
    let mut warnings = Vec::new();
    for line in existing.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || matches!(trimmed, LEGACY_HEADER | LEGACY_WARNING | LEGACY_USER_NOTE)
            || matches!(trimmed, ".bender/" | ".bendis/")
        {
            continue;
        }
        if let Some((pattern, directory)) = owned_patterns
            .iter()
            .find(|(pattern, _)| pattern == trimmed)
        {
            previous_owned.push(OwnedMirror {
                path: pattern.trim_end_matches('/').to_string(),
                directory: *directory,
            });
            continue;
        }
        preserved.push(line.to_string());
        if !trimmed.starts_with('#') {
            warnings.push(format!(
                "Preserved ambiguous legacy .gitignore rule: {trimmed}"
            ));
        }
    }
    previous_owned.sort_by(|left, right| left.path.cmp(&right.path));
    previous_owned.dedup_by(|left, right| left.path == right.path);
    let mut migrated = preserved.join("\n");
    if !migrated.is_empty() {
        migrated.push('\n');
    }
    Ok((migrated, previous_owned, warnings))
}

fn activate_workspace_gitignore_plan(workspace: &Path, plan: &WorkspaceIgnorePlan) -> Result<()> {
    let path = workspace.join(".gitignore");
    activate_bytes_atomically(&path, plan.updated.as_bytes())
        .context("Failed to update bendis_workspace/.gitignore")
}

fn parse_owned_mirrors(lines: &[&str]) -> Result<Vec<OwnedMirror>> {
    let mut owned = Vec::new();
    for line in lines {
        let line = line.trim_end_matches(['\r', '\n']);
        if matches!(line, "/.bender/" | "/.bendis/") {
            continue;
        }
        let Some(pattern) = line.strip_prefix('/') else {
            bail!("invalid entry in Bendis managed .gitignore block: {line}");
        };
        let directory = pattern.ends_with('/');
        let pattern = pattern.strip_suffix('/').unwrap_or(pattern);
        let path = unescape_gitignore_component(pattern)?;
        validate_mirror_entry_name(&path)?;
        owned.push(OwnedMirror { path, directory });
    }
    owned.sort_by(|left, right| left.path.cmp(&right.path));
    if owned.windows(2).any(|pair| pair[0].path == pair[1].path) {
        bail!("duplicate entry in Bendis managed .gitignore block");
    }
    Ok(owned)
}

fn unescape_gitignore_component(pattern: &str) -> Result<String> {
    let mut result = String::with_capacity(pattern.len());
    let mut characters = pattern.chars();
    while let Some(character) = characters.next() {
        if character == '\\' {
            let escaped = characters
                .next()
                .context("trailing escape in Bendis managed .gitignore entry")?;
            result.push(escaped);
        } else {
            result.push(character);
        }
    }
    Ok(result)
}

fn marker_line(line: &str, marker: &str) -> bool {
    line.trim_end_matches(['\r', '\n']) == marker
}

fn render_managed_ignore_block(inputs: &[LocalInput]) -> String {
    let mut block = String::new();
    block.push_str(MANAGED_IGNORE_BEGIN);
    block.push('\n');
    block.push_str("/.bender/\n/.bendis/\n");
    for input in inputs {
        block.push('/');
        block.push_str(&escape_gitignore_component(&input.path));
        if matches!(input.kind, LocalInputKind::Directory) {
            block.push('/');
        }
        block.push('\n');
    }
    block.push_str(MANAGED_IGNORE_END);
    block.push('\n');
    block
}

fn escape_gitignore_component(path: &str) -> String {
    let mut escaped = String::with_capacity(path.len());
    for character in path.chars() {
        if matches!(character, '\\' | '*' | '?' | '[' | ']' | '!' | '#') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

fn activate_bytes_atomically(destination: &Path, bytes: &[u8]) -> Result<()> {
    let parent = destination
        .parent()
        .context("atomic activation destination has no parent directory")?;
    let name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .context("atomic activation destination is not valid UTF-8")?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before the Unix epoch")?
        .as_nanos();
    let temporary = parent.join(format!(
        ".bendis-activate-{name}-{}-{nonce}",
        std::process::id()
    ));
    let result = (|| {
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .with_context(|| format!("Failed to stage {}", destination.display()))?;
        std::io::Write::write_all(&mut output, bytes)
            .with_context(|| format!("Failed to stage {}", destination.display()))?;
        output
            .sync_all()
            .with_context(|| format!("Failed to sync staged file {}", temporary.display()))?;
        fs::rename(&temporary, destination)
            .with_context(|| format!("Failed to activate {}", destination.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn digest_project_input(root: &Path, input: &LocalInput) -> Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    hash_mirrored_path(&mut hasher, &root.join(&input.path), Path::new(&input.path))?;
    Ok(hasher.finalize().into())
}

fn hash_mirrored_path(hasher: &mut Sha256, path: &Path, relative: &Path) -> Result<()> {
    let metadata = fs::metadata(path)
        .with_context(|| format!("Failed to inspect project-local input {}", path.display()))?;
    let relative = relative
        .to_str()
        .with_context(|| {
            format!(
                "Project-local input path is not valid UTF-8: {}",
                path.display()
            )
        })?
        .replace('\\', "/");
    hasher.update(relative.as_bytes());
    hasher.update([0]);
    hasher.update(copied_permission_bits(&metadata).to_le_bytes());

    if metadata.is_file() {
        hasher.update(b"file\0");
        let mut file = File::open(path)
            .with_context(|| format!("Failed to read project-local input {}", path.display()))?;
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            let read = file.read(&mut buffer).with_context(|| {
                format!("Failed to read project-local input {}", path.display())
            })?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        return Ok(());
    }
    if !metadata.is_dir() {
        bail!("Unsupported project-local input type: {}", path.display());
    }

    hasher.update(b"directory\0");
    let mut entries = fs::read_dir(path)
        .with_context(|| format!("Failed to read project-local input {}", path.display()))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name();
        let name = name.to_str().with_context(|| {
            format!(
                "Project-local input path is not valid UTF-8: {}",
                entry.path().display()
            )
        })?;
        if is_excluded_metadata_name(name) {
            continue;
        }
        hash_mirrored_path(
            hasher,
            &entry.path(),
            &relative_path(relative.as_str(), name),
        )?;
    }
    Ok(())
}

fn relative_path(parent: &str, name: &str) -> PathBuf {
    PathBuf::from(format!("{parent}/{name}"))
}

fn is_excluded_metadata_name(name: &str) -> bool {
    [".git", ".bender", ".bendis"]
        .iter()
        .any(|excluded| name.eq_ignore_ascii_case(excluded))
}

#[cfg(unix)]
fn copied_permission_bits(metadata: &fs::Metadata) -> u32 {
    metadata.permissions().mode() & 0o777
}

#[cfg(not(unix))]
fn copied_permission_bits(metadata: &fs::Metadata) -> u32 {
    u32::from(metadata.permissions().readonly())
}

fn path_exists_without_following(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error)
            .with_context(|| format!("Failed to inspect workspace path {}", path.display())),
    }
}

fn remove_path_without_following(path: &Path) -> Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("Failed to inspect workspace path {}", path.display()));
        }
    };
    if metadata.file_type().is_dir() {
        fs::remove_dir_all(path)
            .with_context(|| format!("Failed to remove workspace path {}", path.display()))
    } else {
        fs::remove_file(path)
            .with_context(|| format!("Failed to remove workspace path {}", path.display()))
    }
}

fn activate_file_atomically(source: &Path, destination: &Path) -> Result<()> {
    let parent = destination
        .parent()
        .context("top-level activation destination has no parent directory")?;
    let name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .context("top-level activation destination is not valid UTF-8")?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before the Unix epoch")?
        .as_nanos();
    let temporary = parent.join(format!(
        ".bendis-activate-{name}-{}-{nonce}",
        std::process::id()
    ));
    let result = (|| {
        let mut input = File::open(source)
            .with_context(|| format!("Failed to open staged file {}", source.display()))?;
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .with_context(|| format!("Failed to stage top-level file {}", destination.display()))?;
        io::copy(&mut input, &mut output).with_context(|| {
            format!(
                "Failed to stage top-level file {} from {}",
                destination.display(),
                source.display()
            )
        })?;
        output
            .sync_all()
            .with_context(|| format!("Failed to sync staged file {}", temporary.display()))?;
        set_copied_permissions(&temporary, &fs::metadata(source)?)?;
        fs::rename(&temporary, destination)
            .with_context(|| format!("Failed to activate {}", destination.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn copy_project_local_input(
    root: &Path,
    destination_root: &Path,
    input: &LocalInput,
) -> Result<()> {
    let source = root.join(&input.path);
    let destination = destination_root.join(&input.path);
    copy_mirrored_path(&source, &destination)
}

fn copy_mirrored_path(source: &Path, destination: &Path) -> Result<()> {
    let metadata = fs::metadata(source)
        .with_context(|| format!("Failed to inspect project-local input {}", source.display()))?;
    if metadata.is_file() {
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create directory {}", parent.display()))?;
        }
        fs::copy(source, destination).with_context(|| {
            format!(
                "Failed to copy project-local input {} to {}",
                source.display(),
                destination.display()
            )
        })?;
        set_copied_permissions(destination, &metadata)?;
        return Ok(());
    }
    if !metadata.is_dir() {
        bail!("Unsupported project-local input type: {}", source.display());
    }

    fs::create_dir_all(destination)
        .with_context(|| format!("Failed to create directory {}", destination.display()))?;
    let mut entries = fs::read_dir(source)
        .with_context(|| format!("Failed to read project-local input {}", source.display()))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name();
        let name_text = name.to_str().with_context(|| {
            format!(
                "Project-local input path is not valid UTF-8: {}",
                entry.path().display()
            )
        })?;
        if is_excluded_metadata_name(name_text) {
            continue;
        }
        copy_mirrored_path(&entry.path(), &destination.join(name))?;
    }
    set_copied_permissions(destination, &metadata)
}

#[cfg(unix)]
fn set_copied_permissions(path: &Path, source_metadata: &fs::Metadata) -> Result<()> {
    fs::set_permissions(
        path,
        fs::Permissions::from_mode(source_metadata.permissions().mode() & 0o777),
    )
    .with_context(|| format!("Failed to set mirrored permissions on {}", path.display()))
}

#[cfg(not(unix))]
fn set_copied_permissions(path: &Path, source_metadata: &fs::Metadata) -> Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_readonly(source_metadata.permissions().readonly());
    fs::set_permissions(path, permissions)
        .with_context(|| format!("Failed to set mirrored permissions on {}", path.display()))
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
    let incomplete = incomplete_checkout_submodule(root_dir, git_gate)?;
    if local.status.success() && incomplete.is_none() {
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
    } else if let Some((checkout, _)) = &incomplete {
        fs::remove_dir_all(checkout).with_context(|| {
            format!(
                "Failed to discard incomplete dependency checkout: {}",
                checkout.display()
            )
        })?;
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
    if let Some((_, detail)) = incomplete_checkout_submodule(root_dir, git_gate)? {
        bail!("bender checkout did not produce complete dependency submodules: {detail}");
    }
    Ok(())
}

fn incomplete_checkout_submodule(
    root_dir: &Path,
    git_gate: Option<&GitGateEnvironment>,
) -> Result<Option<(PathBuf, String)>> {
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
            .unwrap_or("<unknown>")
            .to_owned();
        if !submodules.status.success() {
            let detail = String::from_utf8_lossy(&submodules.stderr);
            return Ok(Some((path, format!("{package}: {}", detail.trim()))));
        }
        if let Some(line) = submodules
            .stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .find(|line| line.first() != Some(&b' '))
        {
            return Ok(Some((
                path,
                format!("{package}: {}", String::from_utf8_lossy(line)),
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
    let lock_path = root_dir.join("Bender.lock");

    // Check required files
    if !root_dir.join("Bender.yml").exists() {
        missing.push("Bender.yml");
    }
    if !root_dir.join(".bender.yml").exists() {
        missing.push(".bender.yml");
    }
    if !lock_path.exists() {
        missing.push("Bender.lock");
    }
    let checkout_required = if lock_path.is_file() {
        let lock: CompletionLock = serde_yaml::from_slice(
            &fs::read(&lock_path)
                .with_context(|| format!("Failed to read {}", lock_path.display()))?,
        )
        .with_context(|| format!("Failed to parse {}", lock_path.display()))?;
        !lock.packages.is_empty()
    } else {
        true
    };
    if checkout_required && !root_dir.join(".bender").exists() {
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
