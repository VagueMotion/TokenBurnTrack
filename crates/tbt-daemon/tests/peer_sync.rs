//! Syncs two data directories through a fake `ssh` that runs the second daemon.
#![cfg(unix)]

use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use tbt_collector::{CollectorLock, LockAttempt};

const CLAUDE_EVENTS: usize = 204;
const CODEX_EVENTS: usize = 381;
const SSH_TARGET: &str = "[[sync]]\nssh = \"me@pc-b\"\n";
const COLUMNS: &str = "harness_id, dedup_key, ts, provider, model, input_tokens, output_tokens, \
     cache_write_5m_tokens, cache_write_1h_tokens, cache_read_tokens, reasoning_tokens, \
     cost_micros, reported_cost_micros";

fn copy_tree(from: &Path, to: &Path) {
    if from.is_dir() {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            copy_tree(&entry.path(), &to.join(entry.file_name()));
        }
    } else {
        std::fs::copy(from, to).unwrap();
    }
}

fn copy_fixtures(harness: &str, part: &str, to: &Path) {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
    for version in std::fs::read_dir(fixtures.join(harness)).unwrap() {
        copy_tree(&version.unwrap().path().join(part), &to.join(part));
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// PC A read Claude Code logs and PC B read Codex logs. `ssh me@pc-b` on A reaches B.
struct Pcs {
    dir: tempfile::TempDir,
}

impl Pcs {
    fn new() -> Pcs {
        let pcs = Pcs {
            dir: tempfile::tempdir().unwrap(),
        };
        copy_fixtures("claude_code", "projects", &pcs.path("a/claude"));
        copy_fixtures("codex", "sessions", &pcs.path("b/codex"));

        std::fs::create_dir_all(pcs.path("b/bin")).unwrap();
        symlink(
            env!("CARGO_BIN_EXE_tbt-daemon"),
            pcs.path("b/bin/tbt-daemon"),
        )
        .unwrap();
        let root = pcs.dir.path().display();
        let script = format!(
            r#"#!/bin/sh
echo "$*" >> '{root}/ssh.log'
while [ "$1" != "--" ]; do shift; done
shift
if [ "$1" != "me@pc-b" ]; then
  echo "ssh: Could not resolve hostname $1" >&2
  exit 255
fi
shift
echo "Welcome to PC B"
exec env -i PATH='{root}/b/bin':"$PATH" HOME='{root}/b/home' TBT_DATA_DIR='{root}/b/data' \
  XDG_CONFIG_HOME='{root}/b/home/.config' XDG_DATA_HOME='{root}/b/home/.local/share' sh -c "$*"
"#
        );
        std::fs::create_dir_all(pcs.path("a/bin")).unwrap();
        std::fs::write(pcs.path("a/bin/ssh"), script).unwrap();
        std::fs::set_permissions(
            pcs.path("a/bin/ssh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        pcs
    }

    fn collected() -> Pcs {
        let pcs = Pcs::new();
        pcs.ok("a", &["--once"]);
        pcs.ok("b", &["--once"]);
        assert_eq!(pcs.events("a").len(), CLAUDE_EVENTS);
        assert_eq!(pcs.events("b").len(), CODEX_EVENTS);
        pcs
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn configure(&self, pc: &str, config: &str) {
        std::fs::write(self.path(pc).join("config.toml"), config).unwrap();
    }

    fn command(&self, pc: &str, args: &[&str]) -> Command {
        let root = self.path(pc);
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut path = root.join("bin").into_os_string();
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tbt-daemon"));
        cmd.args(args)
            .arg("--config")
            .arg(root.join("config.toml"))
            .env_clear()
            .env("PATH", path)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("CLAUDE_CONFIG_DIR", root.join("claude"))
            .env("CODEX_HOME", root.join("codex"))
            .env("TBT_DATA_DIR", root.join("data"));
        cmd
    }

    fn run(&self, pc: &str, args: &[&str]) -> Output {
        self.command(pc, args).output().unwrap()
    }

    fn ok(&self, pc: &str, args: &[&str]) -> String {
        let out = self.run(pc, args);
        assert!(out.status.success(), "{out:?}");
        text(&out.stdout)
    }

    /// Every event with its tokens and cost, or nothing if there is no database yet.
    fn events(&self, pc: &str) -> Vec<String> {
        self.try_events(pc).unwrap_or_default()
    }

    fn try_events(&self, pc: &str) -> rusqlite::Result<Vec<String>> {
        let db = rusqlite::Connection::open_with_flags(
            self.path(pc).join("data/tbt.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let sql = format!("SELECT {COLUMNS} FROM usage_event ORDER BY harness_id, dedup_key");
        let mut stmt = db.prepare(&sql)?;
        let columns = stmt.column_count();
        let rows = stmt.query_map([], |r| {
            let values: Result<Vec<_>, _> = (0..columns)
                .map(|i| r.get_ref(i).map(|v| format!("{v:?}")))
                .collect();
            Ok(values?.join(" "))
        })?;
        rows.collect()
    }

    fn cost(&self, pc: &str) -> i64 {
        let db = rusqlite::Connection::open(self.path(pc).join("data/tbt.sqlite")).unwrap();
        db.query_row("SELECT sum(cost_micros) FROM usage_event", [], |r| r.get(0))
            .unwrap()
    }

    fn assert_converged(&self) {
        let events = self.events("a");
        assert_eq!(events.len(), CLAUDE_EVENTS + CODEX_EVENTS);
        assert_eq!(events, self.events("b"));
    }

    fn log(&self, pc: &str) -> String {
        std::fs::read_dir(self.path(pc).join("data/logs"))
            .unwrap()
            .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
            .collect()
    }
}

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn sync_over_ssh_gives_both_pcs_the_same_usage() {
    let pcs = Pcs::collected();
    let cost = pcs.cost("a") + pcs.cost("b");
    pcs.configure("a", SSH_TARGET);

    assert_eq!(pcs.ok("a", &["sync"]), "synced with ssh me@pc-b\n");
    pcs.assert_converged();
    assert_eq!((pcs.cost("a"), pcs.cost("b")), (cost, cost));

    pcs.ok("a", &["sync"]);
    pcs.assert_converged();
    assert_eq!((pcs.cost("a"), pcs.cost("b")), (cost, cost));
}

#[test]
fn failed_targets_fail_the_sync_command_but_not_a_run() {
    let pcs = Pcs::collected();
    let missing = pcs.path("unmounted");
    pcs.configure(
        "a",
        &format!(
            "[[sync]]\nssh = \"me@gone\"\n[[sync]]\nfolder = \"{}\"\n{SSH_TARGET}",
            missing.display()
        ),
    );
    let out = pcs.run("a", &["sync"]);
    assert!(!out.status.success());
    let stdout = text(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 3, "{stdout}");
    assert!(
        lines[0].starts_with("sync with ssh me@gone failed: ")
            && lines[0].contains("Could not resolve hostname me@gone"),
        "{stdout}"
    );
    assert!(
        lines[1].starts_with(&format!("sync with folder {} failed: ", missing.display())),
        "{stdout}"
    );
    assert_eq!(lines[2], "synced with ssh me@pc-b");
    assert!(text(&out.stderr).contains("2 of 3 sync targets failed"));
    assert!(pcs.log("a").contains("2 of 3 sync targets failed"));
    pcs.assert_converged();

    let out = pcs.run("a", &["--once"]);
    assert!(out.status.success(), "{out:?}");
    assert!(text(&out.stderr).contains("sync with ssh me@gone failed"));
}

#[test]
fn once_syncs_after_every_run_but_a_watch_run() {
    let pcs = Pcs::new();
    pcs.configure("a", SSH_TARGET);
    pcs.ok("a", &["--once", "--trigger", "watch"]);
    assert!(!pcs.path("ssh.log").exists());
    assert!(pcs.events("b").is_empty());

    let LockAttempt::Acquired(_lock) = CollectorLock::try_acquire(&pcs.path("a/data")).unwrap()
    else {
        panic!("lock should be free");
    };
    assert!(pcs.ok("a", &["--once"]).contains("busy"));
    assert_eq!(pcs.events("b").len(), CLAUDE_EVENTS);
}

#[test]
fn long_running_daemon_syncs_after_its_first_run() {
    let pcs = Pcs::new();
    pcs.ok("b", &["--once"]);
    pcs.configure("a", SSH_TARGET);
    let _daemon = KillOnDrop(
        pcs.command("a", &[])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let all = CLAUDE_EVENTS + CODEX_EVENTS;
    let deadline = Instant::now() + Duration::from_secs(60);
    while pcs.events("a").len() < all || pcs.events("b").len() < all {
        assert!(Instant::now() < deadline, "the daemon did not sync");
        std::thread::sleep(Duration::from_millis(100));
    }
    pcs.assert_converged();
}

#[test]
fn serve_prints_only_the_protocol_and_ignores_the_daemon_lock() {
    let pcs = Pcs::new();
    pcs.ok("b", &["--once"]);
    let LockAttempt::Acquired(_lock) =
        CollectorLock::try_acquire_daemon(&pcs.path("b/data")).unwrap()
    else {
        panic!("daemon lock should be free");
    };
    let mut child = pcs
        .command("b", &["sync", "serve"])
        .env("RUST_LOG", "trace")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let id = "ab".repeat(16);
    let hello = format!(r#"{{"hello":{{"protocol":1,"machine_id":"{id}","name":"PC A"}}}}"#);
    writeln!(child.stdin.take().unwrap(), "{hello}").unwrap();
    let out = child.wait_with_output().unwrap();

    assert!(!out.status.success(), "the peer hung up early");
    let stdout = text(&out.stdout);
    let lines: Vec<&str> = stdout.trim_start().lines().collect();
    assert_eq!(lines.len(), 2, "{stdout}");
    assert!(lines[0].starts_with(r#"{"hello":"#) && lines[1].starts_with(r#"{"manifest":"#));
    assert!(text(&out.stderr).contains("the connection closed early"));
    assert!(!text(&out.stderr).contains('\u{1b}'));
    assert!(pcs.log("b").contains("the connection closed early"));
}

#[test]
fn sync_without_targets_says_how_to_add_one() {
    let pcs = Pcs::new();
    let stdout = pcs.ok("a", &["sync"]);
    let config = pcs.path("a/config.toml");
    assert!(
        stdout.contains(&*config.to_string_lossy()) && stdout.contains("[[sync]]\nssh = "),
        "{stdout}"
    );
    assert!(!pcs.path("a/data").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn flatpak_syncs_with_a_folder_only() {
    let pcs = Pcs::collected();
    let shared = pcs.path("shared");
    std::fs::create_dir(&shared).unwrap();
    let config = format!("[[sync]]\nfolder = \"{}\"\n", shared.display());
    pcs.configure("a", &config);
    pcs.configure("b", &config);
    let flatpak = |pc: &str, args: &[&str]| {
        pcs.command(pc, args)
            .env("FLATPAK_ID", "io.VagueMotion.TokenBurnTrack")
            .output()
            .unwrap()
    };
    for pc in ["a", "b", "a"] {
        let out = flatpak(pc, &["sync"]);
        assert!(out.status.success(), "{out:?}");
        assert!(text(&out.stdout).starts_with("synced with folder "));
    }
    pcs.assert_converged();

    let out = flatpak("a", &["sync", "serve"]);
    assert!(!out.status.success() && out.stdout.is_empty());
    assert!(text(&out.stderr).contains("does not work inside Flatpak"));
    let out = flatpak("a", &["install", "--dry-run"]);
    assert!(!out.status.success());
    assert!(text(&out.stderr).contains("install and uninstall do not work inside Flatpak"));
}
