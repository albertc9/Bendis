use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Once;

use anyhow::{anyhow, bail, Context, Result};
use bender::config::{
    Config, Dependency, Manifest, Merge, PartialConfig, PartialManifest, PrefixPaths, SourceFile,
    Sources, Validate, ValidationContext,
};
use bender::diagnostic::Diagnostics;
use serde::Serialize;
use serde_yaml_ng::Value;

static BENDER_DIAGNOSTICS: Once = Once::new();
const RESERVED_WORKSPACE_NAMES: &[&str] = &[
    "Bender.yml",
    ".bender.yml",
    "Bender.lock",
    ".gitignore",
    "source-policy.toml",
    "bendis_workspace",
    ".git",
    ".bender",
    ".bendis",
];

#[derive(Serialize)]
struct LocalInputsOutput {
    schema_version: u8,
    active_for_update: bool,
    inputs: Vec<LocalInput>,
}

#[derive(Serialize)]
pub(crate) struct LocalInput {
    pub(crate) path: String,
    pub(crate) kind: LocalInputKind,
    origins: Vec<InputOrigin>,
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum LocalInputKind {
    File,
    Directory,
}

#[derive(Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "kebab-case")]
enum InputOrigin {
    Config {
        config_file: String,
        field: String,
        expression: String,
    },
    BenderResolved {
        resolved_path: String,
    },
}

struct RawOrigin {
    config_file: &'static str,
    resolved_path: PathBuf,
    related_paths: Vec<PathBuf>,
    external_flist: bool,
    field: String,
    expression: String,
}

#[derive(PartialEq, Eq)]
struct PathIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(not(unix))]
    canonical_path: PathBuf,
    #[cfg(not(unix))]
    length: u64,
    #[cfg(not(unix))]
    modified: Option<std::time::SystemTime>,
    #[cfg(not(unix))]
    created: Option<std::time::SystemTime>,
}

struct FileSnapshot {
    path: PathBuf,
    bytes: Option<Vec<u8>>,
    identity: Option<PathIdentity>,
}

pub fn run(json: bool) -> Result<()> {
    let inputs = recognize(Path::new("."))?;

    let mut rendered = Vec::new();
    if json {
        let output = LocalInputsOutput {
            schema_version: 1,
            active_for_update: true,
            inputs,
        };
        serde_json::to_writer_pretty(&mut rendered, &output)
            .context("Failed to write local-inputs JSON output")?;
        writeln!(rendered).context("Failed to finish local-inputs JSON output")?;
    } else {
        write_human_output(&mut rendered, &inputs)?;
    }
    let stdout = io::stdout();
    stdout
        .lock()
        .write_all(&rendered)
        .context("Failed to publish local-inputs output")?;
    Ok(())
}

pub(crate) fn recognize(project_root: &Path) -> Result<Vec<LocalInput>> {
    BENDER_DIAGNOSTICS.call_once(|| Diagnostics::init(HashSet::new()));

    validate_authoritative_workspace(project_root)?;
    let workspace_path = project_root.join("bendis_workspace");
    let workspace_identity = path_identity(&workspace_path)?;
    let manifest_path = project_root.join("bendis_workspace/Bender.yml");
    let manifest_snapshot = capture_file_snapshot(&manifest_path, true)?;
    let manifest_bytes = manifest_snapshot
        .bytes
        .as_deref()
        .expect("required manifest snapshot should contain bytes");
    if manifest_bytes.iter().all(u8::is_ascii_whitespace) {
        bail!("Bendis is not configured: bendis_workspace/Bender.yml is blank");
    }

    let raw_manifest: Value = serde_yaml_ng::from_slice(manifest_bytes)
        .with_context(|| "Invalid authoritative bendis_workspace/Bender.yml")?;
    let partial: PartialManifest = serde_yaml_ng::from_slice(manifest_bytes)
        .with_context(|| "Invalid authoritative bendis_workspace/Bender.yml")?;
    let manifest = partial
        .prefix_paths(project_root)
        .map_err(|error| anyhow!("Failed to resolve authoritative Bender.yml paths: {error:?}"))?
        .validate(&ValidationContext::default())
        .map_err(|error| anyhow!("Invalid authoritative bendis_workspace/Bender.yml: {error:?}"))?;

    let config_snapshot =
        capture_file_snapshot(&project_root.join("bendis_workspace/.bender.yml"), false)?;
    let (config, raw_config) = read_authoritative_config(
        project_root,
        config_snapshot.bytes.as_deref().unwrap_or_default(),
    )?;

    let mut raw_origins = manifest_origins(&raw_manifest, project_root);
    raw_origins.extend(config_origins(&raw_config, project_root));
    let inputs = recognized_inputs(&manifest, &config, project_root, &raw_origins)?;

    verify_authoritative_snapshot(
        &workspace_path,
        &workspace_identity,
        &[manifest_snapshot, config_snapshot],
    )?;

    Ok(inputs)
}

