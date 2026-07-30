use anyhow::{bail, Context, Result};
use colored::Colorize;
use fs2::FileExt;
use std::fs;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use super::hardening::{self, HardeningStatus};
use crate::converter::format;
use crate::source_policy::{GitGateEnvironment, SourcePolicy};
use crate::utils::config::{self, BendisConfig};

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

struct TrackedConfigurationSnapshot {
    files: Vec<FileSnapshot>,
}

impl TrackedConfigurationSnapshot {
    fn capture(root: &Path, workspace: &Path) -> Result<Self> {
        let paths = [
            root.join("Bender.yml"),
            root.join(".bender.yml"),
            root.join("Bender.lock"),
            root.join(".gitignore"),
            workspace.join("Bender.lock"),
            workspace.join("source-policy.toml"),
            workspace.join(".gitignore"),
        ];
        let files = paths
            .into_iter()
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
        Ok(Self { files })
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
}

struct TrackedConfigurationTransaction {
    snapshot: TrackedConfigurationSnapshot,
    committed: bool,
}

impl TrackedConfigurationTransaction {
    fn begin(root: &Path, workspace: &Path) -> Result<Self> {
        Ok(Self {
            snapshot: TrackedConfigurationSnapshot::capture(root, workspace)?,
            committed: false,
        })
    }

    fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for TrackedConfigurationTransaction {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.snapshot.restore();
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

pub fn run(hard: bool) -> Result<()> {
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
    let _project_lock = ProjectUpdateLock::acquire(&bendis_dir)?;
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

    // Check bendis_workspace/.gitignore if enabled in config
    let mut gitignore_warning = None;
    if cfg.gitignore_check == 1 {
        if let Err(e) = config::check_bendis_gitignore() {
            gitignore_warning = Some(e.to_string());
        }
    }

    // Step 1: Copy hw/ and target/ directories from root to bendis_workspace/
    println!("  Syncing hw/ and target/ directories to bendis_workspace/...");
    config::copy_root_dirs_to_bendis_workspace()?;

    // Restore the authoritative workspace override before Bender searches parent configs.
    restore_root_override_for_workspace_update(&bendis_dir, &root_dir)?;

    // Step 2: Run bender update in bendis_workspace directory
    println!("  Preparing cache files (it may take long)...");
    run_bender_update_in_bendis(&bendis_dir, cfg.silent_mode == 1, &git_gate)?;

    // Step 3: Run format converter
    println!("  Converting URLs...");
    let configs_changed = format::convert(&bendis_dir, &root_dir)?;

    // Step 4: Ensure bendis_workspace/.gitignore has required entries (hw/, target/)
    println!("  Updating bendis_workspace/.gitignore...");
    config::ensure_bendis_workspace_gitignore_entries()?;

    // Step 5: Ensure root .gitignore does not contain hw/, target/
    println!("  Updating root .gitignore...");
    config::ensure_root_gitignore_excludes_hw_target()?;

    // Step 6: Materialize the converted exact lock without resolving versions again.
    println!("  Checking for changes...");
    if configs_changed {
        println!("  Detected changes, checking out dependencies...");
    } else {
        println!("  No changes detected, checking local dependency cache...");
    }
    run_bender_checkout_in_root_with_gate(&root_dir, Path::new("bender"), Some(&git_gate))?;

    // Step 7: Clean up based on storage_saving_mode
    println!("  Cleaning up cache...");
    cleanup_bendis_workspace_bender_dir(&bendis_dir, cfg.storage_saving_mode == 1)?;

    // Step 8: Verify
    verify_completion(&root_dir)?;
    git_gate.commit_policy_transition()?;
    transaction.commit();
    for repository in git_gate.retired_exceptions() {
        println!("Source policy: retired GitHub exception {repository}");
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
        let normal_config = ActiveConfigSnapshot::capture(&root_dir)?;
        println!("Preparing AegisRTL workspace...");
        let result = match hardening::run(&root_dir) {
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
    bendis_dir: &Path,
    silent: bool,
    git_gate: &GitGateEnvironment,
) -> Result<()> {
    let mut cmd = Command::new("bender");
    cmd.args(["-d", "./bendis_workspace", "update"]);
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
    run_bender_checkout_in_root_with_gate(root_dir, bender, None)
}

fn run_bender_checkout_in_root_with_gate(
    root_dir: &Path,
    bender: &Path,
    git_gate: Option<&GitGateEnvironment>,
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
    if local.status.success() && checkouts_have_complete_submodules(root_dir)? {
        return Ok(());
    }

    println!("  Local checkout could not be completed; retrying with remote access");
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
    if !checkouts_have_complete_submodules(root_dir)? {
        bail!("bender checkout did not produce complete dependency submodules");
    }
    Ok(())
}

fn checkouts_have_complete_submodules(root_dir: &Path) -> Result<bool> {
    let checkouts = root_dir.join(".bender/git/checkouts");
    if !checkouts.is_dir() {
        return Ok(true);
    }
    for entry in fs::read_dir(&checkouts)
        .with_context(|| format!("Failed to read {}", checkouts.display()))?
    {
        let path = entry?.path();
        if !path.is_dir() || !path.join(".git").exists() {
            continue;
        }
        let submodules = Command::new("git")
            .args(["submodule", "status", "--recursive"])
            .current_dir(&path)
            .output()
            .with_context(|| format!("Failed to inspect submodules in {}", path.display()))?;
        if !submodules.status.success()
            || submodules
                .stdout
                .split(|byte| *byte == b'\n')
                .filter(|line| !line.is_empty())
                .any(|line| line.first() != Some(&b' '))
        {
            return Ok(false);
        }
    }
    Ok(true)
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
        let root: PathBuf = std::env::temp_dir().join(format!("bendis-conflict-{nonce}"));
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
        let root: PathBuf = std::env::temp_dir().join(format!("bendis-conflict-{nonce}"));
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
        let base: PathBuf = std::env::temp_dir().join(format!("bendis-conflict-{nonce}"));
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
        let root: PathBuf = std::env::temp_dir().join(format!("bendis-conflict-{nonce}"));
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
