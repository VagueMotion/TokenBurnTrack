mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use common::*;
use serde_json::{Value, json};
use tbt_collector::{Collector, CollectorConfig, PeerSyncReport, SyncTarget};

struct Pc {
    env: Env,
    collector: Collector,
}

/// Two PCs with different Claude Code logs, a shared folder, and nothing synced yet.
struct Pair {
    folder: tempfile::TempDir,
    a: Pc,
    b: Pc,
}

impl Pc {
    fn new(folder: &Path, sessions: &[&str]) -> Pc {
        let env = Env::new();
        for file in files_under(&fixtures_root().join(CLAUDE_FIXTURES)) {
            if sessions.iter().any(|s| file.to_string_lossy().contains(s)) {
                let name = file.strip_prefix(fixtures_root()).unwrap();
                copy_tree(&file, &env.roots.join(name));
            }
        }
        let config = CollectorConfig {
            sync: vec![SyncTarget::Folder(folder.to_owned())],
            ..CollectorConfig::default()
        };
        let collector =
            env.collector_with(vec![(claude(), vec![env.root(CLAUDE_FIXTURES)])], config);
        assert!(run(&collector).events_new > 0);
        Pc { env, collector }
    }

    fn sync(&self) -> PeerSyncReport {
        self.collector.sync_peers()
    }

    fn sync_ok(&self) -> u64 {
        let report = self.sync();
        assert_eq!(report.targets.len(), 1);
        assert_eq!(report.targets[0].error, None);
        report.events_new
    }

    fn sync_error(&self) -> String {
        self.sync().targets[0].error.clone().expect("an error")
    }

    fn events(&self) -> i64 {
        self.env.count("SELECT count(*) FROM usage_event")
    }

    /// Makes the next sync import everything again.
    fn forget_imports(&self) {
        rusqlite::Connection::open(self.collector.db_path())
            .unwrap()
            .execute("DELETE FROM sync_peer_day", [])
            .unwrap();
    }
}

impl Pair {
    fn new() -> Pair {
        let folder = tempfile::tempdir().unwrap();
        Pair {
            a: Pc::new(folder.path(), &[LONG_SESSION, MAIN_SESSION]),
            b: Pc::new(folder.path(), &[TOOL_HEAVY_SESSION, MULTI_MODEL_SESSION]),
            folder,
        }
    }

    fn dirs(&self) -> BTreeSet<PathBuf> {
        std::fs::read_dir(self.folder.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect()
    }

    /// Syncs `a`, which must be the first to do so, and returns its directory.
    fn sync_a_first(&self) -> PathBuf {
        assert_eq!(self.a.sync_ok(), 0);
        self.dirs().into_iter().next().unwrap()
    }

    fn assert_converged(&self) {
        assert_eq!(totals(&self.a.env.db()), totals(&self.b.env.db()));
        assert_session_totals_consistent(&self.a.env.db());
        assert_session_totals_consistent(&self.b.env.db());
    }
}

fn day_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = files_under(dir);
    files.retain(|f| f.file_name().unwrap() != "machine.json");
    files
}

#[test]
fn folder_syncs_both_directions() {
    let pair = Pair::new();
    let (a, b) = (pair.a.events(), pair.b.events());
    assert_eq!(pair.a.sync_ok(), 0);
    assert_eq!(pair.b.sync_ok() as i64, a);
    assert_eq!(pair.a.sync_ok() as i64, b);
    pair.assert_converged();
    assert_eq!(pair.a.events(), a + b);

    let before = files_under(pair.folder.path());
    assert_eq!((pair.a.sync_ok(), pair.b.sync_ok()), (0, 0));
    assert_eq!(files_under(pair.folder.path()), before);
    assert_eq!(pair.dirs().len(), 2);
}

