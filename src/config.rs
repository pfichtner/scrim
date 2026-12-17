use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FilesystemConfig {
    pub source: PathBuf,
    pub mountpoint: PathBuf,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub allow_symlinks: bool,
    #[serde(default = "default_true")]
    pub preserve_permissions: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FilterConfig {
    pub patterns: Vec<String>,
    #[serde(default = "default_true")]
    pub case_sensitive: bool,
    #[serde(default = "default_true")]
    pub hide_excluded_files: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ReadOnlyConfig {
    /// Paths that stay visible/readable but reject any write. Uses the same
    /// pattern semantics as `filter.patterns` (bare names match at any depth,
    /// trailing `/` marks a directory, `**` crosses separators).
    #[serde(default)]
    pub patterns: Vec<String>,
    #[serde(default = "default_true")]
    pub case_sensitive: bool,
}

// The derived `Default` would set `case_sensitive` to `false`, contradicting the
// documented default. `Config.readonly` is `#[serde(default)]`, so an omitted
// `readonly:` section must match case-sensitively, as `config show` reports.
impl Default for ReadOnlyConfig {
    fn default() -> Self {
        Self {
            patterns: Vec::new(),
            case_sensitive: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct LoggingConfig {
    #[serde(default = "default_log_level")]
    pub level: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Config {
    pub filesystem: FilesystemConfig,
    pub filter: FilterConfig,
    #[serde(default)]
    pub readonly: ReadOnlyConfig,
    #[serde(default)]
    pub logging: LoggingConfig,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config file {}", path.display()))?;
        serde_yaml::from_str(&text)
            .with_context(|| format!("failed to parse config file {}", path.display()))
    }
}

fn default_true() -> bool {
    true
}

fn default_log_level() -> String {
    "info".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_defaults_are_case_sensitive() {
        assert!(ReadOnlyConfig::default().case_sensitive);
        assert!(ReadOnlyConfig::default().patterns.is_empty());
    }

    #[test]
    fn omitted_readonly_section_keeps_case_sensitive_default() {
        // An omitted `readonly:` section must resolve to the documented default
        // (case_sensitive = true), not the derived bool default of false.
        let config: Config = serde_yaml::from_str(
            "filesystem:\n  source: /s\n  mountpoint: /m\nfilter:\n  patterns: []\n",
        )
        .unwrap();
        assert!(config.readonly.case_sensitive);
        assert!(config.readonly.patterns.is_empty());
    }
}
