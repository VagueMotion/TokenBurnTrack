use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, bail};
use serde_json::{Map, Value};
use tbt_core::sandbox::XdgDir;
use tbt_store::paths;

use crate::{StatusLineAction, StatusLineArgs};

pub const PREV_FILE: &str = "claude_statusline_prev.json";
const SPOOL_HARNESS: &str = "claude_code";
const CAPTURE_BUDGET_MS: u64 = 50;

pub fn run(args: &StatusLineArgs) -> anyhow::Result<()> {
    match args.action {
        None => {
            capture();
            Ok(())
        }
        Some(StatusLineAction::Install { dry_run }) => {
            install(dry_run, &mut std::io::stdout().lock())
        }
        Some(StatusLineAction::Uninstall { dry_run }) => {
            uninstall(dry_run, &mut std::io::stdout().lock())
        }
    }
}

fn capture() {
    let mut input = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut input);
    let data_dir = resolve_data_dir();
    let prev = paths::app_dir(XdgDir::Config).map(|d| d.join(PREV_FILE));
    let mut out = std::io::stdout().lock();
    run_capture_chain(&input, data_dir.as_deref(), prev.as_deref(), &mut out);
}

fn resolve_data_dir() -> Option<PathBuf> {
    match tbt_collector::CollectorConfig::load_default() {
        Ok(config) => config.resolve_data_dir(),
        Err(_) => paths::default_data_dir(),
    }
}

fn run_capture_chain(
    input: &[u8],
    data_dir: Option<&Path>,
    prev: Option<&Path>,
    out: &mut impl Write,
) {
    if let Some(data_dir) = data_dir {
        capture_spooled(input, data_dir);
    }
    if let Some(prev) = prev {
        let _ = chain(input, prev, out);
    }
}

fn capture_spooled(input: &[u8], data_dir: &Path) {
    let spool = paths::spool_path(data_dir, SPOOL_HARNESS);
    let last = paths::spool_last_path(data_dir, SPOOL_HARNESS);
    let (tx, rx) = std::sync::mpsc::channel();
    let input_bg = input.to_vec();
    let (spool_bg, last_bg) = (spool.clone(), last.clone());
    let spawned = std::thread::Builder::new().spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            capture_line(&input_bg, &spool_bg, &last_bg)
        }));
        let _ = tx.send(result);
    });
    match spawned {
        Ok(_) => {
            let _ = rx.recv_timeout(std::time::Duration::from_millis(CAPTURE_BUDGET_MS));
        }
        Err(_) => {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                capture_line(input, &spool, &last)
            }));
        }
    }
}

fn capture_line(input: &[u8], spool: &Path, last: &Path) -> anyhow::Result<()> {
    let Ok(status) = serde_json::from_slice::<Value>(input) else {
        return Ok(());
    };
    let Some(windows) = status.get("rate_limits").and_then(Value::as_object) else {
        return Ok(());
    };
    if windows.is_empty() {
        return Ok(());
    }
    let unchanged = std::fs::read_to_string(last)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .as_ref()
        .and_then(Value::as_object)
        == Some(windows);
    if unchanged {
        return Ok(());
    }
    let mut line = Map::new();
    line.insert("v".to_owned(), Value::from(1));
    line.insert(
        "at".to_owned(),
        Value::from(jiff::Timestamp::now().to_string()),
    );
    for (key, value) in windows {
        line.insert(key.clone(), value.clone());
    }
    let text = serde_json::to_string(&Value::Object(line))?;
    if let Some(parent) = spool.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(spool)
        .with_context(|| format!("cannot open {}", spool.display()))?;
    file.write_all(format!("{text}\n").as_bytes())
        .with_context(|| format!("cannot append to {}", spool.display()))?;
    std::fs::write(last, serde_json::to_string(windows)?)
        .with_context(|| format!("cannot write {}", last.display()))?;
    Ok(())
}

