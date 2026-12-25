//! Exchanges usage with other PCs as day bundles, over SSH or a shared folder.

mod folder;
mod protocol;
mod ssh;

use std::cell::{Cell, OnceCell};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, anyhow, bail, ensure};
use jiff::civil::Date;
use tbt_core::PrivacyLevel;
use tbt_pricing::PriceCatalog;
use tbt_store::{DayBundle, Store, StoreError, paths};

use crate::config::SyncTarget;
use crate::lock::{CollectorLock, LockAttempt};
use crate::pipeline::Collector;

const LOCK_TIMEOUT: Duration = Duration::from_secs(60);
const SSH_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const MAX_TEXT: usize = 500;
const MAX_FAILURES: usize = 3;

/// The content hash of each day.
type Manifest = BTreeMap<Date, String>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerSyncReport {
    /// New events from all targets, including those of a target that failed later on.
    pub events_new: u64,
    /// One entry per `[[sync]]` table, in config order.
    pub targets: Vec<PeerSyncResult>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerSyncResult {
    /// For people, such as `ssh me@laptop`.
    pub target: String,
    pub error: Option<String>,
}

impl Collector {
    /// Exchanges usage with every configured target. A failure is logged and reported
    /// for its target, and the others still run.
    pub fn sync_peers(&self) -> PeerSyncReport {
        if self.config().sync.is_empty() {
            return PeerSyncReport::default();
        }
        match Local::new(self) {
            Ok(local) => sync_targets(&local, &self.config().sync),
            Err(e) => report_on(&self.config().sync, |_| Err(anyhow!("{e:#}"))),
        }
    }

    /// Answers one peer that runs [`Collector::sync_peers`] on the other end. Returns the
    /// number of new events.
    pub fn serve_sync(&self, reader: impl Read, writer: impl Write) -> anyhow::Result<u64> {
        protocol::run_server(|| Local::new(self), reader, writer)
    }
}

fn sync_targets(local: &Local<'_>, targets: &[SyncTarget]) -> PeerSyncReport {
    let report = report_on(targets, |target| match target {
        SyncTarget::Ssh {
            host,
            remote_command,
        } => ssh::sync(local, host, remote_command.as_deref()),
        SyncTarget::Folder(path) => {
            folder::sync(local, &target.folder_path().unwrap_or_else(|| path.clone()))
        }
    });
    PeerSyncReport {
        events_new: local.events_new(),
        ..report
    }
}

fn report_on(
    targets: &[SyncTarget],
    sync: impl Fn(&SyncTarget) -> anyhow::Result<()>,
) -> PeerSyncReport {
    let targets = targets
        .iter()
        .map(|target| {
            let error = sync(target).err().map(|e| format!("{e:#}"));
            match &error {
                Some(e) => tracing::warn!("sync with {target} failed: {e}"),
                None => tracing::info!("synced with {target}"),
            }
            PeerSyncResult {
                target: target.to_string(),
                error,
            }
        })
        .collect();
    PeerSyncReport {
        events_new: 0,
        targets,
    }
}

/// This PC's side of a sync run.
struct Local<'a> {
    data_dir: &'a Path,
    privacy: PrivacyLevel,
    machine_id: String,
    name: String,
    /// Takes seconds on a large database, so all targets share it.
    manifest: OnceCell<Manifest>,
    events_new: Cell<u64>,
    lock_timeout: Duration,
    ssh_program: OsString,
    ssh_timeout: Duration,
}

