use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashSet};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const POLICY_VERSION: u32 = 1;
const ENFORCEMENT_FORMAT_EPOCH: u32 = 1;
const MINIMUM_GIT_LFS_VERSION: (u64, u64, u64) = (3, 5, 1);
const PULP_PREFIX: &str = "github.com/pulp-platform/";
const PULP_HTTPS_PREFIX: &str = "https://github.com/pulp-platform/";
const PULP_SSH_PREFIX: &str = "ssh://git@github.com/pulp-platform/";
const PULP_SCP_PREFIX: &str = "git@github.com:pulp-platform/";
const IHEP_PREFIX: &str = "git@code.ihep.ac.cn:heris/heris-platform/";
const IHEP_HTTPS_PREFIX: &str = "https://code.ihep.ac.cn/heris/heris-platform/";
const IHEP_SSH_PREFIX: &str = "ssh://git@code.ihep.ac.cn/heris/heris-platform/";

pub const DEFAULT_SOURCE_POLICY: &str = "version = 1\n\
                                         \n\
                                         [[rewrite]]\n\
                                         from = \"github.com/pulp-platform/\"\n\
                                         to = \"git@code.ihep.ac.cn:heris/heris-platform/\"\n";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourcePolicy {
    pub version: u32,
    #[serde(default)]
    pub rewrite: Vec<RewriteRule>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exception: Vec<SourceException>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RewriteRule {
    pub from: String,
    pub to: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceException {
    pub repository: String,
    pub reason: String,
}

pub struct SourcePolicySummary {
    pub ihep: usize,
    pub github_exceptions: Vec<String>,
    pub outside_scope: Vec<String>,
}

impl SourcePolicy {
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("failed to read source policy: {}", path.display()))?;
        let policy: Self = toml::from_str(&text)
            .with_context(|| format!("invalid source policy: {}", path.display()))?;
        policy.validate()?;
        Ok(policy)
    }

    fn validate(&self) -> Result<()> {
        if self.version != POLICY_VERSION {
            bail!(
                "unsupported source policy version {}; expected {POLICY_VERSION}",
                self.version
            );
        }
        if self.rewrite.is_empty() {
            bail!("source policy must define one rewrite rule");
        }

        let mut rewrite_sources = HashSet::new();
        for rule in &self.rewrite {
            if !rewrite_sources.insert(&rule.from) {
                bail!("duplicate rewrite source: {}", rule.from);
            }
            if rule.from != PULP_PREFIX {
                bail!("unsupported rewrite source: {}", rule.from);
            }
            if rule.to != IHEP_PREFIX {
                bail!("IHEP rewrite destination must use SSH: {}", rule.to);
            }
        }

        let mut exceptions = HashSet::new();
        for exception in &self.exception {
            if !exception.repository.starts_with(PULP_PREFIX)
                || exception.repository.len() == PULP_PREFIX.len()
            {
                bail!(
                    "exception is outside the governed Pulp namespace: {}",
                    exception.repository
                );
            }
            if !exceptions.insert(&exception.repository) {
                bail!("duplicate source exception: {}", exception.repository);
            }
            if exception.reason.trim().is_empty() {
                bail!(
                    "source exception reason must not be empty: {}",
                    exception.repository
                );
            }
        }
        Ok(())
    }

    fn rewrite_git_argument(&self, argument: &OsStr) -> std::ffi::OsString {
        let Some(argument) = argument.to_str() else {
            return argument.to_os_string();
        };
        self.canonical_git_url(argument).into()
    }

    pub(crate) fn canonical_git_url(&self, argument: &str) -> String {
        if let Some(repository) = ihep_repository_name(argument) {
            return format!("{IHEP_PREFIX}{repository}.git");
        }
        let Some(repository) = pulp_repository_name(argument) else {
            return argument.into();
        };
        let identity = format!("{PULP_PREFIX}{repository}");
        if self
            .exception
            .iter()
            .any(|exception| exception.repository == identity)
        {
            return argument.into();
        }
        format!("{}{repository}.git", self.rewrite[0].to)
    }

    fn fingerprint(&self) -> String {
        let mut rewrites: Vec<_> = self
            .rewrite
            .iter()
            .map(|rule| (&rule.from, &rule.to))
            .collect();
        rewrites.sort();
        let mut exceptions: Vec<_> = self
            .exception
            .iter()
            .map(|exception| &exception.repository)
            .collect();
        exceptions.sort();

        let mut digest = Sha256::new();
        digest.update(format!(
            "schema={}\nepoch={ENFORCEMENT_FORMAT_EPOCH}\n",
            self.version
        ));
        for (from, to) in rewrites {
            digest.update(format!("rewrite={from}\0{to}\n"));
        }
        for repository in exceptions {
            digest.update(format!("exception={repository}\n"));
        }
        digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn resolve_exception_mirrors(&mut self, git: &Path) -> Result<Vec<String>> {
        let mut active = Vec::new();
        let mut retired = Vec::new();
        for exception in self.exception.drain(..) {
            let repository = exception
                .repository
                .strip_prefix(PULP_PREFIX)
                .expect("validated Pulp exception");
            let ihep_url = format!("{IHEP_PREFIX}{repository}.git");
            let output = Command::new(git)
                .args(["ls-remote", "--heads", &ihep_url])
                .output()
                .with_context(|| {
                    format!("unable to verify IHEP mirror for {}", exception.repository)
                })?;
            if output.status.success() {
                retired.push(exception.repository);
                continue;
            }
            let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
            if detail == "remote: Repository not found." {
                active.push(exception);
                continue;
            }
            bail!(
                "unable to verify IHEP mirror for {}: {}",
                exception.repository,
                if detail.is_empty() {
                    format!("Git exited with {}", output.status)
                } else {
                    detail
                }
            );
        }
        self.exception = active;
        Ok(retired)
    }

    fn verify_git_url_rewrites(&self, git: &Path) -> Result<()> {
        let output = Command::new(git)
            .args([
                "config",
                "--show-origin",
                "--get-regexp",
                r"^url\..*\.insteadof$",
            ])
            .output()
            .context("failed to inspect Git URL rewrites")?;
        if !output.status.success() {
            if output.status.code() == Some(1) {
                return Ok(());
            }
            let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
            bail!(
                "failed to inspect Git URL rewrites: {}",
                if detail.is_empty() {
                    format!("Git exited with {}", output.status)
                } else {
                    detail
                }
            );
        }

        let rules = String::from_utf8(output.stdout)
            .context("Git URL rewrite configuration is not valid UTF-8")?;
        for line in rules.lines().filter(|line| !line.trim().is_empty()) {
            let (origin, setting) = line
                .split_once('\t')
                .with_context(|| format!("unable to parse Git URL rewrite: {line}"))?;
            let (key, instead_of) = setting
                .split_once(char::is_whitespace)
                .with_context(|| format!("unable to parse Git URL rewrite: {line}"))?;
            let replacement = key
                .strip_prefix("url.")
                .and_then(|key| key.strip_suffix(".insteadof"))
                .with_context(|| format!("unable to parse Git URL rewrite: {line}"))?;

            if git_url_rule_overlaps_policy(replacement, instead_of)
                && !git_url_rule_matches_policy(replacement, instead_of)
            {
                bail!("conflicting Git URL rewrite in {origin}: {key}={instead_of}");
            }
        }
        Ok(())
    }

    fn summarize_tree(&self, root: &Path, git: &Path) -> Result<SourcePolicySummary> {
        let lock_path = root.join("Bender.lock");
        let lock = fs::read_to_string(&lock_path).with_context(|| {
            format!(
                "failed to read resolved dependency graph: {}",
                lock_path.display()
            )
        })?;
        let value: serde_yaml::Value = serde_yaml::from_str(&lock).with_context(|| {
            format!(
                "failed to parse resolved dependency graph: {}",
                lock_path.display()
            )
        })?;
        let mut ihep = BTreeSet::new();
        let mut github_exceptions = BTreeSet::new();
        let mut outside_scope = BTreeSet::new();
        collect_source_summary(
            self,
            &value,
            &mut ihep,
            &mut github_exceptions,
            &mut outside_scope,
        )?;
        collect_gitmodule_source_summary(
            self,
            git,
            &root.join(".bender/git/checkouts"),
            &mut ihep,
            &mut github_exceptions,
            &mut outside_scope,
        )?;
        Ok(SourcePolicySummary {
            ihep: ihep.len(),
            github_exceptions: github_exceptions.into_iter().collect(),
            outside_scope: outside_scope.into_iter().collect(),
        })
    }
}

pub struct GitGateEnvironment {
    gate_dir: PathBuf,
    real_git: PathBuf,
    policy_path: PathBuf,
    project_policy_path: PathBuf,
    effective_policy: String,
    database_dir: PathBuf,
    project_root: PathBuf,
    retired_exceptions: Vec<String>,
}

impl GitGateEnvironment {
    pub fn create(root: &Path, policy_path: &Path, policy: &mut SourcePolicy) -> Result<Self> {
        let real_git = find_executable("git").context("Git is not installed or not in PATH")?;
        policy.verify_git_url_rewrites(&real_git)?;
        let retired_exceptions = policy.resolve_exception_mirrors(&real_git)?;
        let executable = env::current_exe().context("failed to resolve the Bendis executable")?;
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("system clock is before the Unix epoch")?
            .as_nanos();
        let gate_dir =
            env::temp_dir().join(format!("bendis-git-gate-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&gate_dir).context("failed to create temporary Git gate directory")?;
        expose_git_gate(&executable, &gate_dir.join("git"))?;

        let root = root
            .canonicalize()
            .with_context(|| format!("failed to resolve project root: {}", root.display()))?;
        let project_policy_path = policy_path.canonicalize().with_context(|| {
            format!("failed to resolve source policy: {}", policy_path.display())
        })?;
        let effective_policy = toml::to_string_pretty(policy)
            .context("failed to serialize effective source policy")?;
        let policy_path = if retired_exceptions.is_empty() {
            project_policy_path.clone()
        } else {
            let path = gate_dir.join("source-policy.toml");
            fs::write(&path, &effective_policy)
                .context("failed to stage effective source policy for Git gate")?;
            path
        };
        let database_dir = root
            .join("bendis_workspace/.bender/policy-db")
            .join(policy.fingerprint());

        Ok(Self {
            gate_dir,
            real_git,
            policy_path,
            project_policy_path,
            effective_policy,
            database_dir,
            project_root: root,
            retired_exceptions,
        })
    }

    pub fn apply(&self, command: &mut Command) -> Result<()> {
        let mut paths = vec![self.gate_dir.clone()];
        if let Some(existing) = env::var_os("PATH") {
            paths.extend(env::split_paths(&existing));
        }
        let path = env::join_paths(paths).context("failed to construct Git gate PATH")?;
        command
            .env("PATH", path)
            .env("BENDIS_GIT_GATE", "1")
            .env("BENDIS_SOURCE_POLICY", &self.policy_path)
            .env("BENDIS_REAL_GIT", &self.real_git)
            .env("BENDIS_PROJECT_ROOT", &self.project_root)
            .env("BENDER_DB_DIR", &self.database_dir);
        Ok(())
    }

    pub fn commit_policy_transition(&self) -> Result<()> {
        if self.retired_exceptions.is_empty() {
            return Ok(());
        }
        fs::write(&self.project_policy_path, &self.effective_policy)
            .context("failed to commit source-policy exception retirement")
    }

    pub fn retired_exceptions(&self) -> &[String] {
        &self.retired_exceptions
    }

    pub fn database_dir(&self) -> &Path {
        &self.database_dir
    }

    pub fn verify_lfs_support_in(&self, root: &Path) -> Result<()> {
        if tree_uses_lfs(root)? {
            verify_git_lfs()?;
        }
        Ok(())
    }

    pub fn summarize_sources(
        &self,
        policy: &SourcePolicy,
        root: &Path,
    ) -> Result<SourcePolicySummary> {
        policy.summarize_tree(root, &self.real_git)
    }
}

impl Drop for GitGateEnvironment {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.gate_dir);
    }
}

#[cfg(unix)]
fn expose_git_gate(executable: &Path, gate: &Path) -> Result<()> {
    std::os::unix::fs::symlink(executable, gate).context("failed to expose the Bendis Git gate")
}

#[cfg(not(unix))]
fn expose_git_gate(executable: &Path, gate: &Path) -> Result<()> {
    fs::copy(executable, gate)
        .map(|_| ())
        .context("failed to expose the Bendis Git gate")
}

fn find_executable(name: &str) -> Option<PathBuf> {
    env::var_os("PATH")
        .into_iter()
        .flat_map(|paths| env::split_paths(&paths).collect::<Vec<_>>())
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
        .and_then(|candidate| candidate.canonicalize().ok())
}

fn pulp_repository_name(url: &str) -> Option<&str> {
    let path = url
        .strip_prefix(PULP_HTTPS_PREFIX)
        .or_else(|| url.strip_prefix(PULP_SSH_PREFIX))
        .or_else(|| url.strip_prefix(PULP_SCP_PREFIX))?;
    let repository = path.strip_suffix(".git").unwrap_or(path);
    if repository.is_empty() || repository.contains('/') {
        return None;
    }
    Some(repository)
}

fn ihep_repository_name(url: &str) -> Option<&str> {
    let path = url
        .strip_prefix(IHEP_HTTPS_PREFIX)
        .or_else(|| url.strip_prefix(IHEP_SSH_PREFIX))
        .or_else(|| url.strip_prefix(IHEP_PREFIX))?;
    let repository = path.strip_suffix(".git").unwrap_or(path);
    if repository.is_empty() || repository.contains('/') {
        return None;
    }
    Some(repository)
}

fn github_repository_identity(url: &str) -> Option<String> {
    let path = url
        .strip_prefix("https://github.com/")
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))
        .or_else(|| url.strip_prefix("git@github.com:"))?;
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut components = path.split('/');
    let owner = components.next()?;
    let repository = components.next()?;
    if owner.is_empty() || repository.is_empty() || components.next().is_some() {
        return None;
    }
    Some(format!("github.com/{owner}/{repository}"))
}

