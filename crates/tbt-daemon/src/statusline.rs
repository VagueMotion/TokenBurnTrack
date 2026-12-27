use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, bail};
use serde_json::{Map, Value};
use tbt_core::sandbox::XdgDir;
use tbt_store::paths;

use crate::{StatusLineAction, StatusLineArgs};

pub const PREV_FILE: &str = "claude_statusline_prev.json";
pub const BACKUP_FILE: &str = "claude_settings.json.bak";
const SPOOL_HARNESS: &str = "claude_code";
const CAPTURE_BUDGET_MS: u64 = 50;

pub fn run(args: &StatusLineArgs) -> anyhow::Result<()> {
    match args.action {
        None => {
            capture(!args.no_chain);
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

fn capture(chain: bool) {
    let mut input = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut input);
    let data_dir = resolve_data_dir();
    let prev = paths::app_dir(XdgDir::Config)
        .map(|d| d.join(PREV_FILE))
        .filter(|_| chain);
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
    if command.is_empty() || is_ours(command) {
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

pub fn install(dry_run: bool, out: &mut impl Write) -> anyhow::Result<()> {
    let home = std::env::home_dir().context("cannot determine the home directory")?;
    let config_dir =
        paths::app_dir(XdgDir::Config).context("cannot determine the config directory")?;
    install_into(
        &home,
        &config_dir,
        &statusline_command()?,
        tbt_core::sandbox::in_flatpak(),
        dry_run,
        out,
    )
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
    sh_quote(&path.display().to_string())
}

#[cfg(windows)]
fn shell_quote(path: &Path) -> String {
    format!("\"{}\"", path.display().to_string().replace('"', r#"\""#))
}

fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

fn is_ours(command: &str) -> bool {
    command.contains("tbt-daemon") && command.contains("statusline")
}

fn entry_command(entry: Option<&Value>) -> Option<&str> {
    entry
        .and_then(|e| e.get("command"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|c| !c.is_empty())
}

fn side_by_side(base: &str, prev: &str) -> String {
    format!(
        r#"input=$(cat); printf '%s\n' "$input" | {base} --no-chain >/dev/null 2>&1 & printf '%s\n' "$input" | sh -c {}"#,
        sh_quote(prev)
    )
}

fn read_settings(path: &Path) -> anyhow::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

fn install_into(
    home: &Path,
    config_dir: &Path,
    base: &str,
    side_by_side_prev: bool,
    dry_run: bool,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let claude_dir = home.join(".claude");
    let settings_path = claude_dir.join("settings.json");
    let backup_path = config_dir.join(BACKUP_FILE);
    let prev_path = config_dir.join(PREV_FILE);

    let existing = read_settings(&settings_path)?;
    let mut settings: Map<String, Value> = match &existing {
        Some(text) => serde_json::from_str(text).with_context(|| {
            format!(
                "{} is not valid JSON; fix it and run install again",
                settings_path.display()
            )
        })?,
        None => Map::new(),
    };
    let current = settings.get("statusLine").cloned();
    let reinstall = entry_command(current.as_ref()).is_some_and(is_ours);
    let previous = if reinstall {
        std::fs::read_to_string(&prev_path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .filter(|v| !entry_command(Some(v)).is_some_and(is_ours))
    } else {
        current.clone()
    };
    let mut entry = match (&current, &previous) {
        (Some(Value::Object(object)), _) if !reinstall => object.clone(),
        (Some(other), _) if !reinstall => bail!(
            "statusLine in {} is not an object ({other}); fix it and run install again",
            settings_path.display()
        ),
        (_, Some(Value::Object(object))) => object.clone(),
        _ => Map::new(),
    };
    let command = match entry_command(previous.as_ref()) {
        Some(prev) if side_by_side_prev => side_by_side(base, prev),
        _ => base.to_owned(),
    };
    entry.insert("type".to_owned(), Value::from("command"));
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

    std::fs::create_dir_all(config_dir)
        .with_context(|| format!("cannot create {}", config_dir.display()))?;
    if !reinstall {
        if let Some(text) = &existing {
            write_atomic(&backup_path, text, &settings_path)?;
        }
        write_atomic(&prev_path, &prev_contents, &settings_path)?;
    }
    if existing.is_none() {
        std::fs::create_dir_all(&claude_dir)
            .with_context(|| format!("cannot create {}", claude_dir.display()))?;
    }
    write_settings(&settings_path, &contents)
}

pub fn uninstall(dry_run: bool, out: &mut impl Write) -> anyhow::Result<()> {
    let home = std::env::home_dir().context("cannot determine the home directory")?;
    let config_dir =
        paths::app_dir(XdgDir::Config).context("cannot determine the config directory")?;
    uninstall_from(&home, &config_dir, dry_run, out)
}

enum UninstallPlan {
    Restore(Value),
    Remove,
}

fn uninstall_from(
    home: &Path,
    config_dir: &Path,
    dry_run: bool,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    let settings_path = home.join(".claude").join("settings.json");
    let backup_path = config_dir.join(BACKUP_FILE);
    let prev_path = config_dir.join(PREV_FILE);

    let Some(text) = read_settings(&settings_path)? else {
        writeln!(out, "no {} to change", settings_path.display())?;
        return Ok(());
    };
    let mut settings: Map<String, Value> = serde_json::from_str(&text).with_context(|| {
        format!(
            "{} is not valid JSON; fix it and run uninstall again",
            settings_path.display()
        )
    })?;
    if !entry_command(settings.get("statusLine")).is_some_and(is_ours) {
        writeln!(
            out,
            "no TokenBurnTrack status line in {}; leaving it alone",
            settings_path.display()
        )?;
        return Ok(());
    }
    let saved = std::fs::read_to_string(&prev_path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok());
    let plan = match saved {
        Some(value) if !value.is_null() => UninstallPlan::Restore(value),
        _ => UninstallPlan::Remove,
    };
    match plan {
        UninstallPlan::Restore(value) => {
            settings.insert("statusLine".to_owned(), value);
        }
        UninstallPlan::Remove => {
            settings.remove("statusLine");
        }
    }
    let contents = serde_json::to_string_pretty(&Value::Object(settings))?;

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

    std::fs::create_dir_all(config_dir)
        .with_context(|| format!("cannot create {}", config_dir.display()))?;
    write_atomic(&backup_path, &text, &settings_path)?;
    write_settings(&settings_path, &contents)?;
    match std::fs::remove_file(&prev_path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e).with_context(|| format!("cannot remove {}", prev_path.display()));
        }
    }
    Ok(())
}

fn write_settings(path: &Path, contents: &str) -> anyhow::Result<()> {
    let replaced = match std::fs::canonicalize(path) {
        Ok(target) => write_atomic(&target, contents, &target).is_ok(),
        Err(_) if path.is_symlink() => false,
        Err(_) => write_atomic(path, contents, path).is_ok(),
    };
    if replaced {
        return Ok(());
    }
    std::fs::write(path, contents).with_context(|| format!("cannot write {}", path.display()))
}

fn write_atomic(path: &Path, contents: &str, permissions_from: &Path) -> anyhow::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let _ = std::fs::remove_file(&tmp);
    let result = write_private(&tmp, contents, permissions_from)
        .with_context(|| format!("cannot write {}", tmp.display()))
        .and_then(|()| {
            std::fs::rename(&tmp, path)
                .with_context(|| format!("cannot replace {}", path.display()))
        });
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn write_private(path: &Path, contents: &str, permissions_from: &Path) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(contents.as_bytes())?;
    match std::fs::metadata(permissions_from) {
        Ok(source) => file.set_permissions(source.permissions()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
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

    const BASE: &str = "'/opt/tbt-daemon' statusline";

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
        install_into(home.path(), config.path(), BASE, false, false, &mut out).unwrap();
        let settings = written_settings(home.path());
        assert_eq!(settings["statusLine"]["command"], BASE);
        assert_eq!(settings["statusLine"]["type"], "command");
        assert_eq!(settings["theme"], "dark");
        let prev: Value =
            serde_json::from_str(&std::fs::read_to_string(config.path().join(PREV_FILE)).unwrap())
                .unwrap();
        assert_eq!(prev, json!({"type": "command", "command": "orca"}));
        assert_eq!(
            std::fs::read_to_string(config.path().join(BACKUP_FILE)).unwrap(),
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
                BASE,
                false,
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
            std::fs::read_to_string(config.path().join(BACKUP_FILE)).unwrap(),
            original
        );
    }

    #[test]
    fn install_without_existing_settings_creates_it() {
        let home = TempDir::new().unwrap();
        let config = TempDir::new().unwrap();
        let mut out = Vec::new();
        install_into(home.path(), config.path(), BASE, false, false, &mut out).unwrap();
        let settings = written_settings(home.path());
        assert_eq!(
            settings,
            json!({"statusLine": {"type": "command", "command": BASE}})
        );
        let prev: Value =
            serde_json::from_str(&std::fs::read_to_string(config.path().join(PREV_FILE)).unwrap())
                .unwrap();
        assert_eq!(prev, Value::Null);
        assert!(!config.path().join(BACKUP_FILE).exists());
    }

    #[test]
    fn install_dry_run_changes_nothing() {
        let home = TempDir::new().unwrap();
        let config = TempDir::new().unwrap();
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        let original = r#"{"statusLine":{"command":"orca"}}"#;
        std::fs::write(home.path().join(".claude").join("settings.json"), original).unwrap();
        let mut out = Vec::new();
        install_into(home.path(), config.path(), BASE, false, true, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("dry run"));
        assert!(text.contains(BASE));
        assert_eq!(
            std::fs::read_to_string(home.path().join(".claude").join("settings.json")).unwrap(),
            original
        );
        assert!(!config.path().join(BACKUP_FILE).exists());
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
            BASE,
            false,
            false,
            &mut Vec::new(),
        )
        .unwrap();
        let mut out = Vec::new();
        uninstall_from(home.path(), config.path(), false, &mut out).unwrap();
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
            BASE,
            false,
            false,
            &mut Vec::new(),
        )
        .unwrap();
        let mut out = Vec::new();
        uninstall_from(home.path(), config.path(), false, &mut out).unwrap();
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
        uninstall_from(home.path(), config.path(), false, &mut out).unwrap();
        let settings = written_settings(home.path());
        assert_eq!(settings["statusLine"]["command"], "orca");
    }

    #[test]
    fn uninstall_without_settings_is_a_noop() {
        let home = TempDir::new().unwrap();
        let config = TempDir::new().unwrap();
        let mut out = Vec::new();
        uninstall_from(home.path(), config.path(), false, &mut out).unwrap();
        assert!(String::from_utf8(out).unwrap().contains("no "));
        assert!(!home.path().join(".claude").join("settings.json").exists());
    }

    #[test]
    fn side_by_side_install_runs_the_previous_command_on_the_host() {
        let home = TempDir::new().unwrap();
        let config = TempDir::new().unwrap();
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        std::fs::write(
            home.path().join(".claude").join("settings.json"),
            r#"{"statusLine":{"type":"command","command":"echo 'it''s orca'","padding":1}}"#,
        )
        .unwrap();
        install_into(
            home.path(),
            config.path(),
            BASE,
            true,
            false,
            &mut Vec::new(),
        )
        .unwrap();
        let settings = written_settings(home.path());
        let command = settings["statusLine"]["command"].as_str().unwrap();
        assert!(command.contains(&format!("{BASE} --no-chain")), "{command}");
        assert_eq!(settings["statusLine"]["padding"], 1);
        let output = Command::new("sh")
            .arg("-c")
            .arg(command.replace(BASE, "cat >/dev/null; true"))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout), "its orca\n");

        install_into(
            home.path(),
            config.path(),
            BASE,
            true,
            false,
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(
            written_settings(home.path())["statusLine"]["command"],
            command
        );
        uninstall_from(home.path(), config.path(), false, &mut Vec::new()).unwrap();
        assert_eq!(
            written_settings(home.path())["statusLine"]["command"],
            "echo 'it''s orca'"
        );
    }

    #[test]
    fn install_over_an_old_tbt_path_keeps_the_real_previous_statusline() {
        let home = TempDir::new().unwrap();
        let config = TempDir::new().unwrap();
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        std::fs::write(
            home.path().join(".claude").join("settings.json"),
            r#"{"statusLine":{"type":"command","command":"orca"}}"#,
        )
        .unwrap();
        install_into(
            home.path(),
            config.path(),
            BASE,
            false,
            false,
            &mut Vec::new(),
        )
        .unwrap();
        let moved = "'/new/place/tbt-daemon' statusline";
        install_into(
            home.path(),
            config.path(),
            moved,
            false,
            false,
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(
            written_settings(home.path())["statusLine"]["command"],
            moved
        );
        let prev: Value =
            serde_json::from_str(&std::fs::read_to_string(config.path().join(PREV_FILE)).unwrap())
                .unwrap();
        assert_eq!(prev, json!({"type": "command", "command": "orca"}));
    }

    #[test]
    fn chain_never_runs_a_tbt_command() {
        let dir = TempDir::new().unwrap();
        let prev = dir.path().join(PREV_FILE);
        std::fs::write(&prev, r#"{"command":"echo tbt-daemon statusline"}"#).unwrap();
        let mut out = Vec::new();
        chain(b"{}", &prev, &mut out).unwrap();
        assert!(out.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn install_and_uninstall_keep_a_private_symlinked_settings_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let config = dir.path().join("config");
        let claude = dir.path().join(".claude");
        std::fs::create_dir_all(&claude).unwrap();
        let target = dir.path().join("dotfiles.json");
        std::fs::write(&target, r#"{"env":{"KEY":"secret"}}"#).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = claude.join("settings.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let mut out = Vec::new();

        install_into(
            dir.path(),
            &config,
            "tbt-daemon statusline",
            false,
            false,
            &mut out,
        )
        .unwrap();
        assert!(link.is_symlink());
        assert!(
            std::fs::read_to_string(&target)
                .unwrap()
                .contains("tbt-daemon")
        );
        assert_eq!(mode(&target), 0o600);
        assert_eq!(mode(&config.join(BACKUP_FILE)), 0o600);
        assert_eq!(mode(&config.join(PREV_FILE)), 0o600);

        uninstall_from(dir.path(), &config, false, &mut out).unwrap();
        assert!(link.is_symlink());
        assert!(
            !std::fs::read_to_string(&target)
                .unwrap()
                .contains("tbt-daemon")
        );
        assert_eq!(mode(&target), 0o600);
        assert_eq!(mode(&config.join(BACKUP_FILE)), 0o600);
    }
}