impl<'a> Local<'a> {
    fn new(collector: &'a Collector) -> anyhow::Result<Local<'a>> {
        let local = Local {
            data_dir: collector.data_dir(),
            privacy: collector.config().privacy,
            machine_id: machine_id(collector.data_dir())?,
            name: host_name(),
            manifest: OnceCell::new(),
            events_new: Cell::new(0),
            lock_timeout: LOCK_TIMEOUT,
            ssh_program: "ssh".into(),
            ssh_timeout: SSH_TIMEOUT,
        };
        local.prepare_store()?;
        Ok(local)
    }

    fn db_path(&self) -> PathBuf {
        paths::db_path(self.data_dir)
    }

    /// Reads use a read-only store, which neither creates nor migrates the database.
    fn prepare_store(&self) -> anyhow::Result<()> {
        let ready = self
            .store()
            .and_then(|s| Ok(s.imported_days(&self.machine_id)?));
        if ready.is_err() {
            let _lock = self.lock()?;
            Store::open(&self.db_path())?;
        }
        Ok(())
    }

    fn store(&self) -> anyhow::Result<Store> {
        Ok(Store::open_read_only(&self.db_path())?)
    }

    fn lock(&self) -> anyhow::Result<CollectorLock> {
        match CollectorLock::acquire_within(self.data_dir, self.lock_timeout) {
            Ok(LockAttempt::Acquired(lock)) => Ok(lock),
            Ok(LockAttempt::Busy) => bail!(
                "another collector run on {} kept the database busy for {} s",
                self.name,
                self.lock_timeout.as_secs()
            ),
            Err(e) => bail!("cannot lock {}: {e}", self.data_dir.display()),
        }
    }

    fn events_new(&self) -> u64 {
        self.events_new.get()
    }

    fn manifest(&self) -> anyhow::Result<&Manifest> {
        if let Some(manifest) = self.manifest.get() {
            return Ok(manifest);
        }
        let manifest = self.store()?.day_manifest(self.privacy)?;
        Ok(self.manifest.get_or_init(|| manifest))
    }

    fn export(&self, store: &Store, day: Date) -> anyhow::Result<DayBundle> {
        Ok(store.export_day(&self.machine_id, day, self.privacy)?)
    }

    /// The days of a peer that were not imported yet or have changed since.
    fn missing_days(&self, machine_id: &str, theirs: &Manifest) -> anyhow::Result<BTreeSet<Date>> {
        let have = self.store()?.imported_days(machine_id)?;
        Ok(theirs
            .iter()
            .filter(|(day, hash)| have.get(day) != Some(hash))
            .map(|(day, _)| *day)
            .collect())
    }

    /// Imports one day under the collector lock. The outer error means that no day can be
    /// imported at the moment, the inner one is about this bundle.
    fn import(&self, bundle: DayBundle) -> anyhow::Result<Result<(), StoreError>> {
        let _lock = self.lock()?;
        let mut store = Store::open(&self.db_path())?;
        let catalog = match PriceCatalog::load(store.model_prices()?) {
            Ok(catalog) => catalog,
            Err(e) => {
                tracing::warn!("price catalog unusable, synced events stay unpriced: {e}");
                PriceCatalog::load(Vec::new())?
            }
        };
        let imported = store.import_day(bundle, |e| catalog.apply(e), self.privacy);
        Ok(imported.map(|n| self.events_new.set(self.events_new.get() + n as u64)))
    }
}

fn check_peer(
    local: &Local<'_>,
    protocol: u32,
    machine_id: &str,
    name: &str,
) -> anyhow::Result<()> {
    let name = clean(name);
    if protocol != protocol::PROTOCOL {
        let outdated = if protocol < protocol::PROTOCOL {
            &name
        } else {
            &local.name
        };
        bail!(
            "{name} and {} run incompatible versions of TokenBurnTrack; update it on {outdated}",
            local.name
        );
    }
    ensure!(
        is_machine_id(machine_id),
        "{name} sent an invalid machine id"
    );
    ensure!(
        machine_id != local.machine_id,
        "{name} has the same machine id as {}; one system seems to be a clone of the other and \
         needs a new machine id",
        local.name
    );
    Ok(())
}

/// The store trusts the id in a bundle, so it must be the one its sender goes by.
fn check_bundle(bundle: &DayBundle, machine_id: &str) -> anyhow::Result<()> {
    ensure!(
        bundle.machine_id == machine_id,
        "{} carries the machine id of another PC",
        bundle.day
    );
    ensure!(is_hash(&bundle.hash), "{} has an invalid hash", bundle.day);
    Ok(())
}

/// Machine ids become directory names and prefixes of stored ids.
fn is_machine_id(id: &str) -> bool {
    id.len() == 32 && is_lower_hex(id)
}

fn is_hash(hash: &str) -> bool {
    (1..=128).contains(&hash.len()) && is_lower_hex(hash)
}

fn is_lower_hex(text: &str) -> bool {
    text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Makes text from another PC safe to log and print.
fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(MAX_TEXT)
        .collect()
}

fn fail_if_any(failed: Vec<String>) -> anyhow::Result<()> {
    if failed.is_empty() {
        return Ok(());
    }
    let mut text = failed[..failed.len().min(MAX_FAILURES)].join("; ");
    if failed.len() > MAX_FAILURES {
        text = format!("{text}; and {} more", failed.len() - MAX_FAILURES);
    }
    bail!(text)
}

/// Stable for one data directory on one system, and different on a copy of either.
fn machine_id(data_dir: &Path) -> anyhow::Result<String> {
    let os_id = os_machine_id()
        .map_err(|e| anyhow!("cannot read the operating system's machine id: {e:#}"))?;
    let data_dir = std::fs::create_dir_all(data_dir)
        .and_then(|()| data_dir.canonicalize())
        .map_err(|e| anyhow!("cannot open data directory {}: {e}", data_dir.display()))?;
    Ok(tbt_store::machine_id(&os_id, &data_dir))
}

fn os_machine_id() -> anyhow::Result<String> {
    let id = if cfg!(target_os = "macos") {
        let out = output("ioreg", &["-rd1", "-c", "IOPlatformExpertDevice"])?;
        value_of(&out, "IOPlatformUUID").map(str::to_owned)
    } else if cfg!(windows) {
        let key = r"HKLM\SOFTWARE\Microsoft\Cryptography";
        let out = output("reg", &["query", key, "/v", "MachineGuid", "/reg:64"])?;
        value_of(&out, "MachineGuid").map(str::to_owned)
    } else {
        let id = std::fs::read_to_string("/etc/machine-id").context("/etc/machine-id")?;
        Some(id.trim().to_owned())
    };
    // systemd writes "uninitialized" until the first boot is complete.
    id.filter(|id| !id.is_empty() && id != "uninitialized")
        .context("it is not set")
}

/// The last word of the line about `key` in the output of `ioreg` or `reg`.
fn value_of<'a>(output: &'a str, key: &str) -> Option<&'a str> {
    let line = output.lines().find(|l| l.contains(key))?;
    let value = line.split_whitespace().last()?.trim_matches('"');
    (!value.contains(key)).then_some(value)
}