fn collect_source_summary(
    policy: &SourcePolicy,
    value: &serde_yaml::Value,
    ihep: &mut BTreeSet<String>,
    github_exceptions: &mut BTreeSet<String>,
    outside_scope: &mut BTreeSet<String>,
) -> Result<()> {
    match value {
        serde_yaml::Value::String(url) => {
            collect_source_url(policy, url, ihep, github_exceptions, outside_scope)?;
        }
        serde_yaml::Value::Sequence(values) => {
            for value in values {
                collect_source_summary(policy, value, ihep, github_exceptions, outside_scope)?;
            }
        }
        serde_yaml::Value::Mapping(values) => {
            for value in values.values() {
                collect_source_summary(policy, value, ihep, github_exceptions, outside_scope)?;
            }
        }
        serde_yaml::Value::Tagged(tagged) => {
            collect_source_summary(
                policy,
                &tagged.value,
                ihep,
                github_exceptions,
                outside_scope,
            )?;
        }
        _ => {}
    }
    Ok(())
}

fn collect_source_url(
    policy: &SourcePolicy,
    url: &str,
    ihep: &mut BTreeSet<String>,
    github_exceptions: &mut BTreeSet<String>,
    outside_scope: &mut BTreeSet<String>,
) -> Result<()> {
    if let Some(repository) = ihep_repository_name(url) {
        ihep.insert(format!("{PULP_PREFIX}{repository}"));
    } else if let Some(repository) = pulp_repository_name(url) {
        let identity = format!("{PULP_PREFIX}{repository}");
        if policy
            .exception
            .iter()
            .any(|exception| exception.repository == identity)
        {
            github_exceptions.insert(identity);
        } else {
            bail!("governed GitHub source remained after policy resolution: {identity}");
        }
    } else if let Some(identity) = github_repository_identity(url) {
        outside_scope.insert(identity);
    }
    Ok(())
}

