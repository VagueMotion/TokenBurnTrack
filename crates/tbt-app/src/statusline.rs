use std::path::PathBuf;

use anyhow::Context;
use serde_json::Value;

pub fn settings_path() -> Option<PathBuf> {
    std::env::home_dir().map(|home| home.join(".claude").join("settings.json"))
}

fn command_installed(text: &str) -> bool {
    let Ok(Value::Object(settings)) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    settings
        .get("statusLine")
        .and_then(|entry| entry.get("command"))
        .and_then(Value::as_str)
        .map(str::trim_end)
        .is_some_and(|command| command.contains("tbt-daemon") && command.ends_with(" statusline"))
}

pub fn capture_installed() -> bool {
    let Some(path) = settings_path() else {
        return false;
    };
    std::fs::read_to_string(path)
        .ok()
        .is_some_and(|text| command_installed(&text))
}

pub fn flatpak_snippet() -> String {
    let entry = serde_json::json!({
        "statusLine": {
            "type": "command",
            "command": format!(
                "flatpak run --command=tbt-daemon {} statusline",
                tbt_core::APP_ID
            ),
        }
    });
    serde_json::to_string_pretty(&entry).unwrap_or_default()
}

pub fn set_capture(on: bool) -> anyhow::Result<()> {
    let bin = daemon_bin()?;
    let action = if on { "install" } else { "uninstall" };
    let output = std::process::Command::new(bin)
        .args(["statusline", action])
        .output()
        .context("cannot run tbt-daemon statusline")?;
    if output.status.success() {
        return Ok(());
    }
    let detail = String::from_utf8_lossy(&output.stderr);
    match detail.trim() {
        "" => anyhow::bail!("tbt-daemon statusline {action} failed"),
        detail => anyhow::bail!("{detail}"),
    }
}

fn daemon_bin() -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe().context("cannot locate the app executable")?;
    let bin = exe.with_file_name(if cfg!(windows) {
        "tbt-daemon.exe"
    } else {
        "tbt-daemon"
    });
    if !bin.is_file() {
        anyhow::bail!(
            "tbt-daemon was not found next to the app at {}",
            bin.display()
        );
    }
    Ok(bin)
}

#[cfg(test)]
mod tests {
    use super::{command_installed, flatpak_snippet};

    #[test]
    fn command_installed_detects_tbt_statusline() {
        assert!(command_installed(
            r#"{"statusLine":{"type":"command","command":"'/usr/bin/tbt-daemon' statusline"}}"#
        ));
        assert!(command_installed(
            r#"{"statusLine":{"type":"command","command":"flatpak run --command=tbt-daemon io.VagueMotion.TokenBurnTrack statusline"}}"#
        ));
        assert!(!command_installed(
            r#"{"statusLine":{"type":"command","command":"powerline"}}"#
        ));
        assert!(!command_installed(
            r#"{"statusLine":{"type":"command","command":"bash ~/.claude/statusline"}}"#
        ));
        assert!(!command_installed(
            r#"{"statusLine":{"type":"command","command":"statusline-extra"}}"#
        ));
        assert!(!command_installed("not json"));
        assert!(!command_installed(r#"{"statusLine":"command"}"#));
    }

    #[test]
    fn flatpak_snippet_is_detected_as_installed() {
        assert!(command_installed(&flatpak_snippet()));
    }
}