fn chain(input: &[u8], prev: &Path, out: &mut impl Write) -> anyhow::Result<()> {
    let Some(saved) = std::fs::read_to_string(prev)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    else {
        return Ok(());
    };
    let Some(command) = saved.get("command").and_then(Value::as_str) else {
        return Ok(());
    };
    let command = command.trim();
    if command.is_empty() {
        return Ok(());
    }
    let mut child = shell(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("cannot run status line command {command:?}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input);
    }
    let output = child.wait_with_output()?;
    out.write_all(&output.stdout)?;
    Ok(())
}

#[cfg(unix)]
fn shell(command: &str) -> Command {
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(command);
    cmd
}

#[cfg(windows)]
fn shell(command: &str) -> Command {
    let mut cmd = Command::new("cmd");
    cmd.args(["/C", command]);
    cmd
}

fn refuse_in_flatpak(dry_run: bool) -> anyhow::Result<()> {
    if !dry_run && tbt_core::sandbox::in_flatpak() {
        bail!(
            "~/.claude is read-only inside the Flatpak; add the statusLine entry shown in the app's Settings > General to ~/.claude/settings.json yourself"
        );
    }
    Ok(())
}

pub fn install(dry_run: bool, out: &mut impl Write) -> anyhow::Result<()> {
    refuse_in_flatpak(dry_run)?;
    let home = std::env::home_dir().context("cannot determine the home directory")?;
    let config_dir =
        paths::app_dir(XdgDir::Config).context("cannot determine the config directory")?;
    install_into(&home, &config_dir, &statusline_command()?, dry_run, out)
}

fn statusline_command() -> anyhow::Result<String> {
    if tbt_core::sandbox::in_flatpak() {
        return Ok(format!(
            "flatpak run --command=tbt-daemon {} statusline",
            tbt_core::APP_ID
        ));
    }
    let exe = std::env::current_exe().context("cannot locate the tbt-daemon executable")?;
    let exe =
        std::path::absolute(&exe).with_context(|| format!("invalid path {}", exe.display()))?;
    Ok(format!("{} statusline", shell_quote(&exe)))
}

#[cfg(unix)]
fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}