fn collect_gitmodule_source_summary(
    policy: &SourcePolicy,
    git: &Path,
    checkouts: &Path,
    ihep: &mut BTreeSet<String>,
    github_exceptions: &mut BTreeSet<String>,
    outside_scope: &mut BTreeSet<String>,
) -> Result<()> {
    if !checkouts.is_dir() {
        return Ok(());
    }
    let mut directories = vec![checkouts.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(&directory).with_context(|| {
            format!(
                "failed to scan dependency checkout: {}",
                directory.display()
            )
        })? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                if entry.file_name() != OsStr::new(".git") {
                    directories.push(entry.path());
                }
                continue;
            }
            if !file_type.is_file() || entry.file_name() != OsStr::new(".gitmodules") {
                continue;
            }

            let content = fs::read_to_string(entry.path()).with_context(|| {
                format!(
                    "failed to read dependency submodules: {}",
                    entry.path().display()
                )
            })?;
            let repository = entry
                .path()
                .parent()
                .context("dependency .gitmodules has no parent directory")?
                .to_path_buf();
            let mut parent = None;
            for url in content.lines().filter_map(|line| {
                let (key, value) = line.split_once('=')?;
                (key.trim() == "url").then(|| value.trim())
            }) {
                let logical = if url.starts_with("./") || url.starts_with("../") {
                    let parent_url = match &parent {
                        Some(parent) => parent,
                        None => parent.insert(logical_parent_git_url_in(git, &repository)?),
                    };
                    resolve_relative_git_url(parent_url, url)?
                } else {
                    url.to_string()
                };
                let canonical = policy.canonical_git_url(&logical);
                collect_source_url(policy, &canonical, ihep, github_exceptions, outside_scope)?;
            }
        }
    }
    Ok(())
}

