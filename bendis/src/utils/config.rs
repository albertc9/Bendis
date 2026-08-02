use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const CONFIG_FILE_NAME: &str = "config.toml";

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct BendisConfig {
    /// Silent mode: suppress bender output during cache preparation
    /// 1 = on (default), 0 = off
    #[serde(default = "default_silent_mode")]
    pub silent_mode: u8,

    /// Storage saving mode: clean up bendis_workspace/.bender/ after update
    /// 0 = off (default, keep cache), 1 = on (delete entire bendis_workspace/.bender/)
    #[serde(default = "default_storage_saving_mode")]
    pub storage_saving_mode: u8,

    /// GitIgnore check: auto-manage bendis_workspace/.gitignore file
    /// 1 = on (default), 0 = off
    #[serde(default = "default_gitignore_check")]
    pub gitignore_check: u8,

    /// First run flag: whether this is the first time running bendis
    /// 0 = already shown welcome (default), 1 = need to show welcome
    #[serde(default = "default_first_run")]
    pub first_run: u8,

    /// Last run version: track the version to detect updates
    #[serde(default = "default_version")]
    pub version: String,
}

fn default_silent_mode() -> u8 {
    1
}

fn default_storage_saving_mode() -> u8 {
    0
}

fn default_gitignore_check() -> u8 {
    1
}

fn default_first_run() -> u8 {
    1
}

fn default_version() -> String {
    String::new()
}

impl Default for BendisConfig {
    fn default() -> Self {
        Self {
            silent_mode: default_silent_mode(),
            storage_saving_mode: default_storage_saving_mode(),
            gitignore_check: default_gitignore_check(),
            first_run: default_first_run(),
            version: default_version(),
        }
    }
}

impl BendisConfig {
    /// Load configuration from global config file
    /// If file doesn't exist, create it with default values
    pub fn load() -> Result<Self> {
        let config_path = get_config_path()?;

        if config_path.exists() {
            let content =
                fs::read_to_string(&config_path).context("Failed to read bendis config.toml")?;
            let config: BendisConfig =
                toml::from_str(&content).context("Failed to parse bendis config.toml")?;
            Ok(config)
        } else {
            // Create default config file
            let default_config = BendisConfig::default();
            default_config.save()?;
            Ok(default_config)
        }
    }

    /// Save configuration to global config file
    pub fn save(&self) -> Result<()> {
        let config_path = get_config_path()?;

        // Ensure config directory exists
        if let Some(parent) = config_path.parent() {
            fs::create_dir_all(parent).context("Failed to create config directory")?;
        }

        // Add comments to the generated TOML
        let content_with_comments = format!(
            "# Bendis Global Configuration File
#
# This file controls the behavior of bendis (Bender Integration System)
# Location: {}

# Silent mode: suppress bender output during cache preparation
# 1 = on (default), 0 = off
silent_mode = {}

# Storage saving mode: clean up bendis_workspace/.bender/ after update
# 0 = off (default, keep cache), 1 = on (delete entire bendis_workspace/.bender/)
storage_saving_mode = {}

# GitIgnore check: auto-manage bendis_workspace/.gitignore file
# 1 = on (default), 0 = off
gitignore_check = {}

# First run flag: whether this is the first time running bendis
# 0 = already shown welcome, 1 = need to show welcome (default)
first_run = {}

# Last run version: used to detect version updates
version = \"{}\"
",
            config_path.display(),
            self.silent_mode,
            self.storage_saving_mode,
            self.gitignore_check,
            self.first_run,
            self.version
        );

        fs::write(&config_path, content_with_comments)
            .context("Failed to write bendis config.toml")?;
        Ok(())
    }
}

/// Get the global config file path
/// Returns the platform-specific user configuration path from `dirs::config_dir()`
pub fn get_config_path() -> Result<PathBuf> {
    let config_dir = dirs::config_dir().context("Failed to get config directory")?;
    Ok(config_dir.join("bendis").join(CONFIG_FILE_NAME))
}

/// Get the bendis_workspace directory path in current project
pub fn get_bendis_dir() -> PathBuf {
    PathBuf::from("bendis_workspace")
}

/// Get the project root directory path
pub fn get_root_dir() -> PathBuf {
    PathBuf::from(".")
}

pub const INITIAL_WORKSPACE_GITIGNORE: &str = "# BEGIN BENDIS MANAGED INPUTS
/.bender/
/.bendis/
# END BENDIS MANAGED INPUTS
";

