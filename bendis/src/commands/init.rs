use anyhow::{bail, Context, Result};
use colored::Colorize;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::source_policy::DEFAULT_SOURCE_POLICY;
use crate::utils::config;

pub fn run(force: bool) -> Result<()> {
    reject_crash_left_backups(Path::new("."))?;

    // Check for legacy structure and offer migration
    if config::check_and_migrate_if_needed()? {
        // Migration was performed or user declined
        // If migration was successful, we're done
        // If user declined, they can still initialize manually later
        return Ok(());
    }

    let bendis_dir = Path::new("bendis_workspace");
    let workspace_exists = match fs::symlink_metadata(bendis_dir) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            bail!("bendis_workspace is a symlink; refusing to reinitialize it")
        }
        Ok(metadata) if !metadata.is_dir() => {
            bail!("bendis_workspace exists but is not a directory")
        }
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error).context("Failed to inspect bendis_workspace"),
    };
    if workspace_exists && !force {
        if !io::stdin().is_terminal() {
            bail!(
                "bendis_workspace already exists; non-interactive reinitialization requires --force"
            );
        }
        print!("Replace the existing bendis_workspace and all of its contents? [y/N]: ");
        io::stdout().flush()?;
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            println!("Initialization cancelled; bendis_workspace was not changed");
            return Ok(());
        }
    }

    println!("{}", "Initializing Bendis project...".bold().green());
    if workspace_exists {
        reinitialize_workspace(bendis_dir)?;
    } else if let Err(error) = create_workspace(bendis_dir) {
        let _ = fs::remove_dir_all(bendis_dir);
        return Err(error);
    }
    println!("  {} Created bendis_workspace/ directory", "✓".green());
    println!(
        "  {} Created blank bendis_workspace/Bender.yml",
        "✓".green()
    );
    println!(
        "  {} Created blank bendis_workspace/.bender.yml",
        "✓".green()
    );
    println!(
        "  {} Created bendis_workspace/source-policy.toml",
        "✓".green()
    );
    println!("  {} Created bendis_workspace/.gitignore", "✓".green());

    println!("\n{}", "Bendis initialized successfully!".bold().green());
    println!(
        "\nNext steps:\n  1. Edit {} with your dependencies\n  2. Run {} to update",
        "bendis_workspace/Bender.yml".yellow(),
        "bendis update".cyan().bold()
    );

    Ok(())
}

fn create_workspace(path: &Path) -> Result<()> {
    fs::create_dir(path).context("Failed to create bendis_workspace directory")?;
    fs::write(path.join("Bender.yml"), "")
        .context("Failed to create bendis_workspace/Bender.yml")?;
    fs::write(path.join(".bender.yml"), "")
        .context("Failed to create bendis_workspace/.bender.yml")?;
    fs::write(path.join("source-policy.toml"), DEFAULT_SOURCE_POLICY)
        .context("Failed to create bendis_workspace/source-policy.toml")?;
    fs::write(path.join(".gitignore"), config::INITIAL_WORKSPACE_GITIGNORE)
        .context("Failed to create bendis_workspace/.gitignore")?;
    Ok(())
}

fn reinitialize_workspace(path: &Path) -> Result<()> {
    let backup = backup_path(path)?;
    fs::rename(path, &backup).context("Failed to back up existing bendis_workspace")?;
    if let Err(error) = create_workspace(path) {
        let _ = fs::remove_dir_all(path);
        fs::rename(&backup, path).context(
            "Failed to restore the previous bendis_workspace after initialization failed",
        )?;
        return Err(error.context("Failed to create replacement bendis_workspace"));
    }
    if let Err(error) = fs::remove_dir_all(&backup) {
        let _ = fs::remove_dir_all(path);
        fs::rename(&backup, path).context(
            "Failed to restore the previous bendis_workspace after backup cleanup failed",
        )?;
        return Err(anyhow::Error::new(error)
            .context("Failed to remove the previous bendis_workspace backup"));
    }
    Ok(())
}

fn backup_path(path: &Path) -> Result<PathBuf> {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before the Unix epoch")?
        .as_nanos();
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    Ok(parent.join(format!(
        "bendis_workspace.bendis-backup-{}-{nonce}",
        std::process::id()
    )))
}

fn reject_crash_left_backups(parent: &Path) -> Result<()> {
    for entry in fs::read_dir(parent).context("Failed to scan for interrupted init backups")? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with("bendis_workspace.bendis-backup-") {
            bail!(
                "unfinished Bendis init backup found: {}; recover or remove it explicitly before retrying",
                entry.path().display()
            );
        }
    }
    Ok(())
}
