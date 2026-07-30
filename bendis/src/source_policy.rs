use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::HashSet;
use std::fs;
use std::path::Path;

const POLICY_VERSION: u32 = 1;
const PULP_PREFIX: &str = "github.com/pulp-platform/";
const IHEP_PREFIX: &str = "git@code.ihep.ac.cn:heris/heris-platform/";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourcePolicy {
    pub version: u32,
    #[serde(default)]
    pub rewrite: Vec<RewriteRule>,
    #[serde(default)]
    pub exception: Vec<SourceException>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RewriteRule {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceException {
    pub repository: String,
    pub reason: String,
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
}