fn write_human_output(writer: &mut impl Write, inputs: &[LocalInput]) -> Result<()> {
    writeln!(writer, "Project-local inputs (active for update):")
        .context("Failed to write local-inputs output")?;
    if inputs.is_empty() {
        writeln!(writer, "  (none)").context("Failed to finish local-inputs output")?;
        return Ok(());
    }
    for input in inputs {
        match input.kind {
            LocalInputKind::Directory => writeln!(writer, "directory  {}/", input.path),
            LocalInputKind::File => writeln!(writer, "file       {}", input.path),
        }
        .context("Failed to write local-inputs entry")?;
        for origin in &input.origins {
            match origin {
                InputOrigin::Config {
                    config_file,
                    field,
                    expression,
                } => writeln!(writer, "  config  {config_file}:{field} = {expression}"),
                InputOrigin::BenderResolved { resolved_path } => {
                    writeln!(writer, "  bender-resolved  {resolved_path}")
                }
            }
            .context("Failed to write local-inputs origin")?;
        }
    }
    Ok(())
}

fn capture_file_snapshot(path: &Path, required: bool) -> Result<FileSnapshot> {
    let initial_identity = match path_identity(path) {
        Ok(identity) => Some(identity),
        Err(error)
            if !required
                && error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
        {
            None
        }
        Err(error) => return Err(error),
    };
    let Some(initial_identity) = initial_identity else {
        return Ok(FileSnapshot {
            path: path.to_path_buf(),
            bytes: None,
            identity: None,
        });
    };
    let bytes = fs::read(path)
        .with_context(|| format!("Failed to read authoritative file {}", path.display()))?;
    let final_identity = path_identity(path)?;
    if initial_identity != final_identity {
        bail!("Authoritative configuration changed during recognition; retry the command");
    }
    Ok(FileSnapshot {
        path: path.to_path_buf(),
        bytes: Some(bytes),
        identity: Some(final_identity),
    })
}

fn verify_authoritative_snapshot(
    workspace_path: &Path,
    workspace_identity: &PathIdentity,
    files: &[FileSnapshot],
) -> Result<()> {
    if path_identity(workspace_path).ok().as_ref() != Some(workspace_identity) {
        bail!("Authoritative configuration changed during recognition; retry the command");
    }
    for snapshot in files {
        let current_identity = path_identity(&snapshot.path).ok();
        if current_identity.as_ref() != snapshot.identity.as_ref() {
            bail!("Authoritative configuration changed during recognition; retry the command");
        }
        let current_bytes = match &snapshot.bytes {
            Some(_) => fs::read(&snapshot.path).ok(),
            None => None,
        };
        if current_bytes.as_ref() != snapshot.bytes.as_ref() {
            bail!("Authoritative configuration changed during recognition; retry the command");
        }
    }
    Ok(())
}

