use anyhow::{bail, Context, Result};
use serde_yaml::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

const GENERATED_ENTRIES: &[&str] = &[
    ".bender",
    "Bender.yml",
    ".bender.yml",
    "Bender.lock",
    "hw",
    "target",
    ".aegis",
];

pub fn prepare_workspace(root: &Path, aegis: &Path) -> Result<Vec<String>> {
    if !root.is_dir() {
        bail!("project root does not exist: {}", root.display());
    }
    if !aegis.is_dir() {
        bail!("AegisRTL directory does not exist: {}", aegis.display());
    }

    let root = root
        .canonicalize()
        .with_context(|| format!("failed to resolve project root: {}", root.display()))?;
    let aegis = aegis
        .canonicalize()
        .with_context(|| format!("failed to resolve AegisRTL directory: {}", aegis.display()))?;
    if root == aegis {
        bail!("project root and AegisRTL directory must be different");
    }

    let local_dirs = local_directory_set(&root.join("Bender.lock"))?;
    for entry in GENERATED_ENTRIES {
        remove_generated_entry(&aegis, entry)?;
    }

    copy_file(&root.join("Bender.yml"), &aegis.join("Bender.yml"))?;
    copy_file(&root.join(".bender.yml"), &aegis.join(".bender.yml"))?;

    for name in &local_dirs {
        let source = root.join(name);
        if source.exists() {
            copy_dir_recursive(&source, &aegis.join(name))?;
        }
    }

    Ok(local_dirs.into_iter().collect())
}

fn local_directory_set(lock_path: &Path) -> Result<BTreeSet<String>> {
    let content = fs::read_to_string(lock_path)
        .with_context(|| format!("failed to read {}", lock_path.display()))?;
    let lock: Value = serde_yaml::from_str(&content)
        .with_context(|| format!("failed to parse {}", lock_path.display()))?;
    let mut dirs = BTreeSet::from(["hw".to_string(), "target".to_string()]);

    if let Some(packages) = lock.get("packages").and_then(Value::as_mapping) {
        for package in packages.values() {
            let path = package
                .get("source")
                .and_then(|source| source.get("Path"))
                .and_then(Value::as_str);
            if let Some(path) = path {
                dirs.insert(top_level_directory(path)?);
            }
        }
    }

    Ok(dirs)
}

fn top_level_directory(value: &str) -> Result<String> {
    let path = Path::new(value);
    if path.is_absolute() {
        bail!("local dependency path must be relative: {value}");
    }
    match path.components().next() {
        Some(Component::Normal(name)) => Ok(name.to_string_lossy().into_owned()),
        _ => bail!("invalid local dependency path: {value}"),
    }
}

fn remove_generated_entry(aegis: &Path, name: &str) -> Result<()> {
    let path = aegis.join(name);
    if path.is_dir() {
        fs::remove_dir_all(&path)
            .with_context(|| format!("failed to remove {}", path.display()))?;
    } else if path.exists() {
        fs::remove_file(&path)
            .with_context(|| format!("failed to remove {}", path.display()))?;
    }
    Ok(())
}

fn copy_file(source: &Path, destination: &Path) -> Result<()> {
    fs::copy(source, destination).with_context(|| {
        format!(
            "failed to copy {} to {}",
            source.display(),
            destination.display()
        )
    })?;
    Ok(())
}

fn copy_dir_recursive(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir_all(destination)
        .with_context(|| format!("failed to create {}", destination.display()))?;
    for entry in fs::read_dir(source)
        .with_context(|| format!("failed to read {}", source.display()))?
    {
        let entry = entry?;
        let source_path = entry.path();
        let destination_path: PathBuf = destination.join(entry.file_name());
        if source_path.is_dir() {
            copy_dir_recursive(&source_path, &destination_path)?;
        } else {
            copy_file(&source_path, &destination_path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::prepare_workspace;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("bendis-{name}-{nonce}"));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn prepare_workspace_cleans_generated_content_and_copies_local_inputs() {
        let base = temp_dir("prepare-workspace");
        let root = base.join("heris-soc");
        let aegis = base.join("aegisrtl");
        fs::create_dir_all(root.join("hw/rtl")).unwrap();
        fs::create_dir_all(root.join("target/sim")).unwrap();
        fs::create_dir_all(root.join("sw/runtime")).unwrap();
        fs::create_dir_all(aegis.join("scripts")).unwrap();
        fs::create_dir_all(aegis.join(".bender/old")).unwrap();
        fs::write(root.join("hw/rtl/core.sv"), "module core; endmodule\n").unwrap();
        fs::write(root.join("target/sim/tb.sv"), "module tb; endmodule\n").unwrap();
        fs::write(root.join("sw/runtime/start.S"), "nop\n").unwrap();
        fs::write(root.join("Bender.yml"), "package:\n  name: root\n").unwrap();
        fs::write(root.join(".bender.yml"), "overrides: {}\n").unwrap();
        fs::write(
            root.join("Bender.lock"),
            "packages:\n  runtime:\n    source:\n      Path: sw/runtime\n",
        )
        .unwrap();
        fs::write(aegis.join("scripts/harden.sh"), "#!/bin/sh\n").unwrap();
        fs::write(aegis.join(".bender/old/data"), "stale\n").unwrap();
        fs::write(aegis.join("Bender.lock"), "stale\n").unwrap();

        let copied = prepare_workspace(&root, &aegis).unwrap();

        assert_eq!(copied, vec!["hw", "sw", "target"]);
        assert_eq!(fs::read_to_string(aegis.join("hw/rtl/core.sv")).unwrap(), "module core; endmodule\n");
        assert!(aegis.join("target/sim/tb.sv").is_file());
        assert!(aegis.join("sw/runtime/start.S").is_file());
        assert!(aegis.join("scripts/harden.sh").is_file());
        assert!(!aegis.join(".bender").exists());
        assert!(!aegis.join("Bender.lock").exists());

        fs::remove_dir_all(base).unwrap();
    }
}