fn prefixes_overlap(left: &str, right: &str) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

fn git_url_rule_overlaps_policy(replacement: &str, instead_of: &str) -> bool {
    [
        PULP_HTTPS_PREFIX,
        PULP_SSH_PREFIX,
        PULP_SCP_PREFIX,
        IHEP_PREFIX,
    ]
    .iter()
    .any(|prefix| prefixes_overlap(replacement, prefix) || prefixes_overlap(instead_of, prefix))
}

fn git_url_rule_matches_policy(replacement: &str, instead_of: &str) -> bool {
    replacement == IHEP_PREFIX
        && [PULP_HTTPS_PREFIX, PULP_SSH_PREFIX, PULP_SCP_PREFIX].contains(&instead_of)
}

fn verify_git_lfs() -> Result<()> {
    let git_lfs = find_executable("git-lfs").context(
        "Git LFS 3.5.1 or newer is required for selected dependencies\n\
         install or upgrade Git LFS, then run `git lfs install`",
    )?;
    let output = Command::new(git_lfs)
        .arg("version")
        .output()
        .context("failed to query Git LFS version")?;
    let version = String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .find_map(parse_git_lfs_version)
        .context("failed to parse `git-lfs version` output")?;
    if version < MINIMUM_GIT_LFS_VERSION {
        bail!(
            "Git LFS 3.5.1 or newer is required for selected dependencies; \
             found {}.{}.{}\n\
             install or upgrade Git LFS, then run `git lfs install`",
            version.0,
            version.1,
            version.2
        );
    }
    Ok(())
}