#[cfg(windows)]
fn shell_quote(path: &Path) -> String {
    format!("\"{}\"", path.display().to_string().replace('"', r#"\""#))
}

fn install_into(
    home: &Path,
    config_dir: &Path,
    command: &str,
    dry_run: bool,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let claude_dir = home.join(".claude");
    let settings_path = claude_dir.join("settings.json");
    let backup_path = claude_dir.join("settings.json.bak");
    let prev_path = config_dir.join(PREV_FILE);

    let existing = match std::fs::read_to_string(&settings_path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(e).with_context(|| format!("cannot read {}", settings_path.display()));
        }
    };
    let mut settings: Map<String, Value> = match &existing {
        Some(text) => serde_json::from_str(text).with_context(|| {
            format!(
                "{} is not valid JSON; fix it and run install again",
                settings_path.display()
            )
        })?,
        None => Map::new(),
    };
    let previous = settings.get("statusLine").cloned();
    let reinstall = previous
        .as_ref()
        .and_then(|entry| entry.get("command"))
        .and_then(Value::as_str)
        == Some(command);
    let mut entry = match settings.get("statusLine") {
        Some(Value::Object(object)) => object.clone(),
        Some(_) => bail!(
            "statusLine in {} is not an object; fix it and run install again",
            settings_path.display()
        ),
        None => Map::new(),
    };
    if !entry.contains_key("type") {
        entry.insert("type".to_owned(), Value::from("command"));
    }
    entry.insert("command".to_owned(), Value::from(command));
    settings.insert("statusLine".to_owned(), Value::Object(entry));
    let contents = serde_json::to_string_pretty(&Value::Object(settings))?;
    let prev_contents = serde_json::to_string_pretty(&previous.unwrap_or(Value::Null))?;

    if dry_run {
        writeln!(out, "dry run: nothing is written")?;
        if existing.is_some() && !reinstall {
            writeln!(
                out,
                "backup {} to {}",
                settings_path.display(),
                backup_path.display()
            )?;
        }
        writeln!(out, "write {}", settings_path.display())?;
        indent(out, &contents)?;
        if !reinstall {
            writeln!(out, "write {}", prev_path.display())?;
            indent(out, &prev_contents)?;
        }
        return Ok(());
    }

    if let Some(text) = existing.as_ref().filter(|_| !reinstall) {
        std::fs::write(&backup_path, text)
            .with_context(|| format!("cannot write {}", backup_path.display()))?;
    }
    std::fs::create_dir_all(config_dir)
        .with_context(|| format!("cannot create {}", config_dir.display()))?;
    if !reinstall {
        write_atomic(&prev_path, &prev_contents)?;
    }
    std::fs::create_dir_all(&claude_dir)
        .with_context(|| format!("cannot create {}", claude_dir.display()))?;
    write_atomic(&settings_path, &contents)?;
    Ok(())
}

pub fn uninstall(dry_run: bool, out: &mut impl Write) -> anyhow::Result<()> {
    refuse_in_flatpak(dry_run)?;
    let home = std::env::home_dir().context("cannot determine the home directory")?;
    let config_dir =
        paths::app_dir(XdgDir::Config).context("cannot determine the config directory")?;
    uninstall_from(&home, &config_dir, &statusline_command()?, dry_run, out)
}

enum UninstallPlan {
    Restore(Value),
    Remove,
}

fn uninstall_from(
    home: &Path,
    config_dir: &Path,
    command: &str,
    dry_run: bool,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let claude_dir = home.join(".claude");
    let settings_path = claude_dir.join("settings.json");
    let backup_path = claude_dir.join("settings.json.bak");
    let prev_path = config_dir.join(PREV_FILE);

    let existing = match std::fs::read_to_string(&settings_path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(e).with_context(|| format!("cannot read {}", settings_path.display()));
        }
    };
    let Some(text) = existing else {
        writeln!(out, "no {} to change", settings_path.display())?;
        return Ok(());
    };
    let mut settings: Map<String, Value> = serde_json::from_str(&text).with_context(|| {
        format!(
            "{} is not valid JSON; fix it and run uninstall again",
            settings_path.display()
        )
    })?;
    let saved = std::fs::read_to_string(&prev_path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok());
    let plan = match &saved {
        Some(value) if !value.is_null() => UninstallPlan::Restore(value.clone()),
        _ => match settings.get("statusLine") {
            Some(entry) if entry.get("command").and_then(Value::as_str) == Some(command) => {
                UninstallPlan::Remove
            }
            Some(_) => {
                writeln!(
                    out,
                    "statusLine in {} was not installed by TokenBurnTrack; leaving it alone",
                    settings_path.display()
                )?;
                return Ok(());
            }
            None => {
                writeln!(
                    out,
                    "no TokenBurnTrack status line in {}",
                    settings_path.display()
                )?;
                return Ok(());
            }
        },
    };
    let contents = match plan {
        UninstallPlan::Restore(value) => {
            settings.insert("statusLine".to_owned(), value);
            serde_json::to_string_pretty(&Value::Object(settings))?
        }
        UninstallPlan::Remove => {
            settings = settings
                .into_iter()
                .filter(|(key, _)| key != "statusLine")
                .collect();
            serde_json::to_string_pretty(&Value::Object(settings))?
        }
    };

    if dry_run {
        writeln!(out, "dry run: nothing is written")?;
        writeln!(
            out,
            "backup {} to {}",
            settings_path.display(),
            backup_path.display()
        )?;
        writeln!(out, "write {}", settings_path.display())?;
        indent(out, &contents)?;
        writeln!(out, "rm -f {}", prev_path.display())?;
        return Ok(());
    }

    std::fs::write(&backup_path, text)
        .with_context(|| format!("cannot write {}", backup_path.display()))?;
    write_atomic(&settings_path, &contents)?;
    match std::fs::remove_file(&prev_path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e).with_context(|| format!("cannot remove {}", prev_path.display()));
        }
    }
    Ok(())
}

