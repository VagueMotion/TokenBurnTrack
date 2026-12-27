use std::fmt;
use std::fs::OpenOptions;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::client::{Client, normalize_url};
use crate::error::SyncError;

const ACCOUNT_FILE: &str = "sync_account.json";
const MAX_DEVICE_CHARS: usize = 64;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub url: String,
    pub username: String,
    pub device: String,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub certificate: Option<String>,
}

impl fmt::Debug for Account {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Account")
            .field("url", &self.url)
            .field("username", &self.username)
            .field("device", &self.device)
            .field("connected", &self.connected())
            .field("certificate", &self.certificate)
            .finish()
    }
}

impl Account {
    pub fn load(data_dir: &Path) -> Result<Option<Account>, SyncError> {
        let path = data_dir.join(ACCOUNT_FILE);
        let text = match std::fs::read(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(file_error(&path, &e)),
        };
        serde_json::from_slice(&text)
            .map(Some)
            .map_err(|_| SyncError::File(format!("{}: invalid content", path.display())))
    }

    pub fn connected(&self) -> bool {
        self.token.is_some()
    }

    fn save(&self, data_dir: &Path) -> Result<(), SyncError> {
        let path = data_dir.join(ACCOUNT_FILE);
        let tmp = data_dir.join(format!("{ACCOUNT_FILE}.tmp"));
        std::fs::create_dir_all(data_dir)
            .and_then(|()| self.write_new(&tmp))
            .and_then(|()| std::fs::rename(&tmp, &path))
            .map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                file_error(&path, &e)
            })
    }

    fn write_new(&self, tmp: &PathBuf) -> io::Result<()> {
        match std::fs::remove_file(tmp) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(tmp)?;
        file.write_all(&serde_json::to_vec_pretty(self)?)?;
        file.sync_all()
    }
}

fn file_error(path: &Path, e: &io::Error) -> SyncError {
    SyncError::File(format!("{}: {e}", path.display()))
}

pub(crate) fn remove_token(data_dir: &Path, used: &str) -> Result<(), SyncError> {
    match Account::load(data_dir)? {
        Some(account) if account.token.as_deref() == Some(used) => Account {
            token: None,
            ..account
        }
        .save(data_dir),
        _ => Ok(()),
    }
}

pub fn connect(
    data_dir: &Path,
    url: &str,
    username: &str,
    password: &str,
    device: &str,
    trusted: Option<&str>,
) -> Result<Account, SyncError> {
    let url = normalize_url(url)?;
    let device = device.trim();
    if !(1..=MAX_DEVICE_CHARS).contains(&device.chars().count())
        || device.chars().any(char::is_control)
    {
        return Err(SyncError::InvalidDevice);
    }
    let client = Client::new(&url, "", trusted);
    if client.compatible_info()?.setup_required {
        return Err(SyncError::SetupRequired);
    }
    let username = username.trim();
    let token = client.login(username, password, device)?;
    let account = Account {
        url,
        username: username.to_owned(),
        device: device.to_owned(),
        token: Some(token),
        certificate: trusted.map(str::to_owned),
    };
    account.save(data_dir)?;
    Ok(account)
}

pub fn disconnect(data_dir: &Path) -> Result<bool, SyncError> {
    let Some(Account {
        url,
        token: Some(token),
        certificate,
        ..
    }) = Account::load(data_dir)?
    else {
        return Ok(true);
    };
    let client = Client::new(&url, &token, certificate.as_deref());
    let ended =
        client.info().is_ok() && matches!(client.logout(), Ok(()) | Err(SyncError::Unauthorized));
    remove_token(data_dir, &token)?;
    Ok(ended)
}

pub fn default_device_name() -> String {
    host_name()
        .unwrap_or_default()
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_DEVICE_CHARS)
        .collect()
}

#[cfg(windows)]
fn host_name() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

#[cfg(target_os = "linux")]
fn host_name() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/hostname").ok()
}

#[cfg(not(any(windows, target_os = "linux")))]
fn host_name() -> Option<String> {
    let out = std::process::Command::new("hostname").output().ok()?;
    String::from_utf8(out.stdout).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> Account {
        Account {
            url: "https://example.com".into(),
            username: "me".into(),
            device: "laptop".into(),
            token: Some("tbts_secret".into()),
            certificate: None,
        }
    }

    #[test]
    fn a_file_without_a_certificate_loads() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(ACCOUNT_FILE),
            r#"{"url": "https://example.com", "username": "me", "device": "laptop",
                "token": "tbts_secret"}"#,
        )
        .unwrap();
        assert_eq!(Account::load(dir.path()), Ok(Some(account())));
    }

    #[test]
    fn debug_hides_the_token() {
        let text = format!("{:?}", account());
        assert!(text.contains("connected: true") && !text.contains("tbts_secret"));
    }

    #[test]
    fn only_the_used_token_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Account::load(dir.path()), Ok(None));
        account().save(dir.path()).unwrap();
        remove_token(dir.path(), "older").unwrap();
        assert_eq!(Account::load(dir.path()), Ok(Some(account())));
        remove_token(dir.path(), "tbts_secret").unwrap();
        let left = Account::load(dir.path()).unwrap().unwrap();
        assert!(!left.connected());
        assert_eq!(left.username, "me");
    }

    #[test]
    fn invalid_content_is_not_quoted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(ACCOUNT_FILE), "\"tbts_secret\"").unwrap();
        let error = Account::load(dir.path()).unwrap_err();
        assert!(!format!("{error} {error:?}").contains("tbts_secret"));
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private_even_after_a_crash() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        for name in [ACCOUNT_FILE.to_owned(), format!("{ACCOUNT_FILE}.tmp")] {
            let path = dir.path().join(name);
            std::fs::write(&path, "old").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        account().save(dir.path()).unwrap();
        let files: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|f| f.unwrap())
            .collect();
        assert_eq!(files.len(), 1);
        assert_eq!(
            files[0].metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn device_name_fits_the_server_limit() {
        assert!(default_device_name().chars().count() <= MAX_DEVICE_CHARS);
    }
}
