use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tbt_core::PrivacyLevel;

pub const CONFIG_FILE: &str = "config.toml";
pub const DEFAULT_SYNC_INTERVAL_MINUTES: u32 = 60;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CollectorConfig {
    pub privacy: PrivacyLevel,
    pub sync_interval_minutes: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_dir: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_json_retention_days: Option<u32>,
    pub check_for_updates: bool,
    pub collect_while_closed: bool,
    pub minimize_to_tray: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub generic_jsonl: Vec<toml::Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sync: Vec<SyncTarget>,
}

/// One `[[sync]]` table: where to exchange usage with another PC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "SyncTable", into = "SyncTable")]
pub enum SyncTarget {
    Ssh {
        host: String,
        remote_command: Option<String>,
    },
    /// As written in the config; see [`SyncTarget::folder_path`].
    Folder(PathBuf),
}

impl SyncTarget {
    /// The shared folder with `~` expanded, or `None` for an SSH target.
    pub fn folder_path(&self) -> Option<PathBuf> {
        let SyncTarget::Folder(path) = self else {
            return None;
        };
        Some(match (after_home(path), std::env::home_dir()) {
            (Some(rest), Some(home)) => home.join(rest),
            _ => path.clone(),
        })
    }
}

impl fmt::Display for SyncTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SyncTarget::Ssh { host, .. } => write!(f, "ssh {host}"),
            SyncTarget::Folder(path) => write!(f, "folder {}", path.display()),
        }
    }
}

