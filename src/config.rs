//! Optional `mementofs.toml` configuration.
//!
//! Precedence is CLI flag > environment variable > config file > default.
//! The file lives in the data directory unless `--config` points elsewhere.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::storage::{StorageConfig, SyncPolicy};

pub(crate) const CONFIG_FILE: &str = "mementofs.toml";

/// Parsed config file.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileConfig {
    #[serde(default)]
    pub daemon: DaemonConfig,
    #[serde(default)]
    pub embedder: EmbedderConfig,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DaemonConfig {
    pub log_file: Option<PathBuf>,
    /// `always` or `never`.
    pub sync_policy: Option<String>,
    pub snapshot_bytes_threshold: Option<u64>,
    pub snapshot_record_threshold: Option<u64>,
    pub snapshot_backups: Option<usize>,
    pub expiry_grace_secs: Option<i64>,
    pub lazy_search: Option<bool>,
    pub lazy_search_threshold: Option<usize>,
    pub max_nodes: Option<u64>,
    pub max_wal_bytes: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EmbedderConfig {
    /// `none`, `local` or `ollama`.
    pub backend: Option<String>,
    pub model: Option<String>,
    pub model_dir: Option<PathBuf>,
    pub url: Option<String>,
    pub dimensions: Option<usize>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ConfigError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("invalid config `{path}`: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("invalid sync_policy `{0}` (always|never)")]
    SyncPolicy(String),
}

impl FileConfig {
    /// Load a config file; `None` when it does not exist.
    pub fn load(path: &Path) -> Result<Option<Self>, ConfigError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut config: Self = toml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
        config.resolve_paths(path.parent().unwrap_or(Path::new(".")));
        Ok(Some(config))
    }

    /// Relative paths in the file resolve against the file's directory.
    fn resolve_paths(&mut self, base: &Path) {
        if let Some(log_file) = &mut self.daemon.log_file
            && log_file.is_relative()
        {
            *log_file = base.join(&*log_file);
        }
        if let Some(model_dir) = &mut self.embedder.model_dir
            && model_dir.is_relative()
        {
            *model_dir = base.join(&*model_dir);
        }
    }

    /// Apply daemon values onto a `StorageConfig`.
    pub fn apply(&self, config: &mut StorageConfig) -> Result<(), ConfigError> {
        let daemon = &self.daemon;
        if let Some(value) = daemon.snapshot_bytes_threshold {
            config.snapshot_bytes_threshold = value;
        }
        if let Some(value) = daemon.snapshot_record_threshold {
            config.snapshot_record_threshold = value;
        }
        if let Some(value) = daemon.snapshot_backups {
            config.snapshot_backups = value;
        }
        if let Some(value) = daemon.expiry_grace_secs {
            config.expiry_grace_secs = value;
        }
        if let Some(value) = daemon.lazy_search {
            config.lazy_search = value;
        }
        if let Some(value) = daemon.lazy_search_threshold {
            config.lazy_search_threshold = value;
        }
        config.max_nodes = daemon.max_nodes;
        config.max_wal_bytes = daemon.max_wal_bytes;
        if let Some(policy) = &daemon.sync_policy {
            config.sync_policy = match policy.as_str() {
                "always" => SyncPolicy::Always,
                "never" => SyncPolicy::Never,
                other => return Err(ConfigError::SyncPolicy(other.to_string())),
            };
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_full_file_and_resolves_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mementofs.toml");
        std::fs::write(
            &path,
            r#"
[daemon]
log_file = "logs/daemon.log"
sync_policy = "never"
snapshot_backups = 3
lazy_search = false
max_nodes = 1000

[embedder]
backend = "local"
model = "all-minilm-l6-v2"
model_dir = "models"
dimensions = 384
"#,
        )
        .unwrap();

        let config = FileConfig::load(&path).unwrap().unwrap();
        assert_eq!(
            config.daemon.log_file,
            Some(dir.path().join("logs/daemon.log"))
        );
        assert_eq!(config.embedder.model_dir, Some(dir.path().join("models")));
        assert_eq!(config.embedder.backend.as_deref(), Some("local"));

        let mut storage = StorageConfig::new(dir.path());
        config.apply(&mut storage).unwrap();
        assert_eq!(storage.sync_policy, SyncPolicy::Never);
        assert_eq!(storage.snapshot_backups, 3);
        assert!(!storage.lazy_search);
        assert_eq!(storage.max_nodes, Some(1000));
    }

    #[test]
    fn missing_file_is_fine_and_unknown_keys_are_not() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            FileConfig::load(&dir.path().join("absent.toml"))
                .unwrap()
                .is_none()
        );

        let path = dir.path().join("bad.toml");
        std::fs::write(&path, "[daemon]\nnot_a_setting = 1\n").unwrap();
        assert!(matches!(
            FileConfig::load(&path),
            Err(ConfigError::Parse { .. })
        ));
    }

    #[test]
    fn invalid_sync_policy_is_rejected() {
        let mut config = FileConfig::default();
        config.daemon.sync_policy = Some("sometimes".to_string());
        let mut storage = StorageConfig::new(".");
        assert!(matches!(
            config.apply(&mut storage),
            Err(ConfigError::SyncPolicy(_))
        ));
    }
}
