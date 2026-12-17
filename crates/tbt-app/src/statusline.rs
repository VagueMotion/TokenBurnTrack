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
        .is_some_and(|command| command.trim_end().ends_with("statusline"))
}

pub fn capture_installed() -> bool {
    let Some(path) = settings_path() else {
        return false;
    };
    std::fs::read_to_string(path)
        .ok()
        .is_some_and(|text| command_installed(&text))
}

pub async fn run(action: &str) -> anyhow::Result<()> {
    if tbt_core::sandbox::in_flatpak() {
        run_portal(action).await
    } else {
        run_local(action)
    }
}

fn daemon_bin() -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe().context("cannot locate the app executable")?;
    let name = if cfg!(windows) {
        "tbt-daemon.exe"
    } else {
        "tbt-daemon"
    };
    let bin = exe.with_file_name(name);
    if !bin.is_file() {
        anyhow::bail!(
            "tbt-daemon was not found next to the app at {}",
            bin.display()
        );
    }
    Ok(bin)
}

fn run_local(action: &str) -> anyhow::Result<()> {
    let bin = daemon_bin()?;
    let output = std::process::Command::new(bin)
        .args(["statusline", action])
        .output()
        .context("cannot run tbt-daemon statusline")?;
    if output.status.success() {
        return Ok(());
    }
    let detail = String::from_utf8_lossy(&output.stderr);
    let detail = detail.trim();
    if detail.is_empty() {
        anyhow::bail!("tbt-daemon statusline failed");
    }
    anyhow::bail!("{detail}");
}

#[cfg(target_os = "linux")]
async fn run_portal(action: &str) -> anyhow::Result<()> {
    use std::collections::HashMap;
    use std::os::fd::BorrowedFd;

    use ashpd::flatpak::{Flatpak, SpawnFlags, SpawnOptions};
    use futures_lite::StreamExt;

    let portal = Flatpak::new().await?;
    let mut exits = portal.receive_spawn_exited().await?;
    let argv = [crate::background::DAEMON_COMMAND, "statusline", action];
    let pid = portal
        .spawn(
            "/",
            &argv,
            HashMap::<u32, BorrowedFd<'_>>::new(),
            HashMap::new(),
            SpawnFlags::NoNetwork | SpawnFlags::LatestVersion,
            SpawnOptions::default(),
        )
        .await?;
    while let Some((exited_pid, status)) = exits.next().await {
        if exited_pid == pid {
            if status == 0 {
                return Ok(());
            }
            anyhow::bail!("tbt-daemon statusline failed (exit {status})");
        }
    }
    anyhow::bail!("tbt-daemon statusline exited unexpectedly");
}

#[cfg(not(target_os = "linux"))]
async fn run_portal(_action: &str) -> anyhow::Result<()> {
    anyhow::bail!("running tbt-daemon through the portal is only available on Linux");
}

#[cfg(test)]
mod tests {
    use super::command_installed;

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
            r#"{"statusLine":{"type":"command","command":"statusline-extra"}}"#
        ));
        assert!(!command_installed("not json"));
        assert!(!command_installed(r#"{"statusLine":"command"}"#));
    }
}