#[test]
fn simultaneous_folder_syncs_converge() {
    let pair = Pair::new();
    for _ in 0..2 {
        std::thread::scope(|s| {
            for pc in [&pair.a, &pair.b, &pair.a, &pair.b] {
                s.spawn(|| pc.sync_ok());
            }
        });
    }
    pair.assert_converged();
    assert!(
        files_under(pair.folder.path())
            .iter()
            .all(|f| f.extension().unwrap() == "json")
    );
}

#[test]
fn damaged_files_are_reported_and_heal() {
    let pair = Pair::new();
    let dir = pair.sync_a_first();
    let files = day_files(&dir);
    assert!(files.len() > 1);
    let whole = std::fs::read(&files[0]).unwrap();
    std::fs::write(&files[0], &whole[..whole.len() / 2]).unwrap();

    let report = pair.b.sync();
    let error = report.targets[0].error.as_deref().unwrap();
    assert!(error.contains(files[0].to_str().unwrap()), "{error}");
    assert!(!error.contains(files[1].to_str().unwrap()), "{error}");
    assert!(report.events_new > 0);

    std::fs::write(&files[0], whole).unwrap();
    assert!(pair.b.sync_ok() > 0);
    pair.a.sync_ok();
    pair.assert_converged();
}

#[test]
fn deleted_files_are_written_again() {
    let pair = Pair::new();
    let dir = pair.sync_a_first();
    let before = files_under(&dir);
    std::fs::remove_file(&before[0]).unwrap();
    pair.a.sync_ok();
    assert_eq!(files_under(&dir), before);

    std::fs::remove_file(dir.join("machine.json")).unwrap();
    assert!(pair.b.sync_error().contains("machine.json"));
    std::fs::remove_dir_all(&dir).unwrap();
    pair.b.sync_ok();
    pair.a.sync_ok();
    assert_eq!(files_under(&dir), before);
    pair.b.sync_ok();
    pair.assert_converged();
}

#[test]
fn outdated_files_are_removed_and_others_ignored() {
    let pair = Pair::new();
    let dir = pair.sync_a_first();
    let files = day_files(&dir);
    let name = files[0].file_name().unwrap().to_str().unwrap();
    let day = &name[..10];
    let outdated = [
        dir.join(format!("{day}.00.json")),
        dir.join("2001-01-01.00.json"),
    ];
    let foreign = [
        dir.join(name.replace(".json", ".sync-conflict-20261202-101500-ABCDEFG.json")),
        dir.join(format!(".syncthing.{name}.tmp")),
        pair.folder.path().join(".stfolder"),
        pair.folder.path().join("notes.txt"),
    ];
    for path in outdated.iter().chain(&foreign) {
        std::fs::write(path, "not a day").unwrap();
    }
    pair.a.sync_ok();
    assert!(outdated.iter().all(|p| !p.exists()));
    assert!(foreign.iter().all(|p| p.exists()));
    assert_eq!(day_files(&dir).len(), files.len() + 2);
    pair.b.sync_ok();
}

#[test]
fn a_missing_folder_is_an_error_and_is_not_created() {
    let pair = Pair::new();
    let folder = pair.folder.path().to_owned();
    std::fs::remove_dir(&folder).unwrap();
    assert!(pair.a.sync_error().contains("does not exist"));
    assert!(!folder.exists());
}

#[test]
fn a_day_must_carry_the_id_of_its_directory() {
    let pair = Pair::new();
    let dir = pair.sync_a_first();
    let forged = pair.folder.path().join("0123456789abcdef0123456789abcdef");
    copy_tree(&dir, &forged);
    std::fs::remove_dir_all(&dir).unwrap();
    let before = pair.b.events();
    assert!(pair.b.sync_error().contains("another PC"));
    assert_eq!(pair.b.events(), before);
}

#[test]
fn a_clone_is_noticed_in_the_folder() {
    let pair = Pair::new();
    let dir = pair.sync_a_first();
    let other = json!({"protocol": 1, "name": "some other PC"});
    std::fs::write(dir.join("machine.json"), other.to_string()).unwrap();
    let error = pair.a.sync_error();
    assert!(error.contains("same machine id"), "{error}");

    let newer = json!({"protocol": 2, "name": "desk"});
    std::fs::write(dir.join("machine.json"), newer.to_string()).unwrap();
    let error = pair.b.sync_error();
    assert!(error.contains("incompatible versions"), "{error}");
}