fn path_identity(path: &Path) -> Result<PathIdentity> {
    let metadata = fs::symlink_metadata(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(PathIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        Ok(PathIdentity {
            canonical_path: fs::canonicalize(path)?,
            length: metadata.len(),
            modified: metadata.modified().ok(),
            created: metadata.created().ok(),
        })
    }
}

fn validate_authoritative_workspace(project_root: &Path) -> Result<()> {
    let workspace = project_root.join("bendis_workspace");
    let metadata = fs::symlink_metadata(&workspace).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            anyhow!(
                "Bendis is not configured: bendis_workspace is missing; run local-inputs from the project root"
            )
        } else {
            anyhow!(error).context("Failed to inspect bendis_workspace")
        }
    })?;
    if metadata.file_type().is_symlink() {
        bail!("Authoritative bendis_workspace must be a real directory, not a symlink");
    }
    if !metadata.is_dir() {
        bail!("Authoritative bendis_workspace is not a directory");
    }

    validate_authoritative_file(&workspace.join("Bender.yml"), true)?;
    validate_authoritative_file(&workspace.join(".bender.yml"), false)?;
    validate_authoritative_file(&workspace.join(".gitignore"), false)?;
    Ok(())
}

fn validate_authoritative_file(path: &Path, required: bool) -> Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if !required && error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            bail!(
                "Bendis is not configured: {} is missing; run local-inputs from the project root",
                path.display()
            );
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!("Failed to inspect authoritative file {}", path.display())
            });
        }
    };
    if metadata.file_type().is_symlink() {
        bail!(
            "Authoritative file {} must not be a symlink",
            path.display()
        );
    }
    if !metadata.is_file() {
        bail!(
            "Authoritative path {} is not an ordinary file",
            path.display()
        );
    }
    Ok(())
}

fn read_authoritative_config(project_root: &Path, bytes: &[u8]) -> Result<(Config, Value)> {
    let (partial, raw) = if bytes.iter().all(u8::is_ascii_whitespace) {
        (PartialConfig::new(), Value::Null)
    } else {
        (
            serde_yaml_ng::from_slice(bytes)
                .with_context(|| "Invalid authoritative bendis_workspace/.bender.yml")?,
            serde_yaml_ng::from_slice(bytes)
                .with_context(|| "Invalid authoritative bendis_workspace/.bender.yml")?,
        )
    };
    let database = project_root
        .join(".bender")
        .to_str()
        .context("Project root is not valid UTF-8")?
        .to_string();
    let defaults = PartialConfig {
        database: Some(database),
        db_dir: None,
        git: Some("git".to_string()),
        overrides: None,
        plugins: None,
        git_throttle: None,
        git_lfs: None,
        git_submodules: None,
    };
    let config = partial
        .prefix_paths(project_root)
        .map_err(|error| anyhow!("Failed to resolve authoritative .bender.yml paths: {error:?}"))?
        .merge(defaults)
        .validate(&ValidationContext::default())
        .map_err(|error| {
            anyhow!("Invalid authoritative bendis_workspace/.bender.yml: {error:?}")
        })?;
    Ok((config, raw))
}

