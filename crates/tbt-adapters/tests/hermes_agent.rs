#![cfg(feature = "hermes_agent")]

mod common;

use std::path::{Path, PathBuf};

use common::*;
use rusqlite::{Connection, params};
use tbt_adapters::hermes_agent::HermesAgentAdapter;
use tbt_core::{Cursor, HarnessAdapter, ReadBatch, SourceKind, SourceRef, Timestamp};

const ROOT: &str = "hermes_agent/2026.12.1/home";
const MAIN: &str = "20261120_091500_a1b2c3";
const SUB: &str = "20261120_093000_d4e5f6";
const COMPRESSED: &str = "20261120_094800_0a1b2c";
const LEGACY: &str = "20261018_140000_9f8e7d";
const GATEWAY: &str = "20261122_080000_c3d4e5";

fn db() -> PathBuf {
    fixture(&format!("{ROOT}/state.db"))
}

fn read(db: &Path, cursor: &Cursor) -> ReadBatch {
    HermesAgentAdapter::new()
        .read(&SourceRef::new(db, SourceKind::Sqlite), cursor)
        .unwrap()
}

fn tokens(batch: &ReadBatch, i: usize) -> (u64, u64, u64, u64, u64) {
    let e = &batch.events[i];
    (
        e.input_tokens,
        e.output_tokens,
        e.cache_write_5m_tokens,
        e.cache_read_tokens,
        e.reasoning_tokens,
    )
}

fn ts(s: &str) -> Timestamp {
    s.parse().unwrap()
}

fn add_call(db: &Path, session: &str, model: &str, usage: [i64; 4]) {
    Connection::open(db)
        .unwrap()
        .execute(
            "UPDATE session_model_usage SET api_call_count = api_call_count + 1,
             input_tokens = input_tokens + ?3, output_tokens = output_tokens + ?4,
             cache_read_tokens = cache_read_tokens + ?5, cache_write_tokens = cache_write_tokens + ?6,
             last_seen = 1795680000
             WHERE session_id = ?1 AND model = ?2 AND task = ''",
            params![session, model, usage[0], usage[1], usage[2], usage[3]],
        )
        .unwrap();
}

#[test]
fn discovers_state_db_and_profiles() {
    let adapter = HermesAgentAdapter::new();
    let found = adapter
        .discover(&[fixture(ROOT), fixture(ROOT).join("missing")])
        .unwrap();
    let paths: Vec<_> = found
        .iter()
        .map(|s| s.path.strip_prefix(fixture(ROOT)).unwrap().to_owned())
        .collect();
    assert_eq!(
        paths,
        [
            PathBuf::from("profiles/work/state.db"),
            PathBuf::from("state.db")
        ]
    );
    assert_eq!(adapter.discover(&[db()]).unwrap().len(), 1);
}

#[test]
fn golden_fixture() {
    let batch = read_all(&HermesAgentAdapter::new(), &[fixture(ROOT)]);
    assert_unique_dedup_keys(&batch);
    assert!(batch.warnings.is_empty(), "{:?}", batch.warnings);

    let models: Vec<(&str, &str, &str)> = batch
        .events
        .iter()
        .map(|e| {
            (
                e.session_ext_id.as_str(),
                e.provider.as_str(),
                e.model.as_str(),
            )
        })
        .collect();
    assert_eq!(
        models,
        [
            (GATEWAY, "nous", "moonshotai/kimi-k2"),
            (LEGACY, "hermes", "unknown"),
            (MAIN, "openrouter", "google/gemini-2.5-flash"),
            (MAIN, "anthropic", "claude-sonnet-4-5"),
            (SUB, "deepseek", "deepseek-chat"),
            (MAIN, "openai", "gpt-5.1-codex"),
            (COMPRESSED, "lmstudio", "qwen3-coder-30b"),
        ]
    );
    assert_eq!(tokens(&batch, 3), (4200, 3100, 8800, 52000, 900));
    assert_eq!(tokens(&batch, 5), (2100, 1500, 0, 12000, 600));
    assert_eq!(batch.events[1].ts, ts("2026-10-18T14:05:09Z"));
    assert_eq!(batch.events[3].ts, ts("2026-11-20T09:31:10Z"));
    assert_eq!(
        batch.events[3].dedup_key,
        format!(
            "{MAIN}:claude-sonnet-4-5:anthropic:https://api.anthropic.com:official_docs_snapshot::6:68100:900"
        )
    );
    assert_eq!(batch.events[3].git_branch.as_deref(), Some("main"));
    assert!(batch.events.iter().all(|e| e.reported_cost.is_none()));

    let sessions: Vec<(&str, Option<&str>, Option<&str>)> = batch
        .sessions
        .iter()
        .map(|s| {
            (
                s.ext_id.as_str(),
                s.parent_ext_id.as_deref(),
                s.title.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        sessions,
        [
            (GATEWAY, None, Some("Sunt in culpa")),
            (LEGACY, None, Some("Duis aute irure")),
            (MAIN, None, Some("Lorem ipsum refactor")),
            (SUB, Some(MAIN), None),
            (COMPRESSED, None, Some("Lorem ipsum refactor #2")),
        ]
    );
    let main = batch.sessions.iter().find(|s| s.ext_id == MAIN).unwrap();
    assert_eq!(main.started_at, Some(ts("2026-11-20T09:15:00Z")));
    assert_eq!(
        main.project_path.as_deref(),
        Some("/home/user/projects/lorem")
    );
}

#[test]
fn rereading_returns_nothing_new() {
    let first = read(&db(), &Cursor::empty());
    assert_eq!(first.events.len(), 6);
    let again = read(&db(), &first.next_cursor);
    assert!(again.events.is_empty());
    assert!(again.sessions.is_empty());
    assert_eq!(again.next_cursor, first.next_cursor);
}

#[test]
fn growth_is_counted_once() {
    let (_dir, db) = copy_to_temp(&db());
    let first = read(&db, &Cursor::empty());
    add_call(&db, MAIN, "claude-sonnet-4-5", [300, 200, 9000, 400]);
    let second = read(&db, &first.next_cursor);
    assert_eq!(second.events.len(), 1);
    assert_eq!(tokens(&second, 0), (300, 200, 400, 9000, 0));
    assert_eq!(second.events[0].ts, ts("2026-11-26T08:00:00Z"));
    assert_eq!(second.sessions.len(), 1);
    assert!(read(&db, &second.next_cursor).events.is_empty());
}

#[test]
fn database_without_usage_table_reads_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("state.db");
    Connection::open(&db)
        .unwrap()
        .execute_batch("CREATE TABLE sessions (id TEXT PRIMARY KEY);")
        .unwrap();
    let batch = read(&db, &Cursor::empty());
    assert!(batch.events.is_empty() && batch.warnings.is_empty());
}