fn write_atomic(path: &Path, contents: &str) -> anyhow::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, contents).with_context(|| format!("cannot write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("cannot replace {}", path.display()))?;
    Ok(())
}

fn indent(out: &mut impl Write, text: &str) -> std::io::Result<()> {
    for line in text.lines() {
        if line.is_empty() {
            writeln!(out)?;
        } else {
            writeln!(out, "    {line}")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    const RATE_LIMITS: &str = r#"{"rate_limits":{"five_hour":{"used_percentage":23.5,"resets_at":1738425600},"seven_day":{"used_percentage":41,"resets_at":1738999999}}}"#;

    fn spool_and_last(dir: &Path) -> (PathBuf, PathBuf) {
        (
            dir.join("limits").join("claude_code.jsonl"),
            dir.join("limits").join("claude_code.last"),
        )
    }

    fn spool_lines(spool: &Path) -> Vec<Value> {
        std::fs::read_to_string(spool)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn capture_appends_only_limit_fields() {
        let dir = TempDir::new().unwrap();
        let (spool, last) = spool_and_last(dir.path());
        let input = br#"{"session_id":"abc","cwd":"/x","model":"m","transcript_path":"/t","rate_limits":{"five_hour":{"used_percentage":23.5,"resets_at":1738425600},"seven_day":{"used_percentage":41,"resets_at":1738999999}}}"#;
        capture_line(input, &spool, &last).unwrap();
        let lines = spool_lines(&spool);
        assert_eq!(lines.len(), 1);
        let line = &lines[0];
        assert_eq!(line["v"], 1);
        assert!(
            line["at"]
                .as_str()
                .unwrap()
                .parse::<jiff::Timestamp>()
                .is_ok()
        );
        assert_eq!(line["five_hour"]["used_percentage"], 23.5);
        assert_eq!(line["five_hour"]["resets_at"], 1738425600);
        assert_eq!(line["seven_day"]["resets_at"], 1738999999);
        let mut keys: Vec<&str> = line
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["at", "five_hour", "seven_day", "v"]);
        assert!(last.exists());
    }

    #[test]
    fn capture_dedups_unchanged_values() {
        let dir = TempDir::new().unwrap();
        let (spool, last) = spool_and_last(dir.path());
        capture_line(RATE_LIMITS.as_bytes(), &spool, &last).unwrap();
        capture_line(RATE_LIMITS.as_bytes(), &spool, &last).unwrap();
        assert_eq!(spool_lines(&spool).len(), 1);
    }

    #[test]
    fn capture_appends_changed_values() {
        let dir = TempDir::new().unwrap();
        let (spool, last) = spool_and_last(dir.path());
        let first =
            r#"{"rate_limits":{"five_hour":{"used_percentage":23.5,"resets_at":1738425600}}}"#;
        let second =
            r#"{"rate_limits":{"five_hour":{"used_percentage":24,"resets_at":1738425600}}}"#;
        capture_line(first.as_bytes(), &spool, &last).unwrap();
        capture_line(second.as_bytes(), &spool, &last).unwrap();
        assert_eq!(spool_lines(&spool).len(), 2);
    }

    #[test]
    fn capture_rewrites_after_corrupt_last() {
        let dir = TempDir::new().unwrap();
        let (spool, last) = spool_and_last(dir.path());
        std::fs::create_dir_all(last.parent().unwrap()).unwrap();
        std::fs::write(&last, "not json").unwrap();
        capture_line(RATE_LIMITS.as_bytes(), &spool, &last).unwrap();
        capture_line(RATE_LIMITS.as_bytes(), &spool, &last).unwrap();
        assert_eq!(spool_lines(&spool).len(), 1);
    }

    #[test]
    fn capture_ignores_missing_empty_or_garbage_rate_limits() {
        let dir = TempDir::new().unwrap();
        let (spool, last) = spool_and_last(dir.path());
        for input in [
            r#"{"session_id":"abc"}"#.to_owned(),
            r#"{"rate_limits":{}}"#.to_owned(),
            r#"{"rate_limits":null}"#.to_owned(),
            "not json at all".to_owned(),
        ] {
            capture_line(input.as_bytes(), &spool, &last).unwrap();
        }
        assert!(!spool.exists());
        assert!(!last.exists());
    }

    #[test]
    fn run_capture_chain_writes_spool_and_chains() {
        let dir = TempDir::new().unwrap();
        let prev = dir.path().join(PREV_FILE);
        std::fs::write(&prev, r#"{"type":"command","command":"echo chained"}"#).unwrap();
        let mut out = Vec::new();
        run_capture_chain(
            RATE_LIMITS.as_bytes(),
            Some(dir.path()),
            Some(&prev),
            &mut out,
        );
        assert_eq!(
            spool_lines(&dir.path().join("limits").join("claude_code.jsonl")).len(),
            1
        );
        assert_eq!(String::from_utf8(out).unwrap(), "chained\n");
    }

    #[test]
    fn chain_runs_saved_command() {
        let dir = TempDir::new().unwrap();
        let prev = dir.path().join(PREV_FILE);
        std::fs::write(&prev, r#"{"type":"command","command":"echo chained"}"#).unwrap();
        let mut out = Vec::new();
        chain(br#"{"session_id":"abc"}"#, &prev, &mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "chained\n");
    }

    #[cfg(unix)]
    #[test]
    fn chain_forwards_stdin() {
        let dir = TempDir::new().unwrap();
        let prev = dir.path().join(PREV_FILE);
        std::fs::write(&prev, r#"{"command":"cat"}"#).unwrap();
        let mut out = Vec::new();
        chain(b"hello stdin", &prev, &mut out).unwrap();
        assert_eq!(out, b"hello stdin");
    }

    #[test]
    fn chain_is_silent_without_usable_prev() {
        let dir = TempDir::new().unwrap();
        let mut out = Vec::new();
        chain(b"x", &dir.path().join("missing.json"), &mut out).unwrap();
        let prev = dir.path().join(PREV_FILE);
        std::fs::write(&prev, "not json").unwrap();
        chain(b"x", &prev, &mut out).unwrap();
        std::fs::write(&prev, r#"{"type":"command"}"#).unwrap();
        chain(b"x", &prev, &mut out).unwrap();
        std::fs::write(&prev, r#"{"command":"  "}"#).unwrap();
        chain(b"x", &prev, &mut out).unwrap();
        assert!(out.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn chain_failure_is_silent() {
        let dir = TempDir::new().unwrap();
        let prev = dir.path().join(PREV_FILE);
        std::fs::write(&prev, r#"{"command":"echo out; exit 3"}"#).unwrap();
        let mut out = Vec::new();
        chain(b"x", &prev, &mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "out\n");
    }

    fn written_settings(home: &Path) -> Value {
        serde_json::from_str(
            &std::fs::read_to_string(home.join(".claude").join("settings.json")).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn install_sets_command_and_saves_previous() {
        let home = TempDir::new().unwrap();
        let config = TempDir::new().unwrap();
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        std::fs::write(
            home.path().join(".claude").join("settings.json"),
            r#"{"theme":"dark","statusLine":{"type":"command","command":"orca"}}"#,
        )
        .unwrap();
        let mut out = Vec::new();
        install_into(
            home.path(),
            config.path(),
            "tbt statusline",
            false,
            &mut out,
        )
        .unwrap();
        let settings = written_settings(home.path());
        assert_eq!(settings["statusLine"]["command"], "tbt statusline");
        assert_eq!(settings["statusLine"]["type"], "command");
        assert_eq!(settings["theme"], "dark");
        let prev: Value =
            serde_json::from_str(&std::fs::read_to_string(config.path().join(PREV_FILE)).unwrap())
                .unwrap();
        assert_eq!(prev, json!({"type": "command", "command": "orca"}));
        assert_eq!(
            std::fs::read_to_string(home.path().join(".claude").join("settings.json.bak")).unwrap(),
            r#"{"theme":"dark","statusLine":{"type":"command","command":"orca"}}"#
        );
    }

    #[test]
    fn install_twice_keeps_the_saved_statusline_and_backup() {
        let home = TempDir::new().unwrap();
        let config = TempDir::new().unwrap();
        let original = r#"{"statusLine":{"type":"command","command":"orca"}}"#;
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        std::fs::write(home.path().join(".claude").join("settings.json"), original).unwrap();
        for _ in 0..2 {
            install_into(
                home.path(),
                config.path(),
                "tbt statusline",
                false,
                &mut Vec::new(),
            )
            .unwrap();
        }
        let prev: Value =
            serde_json::from_str(&std::fs::read_to_string(config.path().join(PREV_FILE)).unwrap())
                .unwrap();
        assert_eq!(prev, json!({"type": "command", "command": "orca"}));
        assert_eq!(
            std::fs::read_to_string(home.path().join(".claude").join("settings.json.bak")).unwrap(),
            original
        );
    }

    #[test]
    fn install_without_existing_settings_creates_it() {
        let home = TempDir::new().unwrap();
        let config = TempDir::new().unwrap();
        let mut out = Vec::new();
        install_into(
            home.path(),
            config.path(),
            "tbt statusline",
            false,
            &mut out,
        )
        .unwrap();
        let settings = written_settings(home.path());
        assert_eq!(
            settings,
            json!({"statusLine": {"type": "command", "command": "tbt statusline"}})
        );
        let prev: Value =
            serde_json::from_str(&std::fs::read_to_string(config.path().join(PREV_FILE)).unwrap())
                .unwrap();
        assert_eq!(prev, Value::Null);
        assert!(
            !home
                .path()
                .join(".claude")
                .join("settings.json.bak")
                .exists()
        );
    }

    #[test]
    fn install_dry_run_changes_nothing() {
        let home = TempDir::new().unwrap();
        let config = TempDir::new().unwrap();
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        let original = r#"{"statusLine":{"command":"orca"}}"#;
        std::fs::write(home.path().join(".claude").join("settings.json"), original).unwrap();
        let mut out = Vec::new();
        install_into(home.path(), config.path(), "tbt statusline", true, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("dry run"));
        assert!(text.contains("tbt statusline"));
        assert_eq!(
            std::fs::read_to_string(home.path().join(".claude").join("settings.json")).unwrap(),
            original
        );
        assert!(
            !home
                .path()
                .join(".claude")
                .join("settings.json.bak")
                .exists()
        );
        assert!(!config.path().join(PREV_FILE).exists());
    }

    #[test]
    fn uninstall_restores_saved_statusline() {
        let home = TempDir::new().unwrap();
        let config = TempDir::new().unwrap();
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        std::fs::write(
            home.path().join(".claude").join("settings.json"),
            r#"{"theme":"dark","statusLine":{"type":"command","command":"orca"}}"#,
        )
        .unwrap();
        install_into(
            home.path(),
            config.path(),
            "tbt statusline",
            false,
            &mut Vec::new(),
        )
        .unwrap();
        let mut out = Vec::new();
        uninstall_from(
            home.path(),
            config.path(),
            "tbt statusline",
            false,
            &mut out,
        )
        .unwrap();
        let settings = written_settings(home.path());
        assert_eq!(
            settings["statusLine"],
            json!({"type": "command", "command": "orca"})
        );
        assert_eq!(settings["theme"], "dark");
        assert!(!config.path().join(PREV_FILE).exists());
    }

    #[test]
    fn uninstall_removes_fresh_install() {
        let home = TempDir::new().unwrap();
        let config = TempDir::new().unwrap();
        install_into(
            home.path(),
            config.path(),
            "tbt statusline",
            false,
            &mut Vec::new(),
        )
        .unwrap();
        let mut out = Vec::new();
        uninstall_from(
            home.path(),
            config.path(),
            "tbt statusline",
            false,
            &mut out,
        )
        .unwrap();
        let settings = written_settings(home.path());
        assert!(settings.get("statusLine").is_none());
        assert!(!config.path().join(PREV_FILE).exists());
    }

    #[test]
    fn uninstall_leaves_foreign_statusline_alone() {
        let home = TempDir::new().unwrap();
        let config = TempDir::new().unwrap();
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        std::fs::write(
            home.path().join(".claude").join("settings.json"),
            r#"{"statusLine":{"type":"command","command":"orca"}}"#,
        )
        .unwrap();
        let mut out = Vec::new();
        uninstall_from(
            home.path(),
            config.path(),
            "tbt statusline",
            false,
            &mut out,
        )
        .unwrap();
        let settings = written_settings(home.path());
        assert_eq!(settings["statusLine"]["command"], "orca");
    }

    #[test]
    fn uninstall_without_settings_is_a_noop() {
        let home = TempDir::new().unwrap();
        let config = TempDir::new().unwrap();
        let mut out = Vec::new();
        uninstall_from(
            home.path(),
            config.path(),
            "tbt statusline",
            false,
            &mut out,
        )
        .unwrap();
        assert!(String::from_utf8(out).unwrap().contains("no "));
        assert!(!home.path().join(".claude").join("settings.json").exists());
    }
}