fn recognized_inputs(
    manifest: &Manifest,
    config: &Config,
    project_root: &Path,
    raw_origins: &[RawOrigin],
) -> Result<Vec<LocalInput>> {
    if let Some(origin) = raw_origins
        .iter()
        .find(|origin| origin.resolved_path.is_absolute())
    {
        bail!(
            "Absolute project input is not supported: {} field {} contains {}",
            origin.config_file,
            origin.field,
            origin.expression
        );
    }
    for origin in raw_origins {
        if let Some(path) = origin.related_paths.iter().find(|path| path.is_absolute()) {
            bail!(
                "Absolute project input is not supported: {} field {} resolves {} from {}",
                origin.config_file,
                origin.field,
                path.display(),
                origin.expression
            );
        }
    }
    let mut inputs = BTreeMap::new();
    if let Some(sources) = &manifest.sources {
        collect_source_files(sources, project_root, raw_origins, &mut inputs)?;
    }
    for dependency in manifest.dependencies.values() {
        if let Dependency::Path { path, .. } = dependency {
            add_resolved_input(path, project_root, raw_origins, &mut inputs)?;
        }
    }
    for path in manifest.plugins.values() {
        add_resolved_input(path, project_root, raw_origins, &mut inputs)?;
    }
    for dependency in config.overrides.values().chain(config.plugins.values()) {
        if let Dependency::Path { path, .. } = dependency {
            add_resolved_input(path, project_root, raw_origins, &mut inputs)?;
        }
    }
    for vendor in &manifest.vendor_package {
        if let Dependency::Path { path, .. } = &vendor.upstream {
            add_resolved_input(path, project_root, raw_origins, &mut inputs)?;
        }
        if let Some(path) = &vendor.patch_dir {
            add_resolved_input(path, project_root, raw_origins, &mut inputs)?;
        }
    }
    for (_, path) in &manifest.export_include_dirs {
        add_resolved_input(path, project_root, raw_origins, &mut inputs)?;
    }
    for origin in raw_origins.iter().filter(|origin| origin.external_flist) {
        add_resolved_input(
            &origin.resolved_path,
            project_root,
            raw_origins,
            &mut inputs,
        )?;
    }
    let mut portable_names = BTreeMap::new();
    for name in inputs.keys() {
        let folded = name.to_ascii_lowercase();
        if let Some(previous) = portable_names.insert(folded, name) {
            if previous != name {
                bail!(
                    "Project-local inputs {} and {} have a portable ASCII case collision",
                    previous,
                    name
                );
            }
        }
    }
    let mut inputs: Vec<_> = inputs.into_values().collect();
    for input in &mut inputs {
        input.origins.sort_by(|left, right| match (left, right) {
            (
                InputOrigin::Config {
                    config_file: left_file,
                    field: left_field,
                    expression: left_expression,
                },
                InputOrigin::Config {
                    config_file: right_file,
                    field: right_field,
                    expression: right_expression,
                },
            ) => (left_file, left_field, left_expression).cmp(&(
                right_file,
                right_field,
                right_expression,
            )),
            (InputOrigin::Config { .. }, InputOrigin::BenderResolved { .. }) => {
                std::cmp::Ordering::Less
            }
            (InputOrigin::BenderResolved { .. }, InputOrigin::Config { .. }) => {
                std::cmp::Ordering::Greater
            }
            (
                InputOrigin::BenderResolved {
                    resolved_path: left,
                },
                InputOrigin::BenderResolved {
                    resolved_path: right,
                },
            ) => left.cmp(right),
        });
    }
    Ok(inputs)
}

fn collect_source_files(
    sources: &Sources,
    project_root: &Path,
    raw_origins: &[RawOrigin],
    inputs: &mut BTreeMap<String, LocalInput>,
) -> Result<()> {
    for (_, path) in &sources.include_dirs {
        add_resolved_input(path, project_root, raw_origins, inputs)?;
    }
    for file in &sources.files {
        match file {
            SourceFile::File(path)
            | SourceFile::SvFile(path)
            | SourceFile::VerilogFile(path)
            | SourceFile::VhdlFile(path) => {
                add_resolved_input(path, project_root, raw_origins, inputs)?;
            }
            SourceFile::Group(group) => {
                collect_source_files(group, project_root, raw_origins, inputs)?;
            }
        }
    }
    Ok(())
}