/// Helper function to recursively copy a directory
pub(crate) fn copy_dir_recursive(src: &Path, dest: &Path) -> Result<()> {
    // Create destination directory
    fs::create_dir_all(dest)
        .with_context(|| format!("Failed to create directory {}", dest.display()))?;

    // Iterate over entries in source directory
    for entry in
        fs::read_dir(src).with_context(|| format!("Failed to read directory {}", src.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        let file_name = entry.file_name();
        let dest_path = dest.join(&file_name);

        if path.is_dir() {
            // Recursively copy subdirectory
            copy_dir_recursive(&path, &dest_path)?;
        } else {
            // Copy file
            fs::copy(&path, &dest_path).with_context(|| {
                format!(
                    "Failed to copy {} to {}",
                    path.display(),
                    dest_path.display()
                )
            })?;
        }
    }

    Ok(())
}

/// Check if legacy .bendis directory exists with complete structure
pub fn detect_legacy_structure() -> bool {
    let legacy_dir = Path::new(".bendis");

    if !legacy_dir.exists() || !legacy_dir.is_dir() {
        return false;
    }

    // Check if all required files exist
    let bender_yml = legacy_dir.join("Bender.yml");
    let dot_bender_yml = legacy_dir.join(".bender.yml");
    let bender_lock = legacy_dir.join("Bender.lock");

    bender_yml.exists() && dot_bender_yml.exists() && bender_lock.exists()
}

/// Prompt user for migration confirmation
pub fn prompt_migration() -> Result<bool> {
    use colored::Colorize;

    println!("\n{}", "━".repeat(60).yellow());
    println!("{}", "  Detected legacy Bendis structure".bold().yellow());
    println!("{}", "━".repeat(60).yellow());
    println!();
    println!(
        "Bendis {} uses a new workspace directory name:",
        "≥v0.3.0".cyan()
    );
    println!(
        "  {} → {}",
        ".bendis/".red().strikethrough(),
        "bendis_workspace/".green().bold()
    );
    println!();
    println!("Would you like to upgrade your project structure?");
    println!();
    println!("{}", "Migration details:".bold());
    println!(
        "  {} Your existing .bendis/ will be renamed to bendis_workspace/",
        "•".cyan()
    );
    println!("  {} All files and settings will be preserved", "•".cyan());
    println!("  {} This is a one-time migration", "•".cyan());
    println!();
    print!("Migrate to new structure? [{}]: ", "Y/n".bold());
    io::stdout().flush()?;

    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    let input = input.trim().to_lowercase();

    Ok(input.is_empty() || input == "y" || input == "yes")
}

/// Migrate legacy .bendis directory to bendis_workspace
pub fn migrate_legacy_to_workspace() -> Result<()> {
    use colored::Colorize;

    let legacy_dir = Path::new(".bendis");
    let new_dir = get_bendis_dir();

    println!();
    println!("{}", "Starting migration...".bold());

    // Safety check: ensure new directory doesn't exist
    if new_dir.exists() {
        anyhow::bail!(
            "Migration failed: {} already exists. Please remove it first or backup your data.",
            new_dir.display()
        );
    }

    // Step 1: Copy entire directory
    println!("  {} Copying .bendis/ to bendis_workspace/...", "→".blue());
    copy_dir_recursive(legacy_dir, &new_dir).context("Failed to copy legacy directory")?;

    // Step 2: Verify the copy
    println!("  {} Verifying migration...", "→".blue());
    let verify_files = ["Bender.yml", ".bender.yml", "Bender.lock"];
    for file in &verify_files {
        let new_file = new_dir.join(file);
        if !new_file.exists() {
            anyhow::bail!("Migration verification failed: {} not found", file);
        }
    }

    // Step 3: Remove old directory
    println!("  {} Removing old .bendis/...", "→".blue());
    fs::remove_dir_all(legacy_dir).context("Failed to remove legacy .bendis directory")?;

    println!("  {} Migration completed successfully!", "✓".green());
    println!();
    println!(
        "{}",
        "Your project has been upgraded to the new structure.".green()
    );
    println!(
        "You can now use {} as usual.",
        "bendis update".cyan().bold()
    );
    println!();

    Ok(())
}

/// Check and handle legacy migration at startup
/// Returns true if migration was performed or declined
pub fn check_and_migrate_if_needed() -> Result<bool> {
    if !detect_legacy_structure() {
        return Ok(false);
    }

    // Legacy structure detected, prompt user
    if prompt_migration()? {
        migrate_legacy_to_workspace()?;
        Ok(true)
    } else {
        use colored::Colorize;
        println!();
        println!("{}", "Migration skipped.".yellow());
        println!(
            "Note: You can migrate later by running {} again.",
            "bendis init".cyan()
        );
        println!();
        Ok(true)
    }
}