fn tree_uses_lfs(path: &Path) -> Result<bool> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("failed to inspect {}", path.display()))?;
    if metadata.file_type().is_symlink() {
        return Ok(false);
    }
    if metadata.is_file() {
        if path.file_name() != Some(OsStr::new(".gitattributes")) {
            return Ok(false);
        }
        return Ok(fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display()))?
            .contains("filter=lfs"));
    }
    if !metadata.is_dir() {
        return Ok(false);
    }
    for entry in fs::read_dir(path).with_context(|| format!("failed to scan {}", path.display()))? {
        if tree_uses_lfs(&entry?.path())? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn parse_git_lfs_version(token: &str) -> Option<(u64, u64, u64)> {
    let mut components = token.strip_prefix("git-lfs/")?.split('.');
    Some((
        components.next()?.parse().ok()?,
        components.next()?.parse().ok()?,
        components
            .next()?
            .split(|character: char| !character.is_ascii_digit())
            .next()?
            .parse()
            .ok()?,
    ))
}

fn configured_lfs_url(git: &Path) -> Result<Option<String>> {
    let output = Command::new(git)
        .args(["config", "--get", "lfs.url"])
        .output()
        .context("failed to inspect the Git LFS URL")?;
    if output.status.success() {
        return Ok(Some(
            String::from_utf8(output.stdout)
                .context("Git LFS URL is not valid UTF-8")?
                .trim()
                .to_string(),
        ));
    }
    if output.status.code() == Some(1) {
        return Ok(None);
    }
    bail!(
        "failed to inspect the Git LFS URL: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    )
}

fn git_output(git: &Path, arguments: &[&OsStr], description: &str) -> Result<Option<String>> {
    let output = Command::new(git)
        .args(arguments)
        .output()
        .with_context(|| format!("failed to {description}"))?;
    if output.status.success() {
        return Ok(Some(
            String::from_utf8(output.stdout)
                .with_context(|| format!("{description} output is not valid UTF-8"))?
                .trim()
                .to_string(),
        ));
    }
    if output.status.code() == Some(1) {
        return Ok(None);
    }
    bail!(
        "failed to {description}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    )
}

fn logical_parent_git_url(git: &Path) -> Result<String> {
    let origin = git_output(
        git,
        &[
            OsStr::new("remote"),
            OsStr::new("get-url"),
            OsStr::new("origin"),
        ],
        "inspect the submodule parent origin",
    )?
    .context("submodule parent has no origin URL")?;

    let local_path = origin
        .strip_prefix("file://")
        .map(PathBuf::from)
        .or_else(|| {
            let path = PathBuf::from(&origin);
            if path.is_absolute() || path.starts_with(".") {
                Some(path)
            } else {
                None
            }
        });
    let Some(local_path) = local_path else {
        return Ok(origin);
    };

    git_output(
        git,
        &[
            OsStr::new("-C"),
            local_path.as_os_str(),
            OsStr::new("remote"),
            OsStr::new("get-url"),
            OsStr::new("origin"),
        ],
        "inspect the logical submodule parent source",
    )?
    .context("Bender database repository has no logical origin URL")
}

fn logical_parent_git_url_in(git: &Path, repository: &Path) -> Result<String> {
    let origin = git_output(
        git,
        &[
            OsStr::new("-C"),
            repository.as_os_str(),
            OsStr::new("remote"),
            OsStr::new("get-url"),
            OsStr::new("origin"),
        ],
        "inspect the dependency submodule parent origin",
    )?
    .context("dependency submodule parent has no origin URL")?;

    let local_path = origin
        .strip_prefix("file://")
        .map(PathBuf::from)
        .or_else(|| {
            let path = PathBuf::from(&origin);
            if path.is_absolute() || path.starts_with(".") {
                Some(path)
            } else {
                None
            }
        });
    let Some(mut local_path) = local_path else {
        return Ok(origin);
    };
    if local_path.is_relative() {
        local_path = repository.join(local_path);
    }

    git_output(
        git,
        &[
            OsStr::new("-C"),
            local_path.as_os_str(),
            OsStr::new("remote"),
            OsStr::new("get-url"),
            OsStr::new("origin"),
        ],
        "inspect the logical dependency submodule parent source",
    )?
    .context("Bender database repository has no logical origin URL")
}

fn resolve_relative_git_url(parent: &str, relative: &str) -> Result<String> {
    let (prefix, path) = if let Some(scheme) = parent.find("://") {
        let path_start = parent[scheme + 3..]
            .find('/')
            .map(|offset| scheme + 3 + offset + 1)
            .context("relative submodule parent URL has no repository path")?;
        (&parent[..path_start], &parent[path_start..])
    } else {
        let separator = parent
            .find(':')
            .context("relative submodule parent is not a supported Git URL")?;
        (&parent[..=separator], &parent[separator + 1..])
    };

    let mut components: Vec<_> = path
        .split('/')
        .filter(|component| !component.is_empty())
        .collect();
    for component in relative.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                components
                    .pop()
                    .context("relative submodule URL escapes its Git server root")?;
            }
            component => components.push(component),
        }
    }
    Ok(format!("{prefix}{}", components.join("/")))
}