fn add_resolved_input(
    resolved_path: &Path,
    project_root: &Path,
    raw_origins: &[RawOrigin],
    inputs: &mut BTreeMap<String, LocalInput>,
) -> Result<()> {
    let project_root_absolute = fs::canonicalize(project_root)
        .context("Failed to resolve the project root for input containment")?;
    let lexical_root = lexical_normalize(
        &std::env::current_dir().context("Failed to resolve the current project directory")?,
    )?;
    let lexical_resolved = if resolved_path.is_absolute() {
        lexical_normalize(resolved_path)?
    } else {
        lexical_normalize(&lexical_root.join(resolved_path))?
    };
    let relative = lexical_resolved.strip_prefix(&lexical_root).map_err(|_| {
        anyhow!(
            "Project input {}{} resolves outside the project root",
            resolved_path.display(),
            origin_description(raw_origins, resolved_path)
        )
    })?;
    if let Some(metadata_name) = relative.components().find_map(|component| match component {
        Component::Normal(name) => name.to_str().filter(|name| {
            [".git", ".bender", ".bendis"]
                .iter()
                .any(|reserved| name.eq_ignore_ascii_case(reserved))
        }),
        _ => None,
    }) {
        bail!(
            "Project input {}{} explicitly targets reserved metadata entry {}",
            relative.display(),
            origin_description(raw_origins, resolved_path),
            metadata_name
        );
    }
    let mut components = relative.components();
    let first = match components.next() {
        Some(Component::Normal(component)) => component,
        _ => bail!(
            "Bender resolved an invalid project input: {}{}",
            relative.display(),
            origin_description(raw_origins, resolved_path)
        ),
    };
    if let Some(name) = first.to_str() {
        if let Some(reserved) = RESERVED_WORKSPACE_NAMES
            .iter()
            .find(|reserved| name.eq_ignore_ascii_case(reserved))
        {
            bail!(
                "Project input {}{} has a portable collision with workspace-owned name {}",
                name,
                origin_description(raw_origins, resolved_path),
                reserved
            );
        }
    }
    let serialized_top = portable_path(Path::new(first))?;
    let serialized_resolved = portable_path(relative)?;
    if let Some(input) = inputs.get_mut(&serialized_top) {
        add_input_origins(input, resolved_path, &serialized_resolved, raw_origins);
        return Ok(());
    }
    let top_path = lexical_root.join(first);
    let canonical_top = fs::canonicalize(&top_path).with_context(|| {
        format!(
            "Project-local input does not exist: {}{}",
            top_path.display(),
            origin_description(raw_origins, resolved_path)
        )
    })?;
    if !canonical_top.starts_with(&project_root_absolute) {
        bail!(
            "Project input {}{} resolves outside the project root through {}",
            resolved_path.display(),
            origin_description(raw_origins, resolved_path),
            top_path.display()
        );
    }
    validate_input_tree(
        &top_path,
        &lexical_root,
        &project_root_absolute,
        &mut HashSet::new(),
        &origin_description(raw_origins, resolved_path),
    )?;
    let metadata = fs::metadata(&top_path)
        .with_context(|| format!("Project-local input does not exist: {}", top_path.display()))?;
    let kind = if metadata.is_dir() {
        LocalInputKind::Directory
    } else {
        LocalInputKind::File
    };
    let mut input = LocalInput {
        path: serialized_top.clone(),
        kind,
        origins: Vec::new(),
    };
    add_input_origins(&mut input, resolved_path, &serialized_resolved, raw_origins);
    inputs.insert(serialized_top, input);
    Ok(())
}

fn add_input_origins(
    input: &mut LocalInput,
    resolved_path: &Path,
    serialized_resolved: &str,
    raw_origins: &[RawOrigin],
) {
    let mut matched = false;
    for origin in raw_origins
        .iter()
        .filter(|origin| raw_origin_matches(origin, resolved_path))
    {
        matched = true;
        let origin = InputOrigin::Config {
            config_file: origin.config_file.to_string(),
            field: origin.field.clone(),
            expression: origin.expression.clone(),
        };
        if !input.origins.contains(&origin) {
            input.origins.push(origin);
        }
    }
    if !matched {
        let origin = InputOrigin::BenderResolved {
            resolved_path: serialized_resolved.to_string(),
        };
        if !input.origins.contains(&origin) {
            input.origins.push(origin);
        }
        eprintln!(
            "warning: could not associate Bender-resolved input {} with an exact configuration expression",
            serialized_resolved
        );
    }
}