#[cfg(unix)]
#[test]
fn links_out_of_the_folder_are_not_followed() {
    use std::os::unix::fs::symlink;

    let pair = Pair::new();
    let dir = pair.sync_a_first();
    let outside = tempfile::tempdir().unwrap();
    copy_tree(&dir, outside.path());
    let file = day_files(&dir).remove(0);
    let name = file.file_name().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();

    symlink(outside.path(), &dir).unwrap();
    let before = files_under(outside.path());
    assert!(pair.a.sync_error().contains("not a directory"));
    assert_eq!(pair.b.sync_ok(), 0);
    assert_eq!(files_under(outside.path()), before);

    std::fs::remove_file(&dir).unwrap();
    std::fs::create_dir(&dir).unwrap();
    copy_tree(
        &outside.path().join("machine.json"),
        &dir.join("machine.json"),
    );
    symlink(outside.path().join(name), dir.join(name)).unwrap();
    assert_eq!(pair.b.sync_ok(), 0);
}

#[test]
fn a_fresh_database_gets_prices_with_the_next_run() {
    let pair = Pair::new();
    pair.a.sync_ok();
    let env = Env::new();
    let fresh = Collector::builtin(env.data.clone(), pair.a.collector.config().clone());
    let report = fresh.sync_peers();
    assert_eq!(report.targets[0].error, None);
    assert_eq!(report.events_new as i64, pair.a.events());
    let unpriced = "SELECT count(*) FROM usage_event WHERE price_id IS NULL";
    assert_eq!(env.count(unpriced), pair.a.events());

    // Without its own roots, so that the run reads no real logs.
    let registry = tbt_collector::Registry::new(Vec::new());
    run(&Collector::new(
        env.data.clone(),
        registry,
        CollectorConfig::default(),
    ));
    assert_eq!(env.count(unpriced), pair.a.env.count(unpriced));
    assert_eq!(totals(&env.db()), totals(&pair.a.env.db()));
}

#[test]
fn without_a_target_nothing_happens() {
    let env = Env::new();
    let collector = Collector::builtin(env.data.clone(), CollectorConfig::default());
    assert_eq!(collector.sync_peers(), PeerSyncReport::default());
    assert!(!env.data.exists());
}

/// The wire format, spelled out: other versions of the program depend on it.
#[test]
fn serves_a_client() {
    let pair = Pair::new();
    pair.a.sync_ok();
    pair.b.sync_ok();
    pair.b.forget_imports();
    let day = "2001-01-01";
    let id = "0123456789abcdef0123456789abcdef";
    let lines = [
        json!({"hello": {"protocol": 1, "machine_id": id, "name": "laptop"}}),
        json!({"want": {"days": [day]}}),
        json!({"manifest": {"days": {day: "00"}}}),
        json!({"bundle": {"machine_id": id, "day": day, "hash": "00",
                          "sessions": [], "events": [], "messages": {}}}),
        json!({"end": {}}),
    ];
    let request: String = lines.iter().map(|l| format!("{l}\n")).collect();
    let mut response = Vec::new();
    let events = pair
        .b
        .collector
        .serve_sync(request.as_bytes(), &mut response)
        .unwrap();
    assert_eq!(events, 0);

    let response: Vec<Value> = String::from_utf8(response)
        .unwrap()
        .strip_prefix('\n')
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(response.len(), 5);
    assert_eq!(response[0]["hello"]["protocol"], 1);
    let days = response[1]["manifest"]["days"].as_object().unwrap();
    assert!(!days.is_empty() && !days.contains_key(day));
    assert_eq!(response[2], json!({"end": {}}));
    assert_eq!(response[3], json!({"want": {"days": [day]}}));
    assert_eq!(response[4], json!({"done": {"events": 0}}));
}