fn submodule_url_overrides(policy: &SourcePolicy, git: &Path) -> Result<Vec<std::ffi::OsString>> {
    if !Path::new(".gitmodules").is_file() {
        return Ok(Vec::new());
    }
    let entries = git_output(
        git,
        &[
            OsStr::new("config"),
            OsStr::new("--file"),
            OsStr::new(".gitmodules"),
            OsStr::new("--get-regexp"),
            OsStr::new(r"^submodule\..*\.url$"),
        ],
        "inspect submodule URLs",
    )?
    .unwrap_or_default();
    let mut parsed = Vec::new();
    let mut needs_parent = false;
    for line in entries.lines().filter(|line| !line.trim().is_empty()) {
        let (key, url) = line
            .split_once(char::is_whitespace)
            .with_context(|| format!("unable to parse submodule URL: {line}"))?;
        needs_parent |= url.starts_with("./") || url.starts_with("../");
        parsed.push((key, url));
    }
    let parent = if needs_parent {
        Some(logical_parent_git_url(git)?)
    } else {
        None
    };

    let mut arguments = Vec::new();
    for (key, url) in parsed {
        let logical = if url.starts_with("./") || url.starts_with("../") {
            resolve_relative_git_url(parent.as_deref().expect("resolved parent URL"), url)?
        } else {
            url.to_string()
        };
        let canonical = policy.canonical_git_url(&logical);
        arguments.push("-c".into());
        arguments.push(format!("{key}={canonical}").into());
        if canonical != logical {
            arguments.push("-c".into());
            arguments.push(format!("url.{canonical}.insteadOf={logical}").into());
        }
    }
    Ok(arguments)
}