fn validate_input_tree(
    path: &Path,
    lexical_root: &Path,
    canonical_root: &Path,
    ancestor_directories: &mut HashSet<PathBuf>,
    origin: &str,
) -> Result<()> {
    let lexical_relative = path.strip_prefix(lexical_root).unwrap_or(path);
    let link_metadata = fs::symlink_metadata(path).with_context(|| {
        format!(
            "Failed to inspect project-local input {}{}",
            lexical_relative.display(),
            origin
        )
    })?;
    let canonical = fs::canonicalize(path).with_context(|| {
        format!(
            "Project-local input symlink is broken or cyclic: {}{}",
            lexical_relative.display(),
            origin
        )
    })?;
    if !canonical.starts_with(canonical_root) {
        bail!(
            "Project-local input {}{} resolves outside the project root",
            lexical_relative.display(),
            origin
        );
    }

    let metadata = if link_metadata.file_type().is_symlink() {
        fs::metadata(path).with_context(|| {
            format!(
                "Failed to inspect project-local input symlink target {}{}",
                lexical_relative.display(),
                origin
            )
        })?
    } else {
        link_metadata
    };
    if metadata.is_file() {
        return Ok(());
    }
    if !metadata.is_dir() {
        bail!(
            "Project-local input {}{} has unsupported file type {}",
            lexical_relative.display(),
            origin,
            file_type_name(&metadata.file_type())
        );
    }
    if !ancestor_directories.insert(canonical.clone()) {
        bail!(
            "Project-local input contains a symlink cycle at {}{}",
            lexical_relative.display(),
            origin
        );
    }

    let mut children = fs::read_dir(path)
        .with_context(|| {
            format!(
                "Failed to read project-local input directory {}{}",
                lexical_relative.display(),
                origin
            )
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| {
            format!(
                "Failed to enumerate project-local input directory {}{}",
                lexical_relative.display(),
                origin
            )
        })?;
    children.sort_by_key(|entry| entry.file_name());
    for child in children {
        if child.file_name().to_str().is_some_and(|name| {
            [".git", ".bender", ".bendis"]
                .iter()
                .any(|reserved| name.eq_ignore_ascii_case(reserved))
        }) {
            continue;
        }
        validate_input_tree(
            &child.path(),
            lexical_root,
            canonical_root,
            ancestor_directories,
            origin,
        )?;
    }
    ancestor_directories.remove(&canonical);
    Ok(())
}

fn file_type_name(file_type: &fs::FileType) -> &'static str {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if file_type.is_fifo() {
            return "fifo";
        }
        if file_type.is_socket() {
            return "socket";
        }
        if file_type.is_block_device() {
            return "block device";
        }
        if file_type.is_char_device() {
            return "character device";
        }
    }
    "unknown"
}

fn lexical_normalize(path: &Path) -> Result<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    bail!("Path cannot be normalized: {}", path.display());
                }
            }
            Component::Normal(component) => normalized.push(component),
        }
    }
    Ok(normalized)
}

fn origin_description(raw_origins: &[RawOrigin], resolved_path: &Path) -> String {
    raw_origins
        .iter()
        .find(|origin| raw_origin_matches(origin, resolved_path))
        .map(|origin| {
            format!(
                " from {} field {} expression {}",
                origin.config_file, origin.field, origin.expression
            )
        })
        .unwrap_or_default()
}

fn raw_origin_matches(origin: &RawOrigin, resolved_path: &Path) -> bool {
    path_pattern_matches(&origin.resolved_path, resolved_path)
        || origin
            .related_paths
            .iter()
            .any(|path| path_pattern_matches(path, resolved_path))
}

fn path_pattern_matches(pattern_path: &Path, resolved_path: &Path) -> bool {
    if pattern_path == resolved_path {
        return true;
    }
    if pattern_path
        .to_str()
        .and_then(|pattern| glob::Pattern::new(pattern).ok())
        .is_some_and(|pattern| pattern.matches_path(resolved_path))
    {
        return true;
    }

    let Ok(root) = std::env::current_dir() else {
        return false;
    };
    let absolute_pattern = if pattern_path.is_absolute() {
        pattern_path.to_path_buf()
    } else {
        root.join(pattern_path)
    };
    let absolute_resolved = if resolved_path.is_absolute() {
        resolved_path.to_path_buf()
    } else {
        root.join(resolved_path)
    };
    let (Ok(absolute_pattern), Ok(absolute_resolved)) = (
        lexical_normalize(&absolute_pattern),
        lexical_normalize(&absolute_resolved),
    ) else {
        return false;
    };
    absolute_pattern == absolute_resolved
        || absolute_pattern
            .to_str()
            .and_then(|pattern| glob::Pattern::new(pattern).ok())
            .is_some_and(|pattern| pattern.matches_path(&absolute_resolved))
}

