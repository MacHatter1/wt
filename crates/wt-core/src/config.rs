use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{ErrorCode, StructuredError, WtError, WtResult};

pub const DEFAULT_CACHE_MAX_BYTES: u64 = 10 * 1024 * 1024 * 1024;
pub const DEFAULT_CACHE_MAX_AGE_DAYS: u64 = 14;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeConfig {
    #[serde(default)]
    pub git: GitConfig,
    #[serde(default)]
    pub cache: CacheConfig,
    #[serde(default)]
    pub files: FilesConfig,
    #[serde(default)]
    pub deps: BTreeMap<String, DependencyAdapterConfig>,
    #[serde(default)]
    pub ports: BTreeMap<String, u16>,
    #[serde(default)]
    pub services: BTreeMap<String, ServiceConfig>,
    #[serde(default)]
    pub compose: Option<ComposeConfig>,
    #[serde(default)]
    pub hooks: HooksConfig,
    #[serde(default)]
    pub commands: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitConfig {
    #[serde(default)]
    pub fsmonitor: bool,
    #[serde(default)]
    pub sparse: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheConfig {
    #[serde(default)]
    pub turbo: bool,
    #[serde(default)]
    pub sccache: bool,
    #[serde(default)]
    pub go_build: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_age_days: Option<u64>,
}

impl CacheConfig {
    pub fn effective_max_bytes(&self) -> u64 {
        self.max_bytes.unwrap_or(DEFAULT_CACHE_MAX_BYTES)
    }

    pub fn effective_max_age_days(&self) -> u64 {
        self.max_age_days.unwrap_or(DEFAULT_CACHE_MAX_AGE_DAYS)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilesConfig {
    #[serde(default)]
    pub clone: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DependencyStrategy {
    #[default]
    Auto,
    Native,
    CloneCache,
    Install,
    Skip,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DependencyAdapterConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manager: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    #[serde(default)]
    pub lock: Option<String>,
    #[serde(default)]
    pub strategy: DependencyStrategy,
    #[serde(default)]
    pub run: Option<String>,
}

impl DependencyAdapterConfig {
    pub fn resolved_manager<'a>(&'a self, key: &'a str) -> &'a str {
        self.manager.as_deref().unwrap_or(key)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceConfig {
    pub cmd: String,
    #[serde(default)]
    pub port_env: Option<String>,
    #[serde(default)]
    pub preferred_port: Option<u16>,
    #[serde(default)]
    pub health: Option<String>,
    #[serde(default)]
    pub ready_timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComposeConfig {
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HooksConfig {
    #[serde(default)]
    pub setup: Option<String>,
    #[serde(default)]
    pub teardown: Option<String>,
}

impl WorktreeConfig {
    pub fn from_toml_str(s: &str) -> WtResult<Self> {
        Ok(toml::from_str(s)?)
    }

    pub fn from_file(path: &Path) -> WtResult<Self> {
        let raw = std::fs::read_to_string(path)?;
        Self::from_toml_str(&raw)
    }

    /// Returns true if the config requests copying secret/ignored files.
    pub fn requires_secret_trust(&self, include: Option<&WorktreeInclude>) -> bool {
        !self.files.clone.is_empty() || include.is_some_and(|i| !i.patterns.is_empty())
    }

    /// Returns true if the config executes arbitrary commands/hooks or custom dep install commands.
    pub fn requires_exec_trust(&self) -> bool {
        self.hooks.setup.is_some()
            || self.hooks.teardown.is_some()
            || self.deps.values().any(|d| d.run.is_some())
            || !self.services.is_empty()
    }
}

/// Parsed `.worktreeinclude` file (gitignore-style patterns for ignored files to CoW-clone).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeInclude {
    pub patterns: Vec<String>,
}

impl WorktreeInclude {
    pub fn parse(content: &str) -> WtResult<Self> {
        let mut patterns = Vec::new();
        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            validate_relative_pattern(line)?;
            patterns.push(line.to_string());
        }
        Ok(Self { patterns })
    }

    pub fn from_file(path: &Path) -> WtResult<Self> {
        let raw = std::fs::read_to_string(path)?;
        Self::parse(&raw)
    }
}

/// Rejects absolute paths and `..` traversal in include/clone patterns.
pub fn validate_relative_pattern(pattern: &str) -> WtResult<()> {
    let trimmed = pattern.trim_start_matches('!');
    if trimmed.is_empty() {
        return Ok(());
    }
    let p = Path::new(trimmed);
    if p.is_absolute() || trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(WtError::structured(
            StructuredError::new(
                ErrorCode::PathEscape,
                format!("absolute include pattern rejected: {pattern}"),
            )
            .with_fix("use repo-relative patterns inside .worktree.toml / .worktreeinclude"),
        ));
    }
    for comp in p.components() {
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(WtError::structured(
                StructuredError::new(
                    ErrorCode::PathEscape,
                    format!("path traversal pattern rejected: {pattern}"),
                )
                .with_fix("remove '..' segments from include patterns"),
            ));
        }
    }
    Ok(())
}

/// Resolves `candidate` under `repo_root`, rejecting absolute paths, `..` traversal,
/// and symlink escapes outside `repo_root`.
pub fn ensure_contained_in_repo(repo_root: &Path, candidate: &Path) -> WtResult<PathBuf> {
    if candidate.is_absolute() {
        return Err(WtError::structured(StructuredError::new(
            ErrorCode::PathEscape,
            format!("absolute path rejected: {}", candidate.display()),
        )));
    }
    for comp in candidate.components() {
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(WtError::structured(StructuredError::new(
                ErrorCode::PathEscape,
                format!("parent traversal rejected: {}", candidate.display()),
            )));
        }
    }
    let canonical_root = std::fs::canonicalize(repo_root)?;
    let joined = canonical_root.join(candidate);
    let canonical_target = std::fs::canonicalize(&joined)?;
    if !canonical_target.starts_with(&canonical_root) {
        return Err(WtError::structured(StructuredError::new(
            ErrorCode::PathEscape,
            format!(
                "symlink escape rejected: {} resolves outside repo root",
                candidate.display()
            ),
        )));
    }
    Ok(canonical_target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_traversal_and_absolute_patterns() {
        assert!(validate_relative_pattern("../../.ssh/*").is_err());
        assert!(validate_relative_pattern("/etc/passwd").is_err());
        assert!(validate_relative_pattern("a/../b").is_err());
        assert!(validate_relative_pattern(".env*").is_ok());
        assert!(validate_relative_pattern("config/local.*").is_ok());
    }

    #[test]
    fn parse_empty_worktreeinclude() {
        let parsed = WorktreeInclude::parse("# comment\n\n  \n").unwrap();
        assert!(parsed.patterns.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape_outside_repo() {
        let outer = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let secret = outer.path().join("secret.txt");
        std::fs::write(&secret, "top-secret").unwrap();
        let link = repo.path().join(".env");
        std::os::unix::fs::symlink(&secret, &link).unwrap();

        let err = ensure_contained_in_repo(repo.path(), Path::new(".env")).unwrap_err();
        assert_eq!(err.to_structured().code, ErrorCode::PathEscape);
    }
}