pub fn is_git_gate_invocation() -> bool {
    env::var_os("BENDIS_GIT_GATE").as_deref() == Some(OsStr::new("1"))
        && env::args_os()
            .next()
            .as_deref()
            .and_then(|argument| Path::new(argument).file_name())
            == Some(OsStr::new("git"))
}

pub fn run_git_gate() -> Result<()> {
    let policy_path =
        env::var_os("BENDIS_SOURCE_POLICY").context("BENDIS_SOURCE_POLICY is not set")?;
    let real_git = env::var_os("BENDIS_REAL_GIT").context("BENDIS_REAL_GIT is not set")?;
    let policy = SourcePolicy::load(Path::new(&policy_path))?;
    let mut arguments: Vec<_> = env::args_os()
        .skip(1)
        .map(|argument| policy.rewrite_git_argument(&argument))
        .collect();
    if arguments.first().and_then(|argument| argument.to_str()) == Some("lfs") {
        verify_git_lfs()?;
        if arguments.get(1).and_then(|argument| argument.to_str()) == Some("pull")
            && configured_lfs_url(Path::new(&real_git))?
                .is_some_and(|url| url.starts_with(IHEP_PREFIX))
        {
            arguments.splice(
                0..0,
                [
                    std::ffi::OsString::from("-c"),
                    std::ffi::OsString::from("lfs.sshtransfer=always"),
                ],
            );
        }
    }
    if arguments.first().and_then(|argument| argument.to_str()) == Some("submodule")
        && matches!(
            arguments.get(1).and_then(|argument| argument.to_str()),
            Some("update" | "status")
        )
    {
        let overrides = submodule_url_overrides(&policy, Path::new(&real_git))?;
        arguments.splice(0..0, overrides);
    }
    let status = Command::new(real_git)
        .args(arguments)
        .status()
        .context("failed to run real Git")?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}