fn manifest_origins(raw_manifest: &Value, project_root: &Path) -> Vec<RawOrigin> {
    let mut origins = Vec::new();
    if let Some(sources) = mapping_value(raw_manifest, "sources") {
        match sources {
            Value::Sequence(items) => {
                for (index, item) in items.iter().enumerate() {
                    collect_source_origins(
                        item,
                        &format!("sources[{index}]"),
                        project_root,
                        &mut origins,
                    );
                }
            }
            item => collect_source_origins(item, "sources", project_root, &mut origins),
        }
    }
    collect_path_sequence_origins(
        mapping_value(raw_manifest, "export_include_dirs"),
        "export_include_dirs",
        "dir",
        project_root,
        &mut origins,
    );
    collect_named_mapping_origins(
        mapping_value(raw_manifest, "dependencies"),
        "dependencies",
        Some("path"),
        "bendis_workspace/Bender.yml",
        project_root,
        &mut origins,
    );
    collect_named_mapping_origins(
        mapping_value(raw_manifest, "plugins"),
        "plugins",
        None,
        "bendis_workspace/Bender.yml",
        project_root,
        &mut origins,
    );
    if let Some(Value::Sequence(vendors)) = mapping_value(raw_manifest, "vendor_package") {
        for (index, vendor) in vendors.iter().enumerate() {
            if let Some(expression) = mapping_value(vendor, "patch_dir").and_then(Value::as_str) {
                origins.push(RawOrigin {
                    config_file: "bendis_workspace/Bender.yml",
                    resolved_path: resolve_raw_expression(project_root, expression),
                    related_paths: Vec::new(),
                    external_flist: false,
                    field: format!("vendor_package[{index}].patch_dir"),
                    expression: expression.to_string(),
                });
            }
            if let Some(expression) = mapping_value(vendor, "upstream")
                .and_then(|upstream| mapping_value(upstream, "path"))
                .and_then(Value::as_str)
            {
                origins.push(RawOrigin {
                    config_file: "bendis_workspace/Bender.yml",
                    resolved_path: resolve_raw_expression(project_root, expression),
                    related_paths: Vec::new(),
                    external_flist: false,
                    field: format!("vendor_package[{index}].upstream.path"),
                    expression: expression.to_string(),
                });
            }
        }
    }
    origins
}

fn collect_source_origins(
    value: &Value,
    field: &str,
    project_root: &Path,
    origins: &mut Vec<RawOrigin>,
) {
    match value {
        Value::String(expression) => origins.push(RawOrigin {
            config_file: "bendis_workspace/Bender.yml",
            resolved_path: resolve_raw_expression(project_root, expression),
            related_paths: Vec::new(),
            external_flist: false,
            field: field.to_string(),
            expression: expression.clone(),
        }),
        Value::Mapping(_) => {
            collect_external_flist_origins(
                mapping_value(value, "external_flists"),
                &format!("{field}.external_flists"),
                project_root,
                origins,
            );
            collect_path_sequence_origins(
                mapping_value(value, "include_dirs"),
                &format!("{field}.include_dirs"),
                "dir",
                project_root,
                origins,
            );
            if let Some(Value::Sequence(files)) = mapping_value(value, "files") {
                for (index, file) in files.iter().enumerate() {
                    collect_source_origins(
                        file,
                        &format!("{field}.files[{index}]"),
                        project_root,
                        origins,
                    );
                }
            }
            for key in ["sv", "v", "vhd"] {
                if let Some(source) = mapping_value(value, key) {
                    collect_source_origins(
                        source,
                        &format!("{field}.{key}"),
                        project_root,
                        origins,
                    );
                }
            }
        }
        _ => {}
    }
}

fn collect_path_sequence_origins(
    value: Option<&Value>,
    field: &str,
    mapping_key: &str,
    project_root: &Path,
    origins: &mut Vec<RawOrigin>,
) {
    let Some(value) = value else {
        return;
    };
    match value {
        Value::Sequence(items) => {
            for (index, item) in items.iter().enumerate() {
                collect_path_origin(
                    item,
                    &format!("{field}[{index}]"),
                    mapping_key,
                    project_root,
                    origins,
                );
            }
        }
        item => collect_path_origin(item, field, mapping_key, project_root, origins),
    }
}