/// Only for display.
fn host_name() -> String {
    let name = if cfg!(target_os = "macos") {
        output("scutil", &["--get", "ComputerName"]).ok()
    } else if cfg!(windows) {
        std::env::var("COMPUTERNAME").ok()
    } else {
        std::fs::read_to_string("/proc/sys/kernel/hostname").ok()
    };
    name.map(|n| clean(n.trim()))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "unnamed PC".into())
}

fn output(program: &str, args: &[&str]) -> anyhow::Result<String> {
    let out = command(program.as_ref())
        .args(args)
        .output()
        .with_context(|| format!("cannot run {program}"))?;
    ensure!(out.status.success(), "{program} failed: {}", out.status);
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn command(program: &OsStr) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, pipe};
    use std::thread;

    use serde_json::json;
    use tbt_core::{HarnessId, SessionUpsert, UsageEvent};

    use super::protocol::{Connection, run_client, run_server};
    use super::*;
    use crate::config::CollectorConfig;
    use crate::registry::Registry;

    const DAYS: [&str; 3] = ["2026-12-01", "2026-12-02", "2026-12-03"];

    struct Pc {
        dir: tempfile::TempDir,
        collector: Collector,
    }

    impl Pc {
        /// A PC that read one event on each day.
        fn new(prefix: &str, days: &[&str]) -> Pc {
            let pc = Pc::empty();
            for day in days {
                pc.read(&format!("{prefix}-{day}"), day, 100);
            }
            pc
        }

        fn empty() -> Pc {
            let dir = tempfile::tempdir().unwrap();
            let collector = collector_at(dir.path());
            Pc { dir, collector }
        }

        fn read(&self, key: &str, day: &str, input_tokens: u64) {
            let mut store = Store::open(&self.collector.db_path()).unwrap();
            let catalog = PriceCatalog::load(Vec::new()).unwrap();
            let ts = format!("{day}T10:00:00Z").parse().unwrap();
            let event = UsageEvent {
                harness: HarnessId::CODEX,
                dedup_key: key.into(),
                session_ext_id: key.into(),
                ts,
                provider: "openai".into(),
                model: "m".into(),
                input_tokens,
                output_tokens: 1,
                cache_write_5m_tokens: 0,
                cache_write_1h_tokens: 0,
                cache_read_tokens: 0,
                reasoning_tokens: 0,
                reported_cost: None,
                project_path: None,
                git_branch: None,
                raw: None,
            };
            let mut tx = store
                .begin_source_tx(&HarnessId::CODEX, Path::new("/log"))
                .unwrap();
            let project = tx.upsert_project(None).unwrap();
            let session = SessionUpsert {
                started_at: Some(ts),
                ended_at: Some(ts),
                ..SessionUpsert::new(HarnessId::CODEX, key)
            };
            tx.upsert_session(&session, project).unwrap();
            tx.insert_events(&[catalog.apply(event)]).unwrap();
            tx.commit().unwrap();
        }

        fn local(&self) -> Local<'_> {
            Local::new(&self.collector).unwrap()
        }

        fn keys(&self) -> Vec<String> {
            let db = rusqlite::Connection::open(self.collector.db_path()).unwrap();
            let mut stmt = db
                .prepare("SELECT dedup_key FROM usage_event ORDER BY dedup_key")
                .unwrap();
            let keys = stmt.query_map([], |r| r.get(0)).unwrap();
            keys.map(Result::unwrap).collect()
        }
    }

    fn collector_at(dir: &Path) -> Collector {
        Collector::new(
            dir.to_owned(),
            Registry::new(Vec::new()),
            CollectorConfig::default(),
        )
    }

    /// Runs a client on `a` against a server on `b`, which first prints `banner`. The
    /// client's connection breaks after `limit` bytes.
    fn sync_over_pipes(
        a: &Pc,
        b: &Pc,
        banner: &str,
        limit: u64,
    ) -> (anyhow::Result<u64>, anyhow::Result<u64>) {
        let (server_in, client_out) = pipe().unwrap();
        let (client_in, mut server_out) = pipe().unwrap();
        thread::scope(|s| {
            let server = s.spawn(move || {
                server_out.write_all(banner.as_bytes()).unwrap();
                b.collector.serve_sync(server_in, server_out)
            });
            let local = a.local();
            let mut conn = Connection::new(client_in.take(limit), client_out);
            let result = run_client(&local, &mut conn);
            drop(conn);
            (result.map(|()| local.events_new()), server.join().unwrap())
        })
    }

    fn sync_ok(a: &Pc, b: &Pc) -> (u64, u64) {
        let (client, server) = sync_over_pipes(a, b, "", u64::MAX);
        (client.unwrap(), server.unwrap())
    }

    /// A client on `pc` against a peer that sends exactly these lines.
    fn client_against(pc: &Pc, lines: &[serde_json::Value]) -> String {
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        let mut conn = Connection::new(Cursor::new(text), Vec::new());
        format!("{:#}", run_client(&pc.local(), &mut conn).unwrap_err())
    }

    fn hello(machine_id: &str) -> serde_json::Value {
        json!({"hello": {"protocol": 1, "machine_id": machine_id, "name": "other"}})
    }

    fn peer_id() -> String {
        "ab".repeat(16)
    }

    #[test]
    fn one_connection_syncs_both_directions() {
        let a = Pc::new("a", &DAYS);
        let b = Pc::new("b", &DAYS[..2]);
        assert_eq!(sync_ok(&a, &b), (2, 3));
        assert_eq!(a.keys().len(), 5);
        assert_eq!(a.keys(), b.keys());

        assert_eq!(sync_ok(&a, &b), (0, 0));
        assert_eq!(sync_ok(&b, &a), (0, 0));
        b.read("b-late", DAYS[0], 1);
        assert_eq!(sync_ok(&a, &b), (1, 0));
    }

    #[test]
    fn interrupted_sync_is_resumed() {
        let a = Pc::empty();
        let b = Pc::new("b", &DAYS);
        let mut seen = BTreeSet::new();
        for limit in (100..).step_by(100) {
            let (client, _) = sync_over_pipes(&a, &b, "", limit);
            seen.insert(a.keys().len());
            if client.is_ok() {
                break;
            }
            // The other direction is not affected by what this one lost.
            assert_eq!(b.keys().len(), 3);
        }
        assert_eq!(seen, BTreeSet::from([0, 1, 2, 3]));
        assert_eq!(a.keys(), b.keys());
        assert_eq!(sync_ok(&a, &b), (0, 0));
    }

    #[test]
    fn a_login_banner_is_skipped() {
        let a = Pc::new("a", &DAYS);
        let b = Pc::empty();
        let banner = "Welcome to b\n\n{\"motd\": 1}\n42\n\u{1b}]0;no line break\u{7}";
        let (client, server) = sync_over_pipes(&a, &b, banner, u64::MAX);
        assert_eq!((client.unwrap(), server.unwrap()), (0, 3));

        let endless = vec![json!("x".repeat(1000)); 1100];
        assert!(client_against(&a, &endless).contains("no TokenBurnTrack"));
    }

    #[test]
    fn simultaneous_syncs_count_everything_once() {
        let a = Pc::new("a", &DAYS);
        let b = Pc::new("b", &DAYS);
        thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| sync_ok(&a, &b));
                s.spawn(|| sync_ok(&b, &a));
            }
        });
        assert_eq!(a.keys().len(), 6);
        assert_eq!(a.keys(), b.keys());
    }

    #[test]
    fn server_sends_no_day_before_it_has_read_everything() {
        let pc = Pc::new("a", &DAYS);
        let request = format!(
            "{}\n{}\n",
            hello(&peer_id()),
            json!({"want": {"days": DAYS}})
        );
        let mut out = Vec::new();
        let error = pc
            .collector
            .serve_sync(request.as_bytes(), &mut out)
            .unwrap_err();
        assert!(error.to_string().contains("closed early"), "{error}");
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("\"manifest\""), "{out}");
        assert!(!out.contains("\"bundle\""), "{out}");
    }

    #[test]
    fn equal_machine_ids_are_an_error_on_both_sides() {
        let a = Pc::new("a", &DAYS);
        let clone = Pc {
            dir: tempfile::tempdir().unwrap(),
            collector: collector_at(a.dir.path()),
        };
        let (client, server) = sync_over_pipes(&a, &clone, "", u64::MAX);
        for result in [client, server] {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("same machine id"), "{error}");
        }
    }

    #[test]
    fn a_misbehaving_peer_is_refused() {
        let pc = Pc::new("a", &DAYS[..1]);
        let id = peer_id();
        let day = DAYS[0];
        let manifest = json!({"manifest": {"days": {day: "00"}}});
        let bundle = |machine_id: &str, day: &str, hash: &str| {
            json!({"bundle": {"machine_id": machine_id, "day": day, "hash": hash,
                              "sessions": [], "events": [], "messages": {}}})
        };
        for (lines, expected) in [
            (vec![hello("../../etc")], "invalid machine id"),
            (vec![hello(&id.to_uppercase())], "invalid machine id"),
            (
                vec![hello(&id), json!({"end": {}})],
                "did not send its days",
            ),
            (vec![hello(&id), json!("nonsense")], "unreadable message"),
            (
                vec![
                    hello(&id),
                    manifest.clone(),
                    bundle(&"cd".repeat(16), day, "00"),
                ],
                "machine id of another PC",
            ),
            (
                vec![hello(&id), manifest.clone(), bundle(&id, day, "../x")],
                "invalid hash",
            ),
            (
                vec![hello(&id), manifest.clone(), bundle(&id, DAYS[1], "00")],
                "unasked",
            ),
            (vec![hello(&id), manifest.clone()], "closed early"),
            (
                vec![
                    hello(&id),
                    json!({"error": {"message": "disk\u{1b}[31m full"}}),
                ],
                "the other PC reported: disk[31m full",
            ),
        ] {
            let error = client_against(&pc, &lines);
            assert!(error.contains(expected), "{expected}: {error}");
        }
        assert_eq!(pc.keys().len(), 1);
    }

    #[test]
    fn a_protocol_mismatch_names_the_pc_to_update() {
        let pc = Pc::empty();
        let own = pc.local().name;
        let with = |protocol: u32| json!({"hello": {"protocol": protocol, "machine_id": peer_id(), "name": "laptop"}});
        let error = client_against(&pc, &[with(0)]);
        assert!(error.ends_with("update it on laptop"), "{error}");
        let error = client_against(&pc, &[with(2)]);
        assert!(error.ends_with(&format!("update it on {own}")), "{error}");

        let mut out = Vec::new();
        let request = format!("{}\n", with(2));
        pc.collector
            .serve_sync(request.as_bytes(), &mut out)
            .unwrap_err();
        let out = String::from_utf8(out).unwrap();
        assert!(out.starts_with("\n{\"hello\":"), "{out}");
        assert!(out.contains("incompatible versions"), "{out}");
    }

    #[test]
    fn a_refused_day_does_not_stop_the_others() {
        let a = Pc::new("a", &DAYS);
        a.read("huge", DAYS[1], 2_000_000_000_000);
        let b = Pc::new("b", &DAYS[..1]);

        let (client, server) = sync_over_pipes(&a, &b, "", u64::MAX);
        assert!(server.unwrap_err().to_string().starts_with(DAYS[1]));
        let error = client.unwrap_err().to_string();
        assert!(
            error.contains("the other PC reported: 2026-12-02"),
            "{error}"
        );
        assert_eq!(b.keys().len(), 3);
        assert_eq!(a.keys().len(), 5);

        let (client, server) = sync_over_pipes(&b, &a, "", u64::MAX);
        assert!(client.unwrap_err().to_string().starts_with(DAYS[1]));
        assert_eq!(server.unwrap(), 0);
    }

    #[test]
    fn a_busy_database_is_an_error_for_both() {
        let a = Pc::new("a", &DAYS);
        let b = Pc::empty();
        b.local();
        let LockAttempt::Acquired(_lock) = CollectorLock::try_acquire(b.dir.path()).unwrap() else {
            panic!("the lock should be free");
        };
        let (server_in, client_out) = pipe().unwrap();
        let (client_in, server_out) = pipe().unwrap();
        thread::scope(|s| {
            let b = &b;
            s.spawn(move || {
                let local = || {
                    Ok(Local {
                        lock_timeout: Duration::from_millis(20),
                        ..b.local()
                    })
                };
                let error = run_server(local, server_in, server_out).unwrap_err();
                assert!(error.to_string().contains("busy"), "{error}");
            });
            let error =
                run_client(&a.local(), &mut Connection::new(client_in, client_out)).unwrap_err();
            assert!(
                error.to_string().contains("kept the database busy"),
                "{error}"
            );
        });
    }

    #[test]
    fn an_older_database_is_migrated_first() {
        let a = Pc::new("a", &DAYS);
        rusqlite::Connection::open(a.collector.db_path())
            .unwrap()
            .execute_batch(
                "DROP TABLE sync_peer_day;
                 DROP INDEX ix_message_local_ts;
                 ALTER TABLE message DROP COLUMN imported;
                 PRAGMA user_version = 3;",
            )
            .unwrap();
        assert_eq!(sync_ok(&a, &Pc::new("b", &DAYS)), (3, 3));
    }

    #[test]
    fn machine_id_depends_on_the_data_directory() {
        let dir = tempfile::tempdir().unwrap();
        let id = |name: &str| machine_id(&dir.path().join(name)).unwrap();
        assert!(is_machine_id(&id("a")));
        assert_eq!(id("a"), id("b/../a"));
        assert_ne!(id("a"), id("b"));
    }

    #[test]
    fn os_ids_are_found_in_command_output() {
        let ioreg = "+-o J314sAP  <class IOPlatformExpertDevice>\n    {\n      \"IOPlatformUUID\" = \"0A1B-2C\"\n    }\n";
        assert_eq!(value_of(ioreg, "IOPlatformUUID"), Some("0A1B-2C"));
        let reg = "\r\nHKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Cryptography\r\n    MachineGuid    REG_SZ    3d-4e\r\n\r\n";
        assert_eq!(value_of(reg, "MachineGuid"), Some("3d-4e"));
        assert_eq!(value_of("MachineGuid", "MachineGuid"), None);
        assert_eq!(value_of("", "MachineGuid"), None);
    }

    #[cfg(unix)]
    mod with_fake_ssh {
        use std::fs::File;
        use std::process::Stdio;
        use std::time::Instant;

        use super::*;

        /// Written by a child process: a file this process has open for writing could be
        /// inherited by a child of another test, and then cannot be run.
        fn script(dir: &Path, body: &str) -> OsString {
            let path = dir.join("fake-ssh");
            let mut sh = Command::new("sh")
                .args(["-c", "cat > \"$0\" && chmod +x \"$0\""])
                .arg(&path)
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = sh.stdin.take().unwrap();
            write!(stdin, "#!/bin/sh\n{body}\n").unwrap();
            drop(stdin);
            assert!(sh.wait().unwrap().success());
            path.into()
        }

        fn ssh_target() -> SyncTarget {
            SyncTarget::Ssh {
                host: "me@laptop".into(),
                remote_command: None,
            }
        }

        fn sync(pc: &Pc, body: &str, targets: &[SyncTarget], timeout: Duration) -> PeerSyncReport {
            let local = Local {
                ssh_program: script(pc.dir.path(), body),
                ssh_timeout: timeout,
                ..pc.local()
            };
            sync_targets(&local, targets)
        }

        fn error_of(report: &PeerSyncReport) -> &str {
            report.targets[0].error.as_deref().unwrap()
        }

        const LONG: Duration = Duration::from_secs(60);

        #[test]
        fn syncs_through_the_child_process() {
            let a = Pc::new("a", &DAYS);
            let b = Pc::new("b", &DAYS);
            let dir = a.dir.path().to_owned();
            let fifos = [dir.join("up"), dir.join("down")];
            let made = Command::new("mkfifo").args(&fifos).status().unwrap();
            assert!(made.success());
            let body = format!(
                "cd '{}'\necho \"$@\" > args\necho Welcome\ncat down &\nexec cat > up",
                dir.display()
            );
            let report = thread::scope(|s| {
                let server = s.spawn(|| {
                    let reader = File::open(&fifos[0]).unwrap();
                    let writer = File::options().write(true).open(&fifos[1]).unwrap();
                    b.collector.serve_sync(reader, writer).unwrap()
                });
                let report = sync(&a, &body, &[ssh_target()], LONG);
                assert_eq!(report.targets[0].error, None);
                assert_eq!(server.join().unwrap(), 3);
                report
            });
            assert_eq!(report.events_new, 3);
            assert_eq!(report.targets[0].target, "ssh me@laptop");
            assert_eq!(a.keys(), b.keys());
            assert_eq!(
                std::fs::read_to_string(dir.join("args")).unwrap().trim(),
                "-T -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=15 \
                 -o ServerAliveCountMax=2 -o ControlMaster=no -o ControlPath=none \
                 -- me@laptop tbt-daemon sync serve"
            );
        }

        #[test]
        fn an_unreachable_target_does_not_stop_the_others() {
            let a = Pc::new("a", &DAYS);
            let folder = tempfile::tempdir().unwrap();
            let report = sync(
                &a,
                "echo 'ssh: connect to host laptop port 22: No route to host' >&2\nexit 255",
                &[ssh_target(), SyncTarget::Folder(folder.path().to_owned())],
                LONG,
            );
            let error = error_of(&report);
            assert!(error.contains("No route to host"), "{error}");
            assert_eq!(report.targets[1].error, None);
            let own = folder.path().join(a.local().machine_id);
            assert_eq!(std::fs::read_dir(own).unwrap().count(), 4);
        }

        #[test]
        fn a_missing_program_is_explained() {
            let a = Pc::empty();
            let report = sync(
                &a,
                "echo 'sh: tbt-daemon: command not found' >&2\nexit 127",
                &[ssh_target()],
                LONG,
            );
            assert!(error_of(&report).contains("set remote_command"));

            let local = Local {
                ssh_program: a.dir.path().join("no-ssh").into(),
                ..a.local()
            };
            let report = sync_targets(&local, &[ssh_target()]);
            assert!(error_of(&report).contains("cannot run"));
        }

        #[test]
        fn noise_on_stderr_does_not_block() {
            let a = Pc::empty();
            let body = "head -c 1000000 /dev/zero | tr '\\0' 'x' >&2\necho >&2\necho last >&2";
            let report = sync(&a, body, &[ssh_target()], LONG);
            assert!(
                error_of(&report).ends_with("; last"),
                "{}",
                error_of(&report)
            );
        }

        fn assert_gone(pid_file: &Path) {
            let pid = std::fs::read_to_string(pid_file).unwrap();
            let status = Command::new("kill")
                .args(["-0", pid.trim()])
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(!status.success(), "process {pid} still exists");
        }

        #[test]
        fn a_hung_child_is_killed_at_the_deadline() {
            let a = Pc::new("a", &DAYS);
            let pid_file = a.dir.path().join("pid");
            // The background process keeps the pipes open after the child is gone.
            let body = format!(
                "echo $$ > '{}'\nsleep 5 &\nexec sleep 30",
                pid_file.display()
            );
            let started = Instant::now();
            let report = sync(&a, &body, &[ssh_target()], Duration::from_millis(500));
            assert!(started.elapsed() < Duration::from_secs(4));
            assert!(error_of(&report).contains("took too long"));
            assert_gone(&pid_file);
        }

        #[test]
        fn a_blocked_write_ends_at_the_deadline() {
            let a = Pc::new("a", &DAYS[..1]);
            // More than the pipe and the queues in front of it hold.
            for i in 0..60 {
                a.read(&format!("{i}-{}", "k".repeat(20_000)), DAYS[0], 1);
            }
            let pid_file = a.dir.path().join("pid");
            let lines = [
                hello(&peer_id()),
                json!({"manifest": {"days": {}}}),
                json!({"end": {}}),
                json!({"want": {"days": [DAYS[0]]}}),
            ]
            .map(|l| l.to_string())
            .join("\n");
            let body = format!(
                "echo $$ > '{}'\ncat <<'EOF'\n{lines}\nEOF\nexec sleep 30",
                pid_file.display()
            );
            let started = Instant::now();
            let report = sync(&a, &body, &[ssh_target()], Duration::from_secs(1));
            assert!(started.elapsed() < Duration::from_secs(10));
            assert!(error_of(&report).contains("took too long"));
            assert_gone(&pid_file);
        }
    }
}