/// The rest of a path that starts with `~/`.
fn after_home(path: &Path) -> Option<&str> {
    let rest = path.to_str()?.strip_prefix('~')?;
    if rest.is_empty() {
        return Some(rest);
    }
    rest.strip_prefix(['/', '\\'])
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SyncTable {
    #[serde(skip_serializing_if = "Option::is_none")]
    ssh: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    remote_command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    folder: Option<PathBuf>,
}

impl TryFrom<SyncTable> for SyncTarget {
    type Error = &'static str;

    fn try_from(table: SyncTable) -> Result<SyncTarget, Self::Error> {
        match (table.ssh, table.folder) {
            (Some(host), None) => {
                if host.is_empty() || host.starts_with('-') {
                    return Err("`ssh` in [[sync]] must be a host such as \"me@laptop\"");
                }
                if table.remote_command.as_ref().is_some_and(|c| c.is_empty()) {
                    return Err("`remote_command` in [[sync]] must not be empty");
                }
                Ok(SyncTarget::Ssh {
                    host,
                    remote_command: table.remote_command,
                })
            }
            (None, Some(folder)) => {
                if table.remote_command.is_some() {
                    return Err("`remote_command` in [[sync]] only works with `ssh`");
                }
                if !folder.is_absolute() && after_home(&folder).is_none() {
                    return Err("`folder` in [[sync]] must be an absolute path or start with ~/");
                }
                Ok(SyncTarget::Folder(folder))
            }
            _ => Err("each [[sync]] table needs exactly one of `ssh` or `folder`"),
        }
    }
}

impl From<SyncTarget> for SyncTable {
    fn from(target: SyncTarget) -> SyncTable {
        let (ssh, remote_command, folder) = match target {
            SyncTarget::Ssh {
                host,
                remote_command,
            } => (Some(host), remote_command, None),
            SyncTarget::Folder(path) => (None, None, Some(path)),
        };
        SyncTable {
            ssh,
            remote_command,
            folder,
        }
    }
}

impl Default for CollectorConfig {
    fn default() -> CollectorConfig {
        CollectorConfig {
            privacy: PrivacyLevel::default(),
            sync_interval_minutes: DEFAULT_SYNC_INTERVAL_MINUTES,
            data_dir: None,
            raw_json_retention_days: None,
            generic_jsonl: Vec::new(),
            sync: Vec::new(),
            check_for_updates: true,
            collect_while_closed: false,
            minimize_to_tray: false,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot access config file {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid config file {}: {source}", path.display())]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("cannot serialize config: {0}")]
    Serialize(#[from] toml::ser::Error),
}

pub fn default_config_path() -> Option<PathBuf> {
    tbt_store::paths::app_dir(tbt_core::sandbox::XdgDir::Config).map(|d| d.join(CONFIG_FILE))
}

impl CollectorConfig {
    pub fn load(path: &Path) -> Result<CollectorConfig, ConfigError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(CollectorConfig::default());
            }
            Err(source) => {
                return Err(ConfigError::Io {
                    path: path.to_owned(),
                    source,
                });
            }
        };
        CollectorConfig::parse(&text).map_err(|source| ConfigError::Parse {
            path: path.to_owned(),
            source,
        })
    }

    pub fn load_default() -> Result<CollectorConfig, ConfigError> {
        match default_config_path() {
            Some(path) => CollectorConfig::load(&path),
            None => Ok(CollectorConfig::default()),
        }
    }

    pub fn parse(text: &str) -> Result<CollectorConfig, toml::de::Error> {
        toml::from_str(text)
    }

    pub fn to_toml(&self) -> Result<String, ConfigError> {
        Ok(toml::to_string_pretty(self)?)
    }

    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        let text = self.to_toml()?;
        let io = |source| ConfigError::Io {
            path: path.to_owned(),
            source,
        };
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(io)?;
        }
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        std::fs::write(&tmp, text).map_err(io)?;
        std::fs::rename(&tmp, path).map_err(io)
    }

    pub fn resolve_data_dir(&self) -> Option<PathBuf> {
        let env = std::env::var_os(tbt_store::paths::DATA_DIR_ENV).filter(|v| !v.is_empty());
        match (env, &self.data_dir) {
            (Some(dir), _) => Some(PathBuf::from(dir)),
            (None, Some(dir)) => Some(dir.clone()),
            (None, None) => tbt_store::paths::default_data_dir(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_missing_files_give_defaults() {
        assert_eq!(
            CollectorConfig::parse("").unwrap(),
            CollectorConfig::default()
        );
        let dir = tempfile::tempdir().unwrap();
        let cfg = CollectorConfig::load(&dir.path().join("nope.toml")).unwrap();
        assert_eq!(cfg.sync_interval_minutes, 60);
        assert_eq!(cfg.privacy, PrivacyLevel::MetadataOnly);
        assert!(cfg.data_dir.is_none() && cfg.raw_json_retention_days.is_none());
    }

    #[test]
    fn partial_file_keeps_other_defaults() {
        let cfg = CollectorConfig::parse(
            r#"
privacy = "truncated_preview"
raw_json_retention_days = 30

[[generic_jsonl]]
id = "mytool"
glob = "*.jsonl"
"#,
        )
        .unwrap();
        assert_eq!(cfg.privacy, PrivacyLevel::TruncatedPreview);
        assert_eq!(cfg.raw_json_retention_days, Some(30));
        assert_eq!(cfg.sync_interval_minutes, 60);
        assert_eq!(cfg.generic_jsonl.len(), 1);
        assert_eq!(cfg.generic_jsonl[0]["id"].as_str(), Some("mytool"));
    }

    #[test]
    fn rejects_bad_values() {
        assert!(CollectorConfig::parse("privacy = \"everything\"").is_err());
        assert!(CollectorConfig::parse("sync_interval_minutes = -5").is_err());
    }

    #[test]
    fn save_load_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/config.toml");
        let mut generic = toml::Table::new();
        generic.insert("id".into(), "x".into());
        let cfg = CollectorConfig {
            privacy: PrivacyLevel::Off,
            sync_interval_minutes: 15,
            data_dir: Some(dir.path().join("data")),
            raw_json_retention_days: Some(7),
            generic_jsonl: vec![toml::Value::Table(generic)],
            sync: vec![
                SyncTarget::Ssh {
                    host: "me@laptop".into(),
                    remote_command: Some("~/.local/bin/tbt-daemon".into()),
                },
                SyncTarget::Folder("~/Sync/tokenburntrack".into()),
            ],
            check_for_updates: false,
            collect_while_closed: true,
            minimize_to_tray: true,
        };
        cfg.save(&path).unwrap();
        assert_eq!(CollectorConfig::load(&path).unwrap(), cfg);
        assert!(!dir.path().join("sub/config.toml.tmp").exists());

        CollectorConfig::default().save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            ["generic_jsonl", "data_dir", "[[sync]]"]
                .iter()
                .all(|k| !text.contains(k))
        );
        assert_eq!(
            CollectorConfig::load(&path).unwrap(),
            CollectorConfig::default()
        );
    }

    #[test]
    fn sync_tables_name_one_target() {
        let cfg = CollectorConfig::parse(
            "[[sync]]\nssh = \"laptop\"\n[[sync]]\nfolder = \"~/Sync/tbt\"\n",
        )
        .unwrap();
        let names: Vec<String> = cfg.sync.iter().map(ToString::to_string).collect();
        assert_eq!(names, ["ssh laptop", "folder ~/Sync/tbt"]);
        assert_eq!(cfg.sync[0].folder_path(), None);
        assert_eq!(
            cfg.sync[1].folder_path(),
            Some(std::env::home_dir().unwrap().join("Sync/tbt"))
        );

        for (table, message) in [
            ("", "exactly one of `ssh` or `folder`"),
            ("ssh = \"a\"\nfolder = \"~/b\"", "exactly one of"),
            ("ssh = \"\"", "must be a host"),
            ("ssh = \"-oProxyCommand=x\"", "must be a host"),
            ("ssh = \"a\"\nremote_command = \"\"", "must not be empty"),
            (
                "folder = \"~/b\"\nremote_command = \"x\"",
                "only works with `ssh`",
            ),
            ("folder = \"Sync\"", "absolute path"),
            ("folder = \"~other/Sync\"", "absolute path"),
            ("host = \"a\"", "unknown field `host`"),
        ] {
            let err = CollectorConfig::parse(&format!("[[sync]]\n{table}\n")).unwrap_err();
            assert!(err.to_string().contains(message), "{table}: {err}");
        }
    }

    #[test]
    fn invalid_file_reports_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "sync_interval_minutes = \"soon\"").unwrap();
        let err = CollectorConfig::load(&path).unwrap_err();
        assert!(matches!(err, ConfigError::Parse { .. }));
        assert!(err.to_string().contains("config.toml"));
    }
}