fn collect_path_origin(
    value: &Value,
    field: &str,
    mapping_key: &str,
    project_root: &Path,
    origins: &mut Vec<RawOrigin>,
) {
    let expression = match value {
        Value::String(expression) => Some(expression.as_str()),
        Value::Mapping(_) => mapping_value(value, mapping_key).and_then(Value::as_str),
        _ => None,
    };
    if let Some(expression) = expression {
        origins.push(RawOrigin {
            config_file: "bendis_workspace/Bender.yml",
            resolved_path: resolve_raw_expression(project_root, expression),
            related_paths: Vec::new(),
            external_flist: false,
            field: field.to_string(),
            expression: expression.to_string(),
        });
    }
}

fn collect_named_mapping_origins(
    value: Option<&Value>,
    field: &str,
    nested_key: Option<&str>,
    config_file: &'static str,
    project_root: &Path,
    origins: &mut Vec<RawOrigin>,
) {
    let Some(mapping) = value.and_then(Value::as_mapping) else {
        return;
    };
    for (name, value) in mapping {
        let Some(name) = name.as_str() else {
            continue;
        };
        let (value, origin_field) = if let Some(nested_key) = nested_key {
            let Some(value) = mapping_value(value, nested_key) else {
                continue;
            };
            (value, format!("{field}.{name}.{nested_key}"))
        } else {
            (value, format!("{field}.{name}"))
        };
        if let Some(expression) = value.as_str() {
            origins.push(RawOrigin {
                config_file,
                resolved_path: resolve_raw_expression(project_root, expression),
                related_paths: Vec::new(),
                external_flist: false,
                field: origin_field,
                expression: expression.to_string(),
            });
        }
    }
}

fn collect_external_flist_origins(
    value: Option<&Value>,
    field: &str,
    project_root: &Path,
    origins: &mut Vec<RawOrigin>,
) {
    let Some(Value::Sequence(items)) = value else {
        return;
    };
    for (index, item) in items.iter().enumerate() {
        let Some(expression) = item.as_str() else {
            continue;
        };
        let resolved_path = resolve_raw_expression(project_root, expression);
        let related_paths = external_flist_paths(&resolved_path);
        origins.push(RawOrigin {
            config_file: "bendis_workspace/Bender.yml",
            resolved_path,
            related_paths,
            external_flist: true,
            field: format!("{field}[{index}]"),
            expression: expression.to_string(),
        });
    }
}

fn external_flist_paths(flist_path: &Path) -> Vec<PathBuf> {
    let Ok(contents) = fs::read_to_string(flist_path) else {
        return Vec::new();
    };
    let Some(parent) = flist_path.parent() else {
        return Vec::new();
    };
    contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#') && !line.starts_with("//"))
        .flat_map(str::split_whitespace)
        .flat_map(|token| {
            if let Some(include_dirs) = token.strip_prefix("+incdir+") {
                include_dirs
                    .split('+')
                    .map(|path| parent.join(path))
                    .collect()
            } else if token.starts_with('+') {
                Vec::new()
            } else {
                vec![parent.join(token)]
            }
        })
        .collect()
}

fn config_origins(raw_config: &Value, project_root: &Path) -> Vec<RawOrigin> {
    let mut origins = Vec::new();
    collect_named_mapping_origins(
        mapping_value(raw_config, "overrides"),
        "overrides",
        Some("path"),
        "bendis_workspace/.bender.yml",
        project_root,
        &mut origins,
    );
    collect_named_mapping_origins(
        mapping_value(raw_config, "plugins"),
        "plugins",
        Some("path"),
        "bendis_workspace/.bender.yml",
        project_root,
        &mut origins,
    );
    origins
}

fn resolve_raw_expression(project_root: &Path, expression: &str) -> PathBuf {
    #[cfg(unix)]
    let expression =
        subst::substitute(expression, &subst::Env).unwrap_or_else(|_| expression.to_string());
    #[cfg(windows)]
    let expression = expression.to_string();

    let path = PathBuf::from(expression);
    if path.is_absolute() {
        path
    } else {
        project_root.join(path)
    }
}

fn mapping_value<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.as_mapping()?.get(Value::String(key.to_string()))
}

fn portable_path(path: &Path) -> Result<String> {
    let path = path
        .to_str()
        .with_context(|| format!("Project-local input path is not valid UTF-8: {path:?}"))?;
    Ok(path.replace('\\', "/"))
}
