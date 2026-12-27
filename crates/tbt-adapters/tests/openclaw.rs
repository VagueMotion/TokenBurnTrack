#![cfg(feature = "openclaw")]

mod common;

use std::path::{Path, PathBuf};

use common::*;
use rusqlite::{Connection, params};
use tbt_adapters::openclaw::OpenClawAdapter;
use tbt_core::{Cursor, HarnessAdapter, ReadBatch, SourceKind, SourceRef, Timestamp};

const ROOT: &str = "openclaw/2026.11.12/state";
const MAIN: &str = "4f0c2a1e-6b1d-4a52-9d0e-0f6f3b7a1c01";
const FORK: &str = "4f0c2a1e-6b1d-4a52-9d0e-0f6f3b7a1c02";
const ROUTED: &str = "4f0c2a1e-6b1d-4a52-9d0e-0f6f3b7a1c03";
const LEGACY: &str = "4f0c2a1e-6b1d-4a52-9d0e-0f6f3b7a1c04";

type Tokens = (u64, u64, u64, u64, u64, u64);

fn main_db(root: &Path) -> PathBuf {
    root.join("agents/main/agent/openclaw-agent.sqlite")
}

fn read(db: &Path, cursor: &Cursor) -> ReadBatch {
    OpenClawAdapter::new()
        .read(&SourceRef::new(db, SourceKind::Sqlite), cursor)
        .unwrap()
}

fn tokens(batch: &ReadBatch, i: usize) -> Tokens {
    let e = &batch.events[i];
    (
        e.input_tokens,
        e.output_tokens,
        e.cache_write_5m_tokens,
        e.cache_write_1h_tokens,
        e.cache_read_tokens,
        e.reasoning_tokens,
    )
}

fn ts(s: &str) -> Timestamp {
    s.parse().unwrap()
}

fn add_event(db: &Path, session: &str, seq: i64, role: &str, event: &str) {
    Connection::open(db)
        .unwrap()
        .execute(
            "INSERT INTO transcript_events (session_id, seq, event_json, created_at, message_role)
             VALUES (?1, ?2, ?3, 1795170000000, ?4)",
            params![session, seq, event, role],
        )
        .unwrap();
}

#[test]
fn discovers_agent_databases() {
    let adapter = OpenClawAdapter::new();
    let found = adapter
        .discover(&[fixture(ROOT), fixture(ROOT).join("missing")])
        .unwrap();
    let rel: Vec<_> = found
        .iter()
        .map(|s| s.path.strip_prefix(fixture(ROOT)).unwrap().to_owned())
        .collect();
    assert_eq!(
        rel,
        [
            PathBuf::from("agents/main/agent/openclaw-agent.sqlite"),
            PathBuf::from("agents/work/agent/openclaw-agent.sqlite"),
        ]
    );
    assert_eq!(
        adapter.discover(&[main_db(&fixture(ROOT))]).unwrap().len(),
        1
    );
}

#[test]
fn golden_fixture() {
    let batch = read_all(&OpenClawAdapter::new(), &[fixture(ROOT)]);
    assert_unique_dedup_keys(&batch);
    assert!(batch.warnings.is_empty(), "{:?}", batch.warnings);

    assert_eq!(
        dedup_keys(&batch),
        [
            "a1000000-0000-4000-8000-000000000002",
            "a1000000-0000-4000-8000-000000000003",
            "a1000000-0000-4000-8000-000000000005",
            "a2000000-0000-4000-8000-000000000001",
            "a3000000-0000-4000-8000-000000000002",
            "a4000000-0000-4000-8000-000000000002",
        ]
    );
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
            (MAIN, "anthropic", "claude-sonnet-4-5"),
            (MAIN, "anthropic", "claude-sonnet-4-5"),
            (MAIN, "anthropic", "claude-sonnet-4-5"),
            (FORK, "anthropic", "claude-sonnet-4-5"),
            (ROUTED, "openrouter", "z-ai/glm-4.6"),
            (LEGACY, "openai", "gpt-5.1"),
        ]
    );
    assert_eq!(tokens(&batch, 0), (1200, 340, 6000, 2000, 0, 0));
    assert_eq!(tokens(&batch, 1), (150, 900, 0, 0, 8000, 400));
    assert_eq!(tokens(&batch, 3), (400, 120, 0, 0, 8000, 0));
    assert_eq!(tokens(&batch, 5), (1500, 220, 0, 0, 3000, 0));
    assert_eq!(batch.events[0].ts, ts("2026-11-20T09:00:05Z"));
    assert_eq!(
        batch.events[0].project_path.as_deref(),
        Some("/home/user/projects/lorem")
    );

    let costs: Vec<Option<String>> = batch
        .events
        .iter()
        .map(|e| e.reported_cost.map(|c| c.to_string()))
        .collect();
    assert_eq!(
        costs,
        [None, None, None, None, Some("0.00231".to_owned()), None]
    );

    let sessions: Vec<_> = batch
        .sessions
        .iter()
        .map(|s| {
            (
                s.ext_id.as_str(),
                s.resumed_from_ext_id.as_deref(),
                s.title.as_deref(),
                s.project_path.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        sessions,
        [
            (
                MAIN,
                None,
                Some("Lorem ipsum refactor"),
                Some("/home/user/projects/lorem")
            ),
            (
                FORK,
                Some(MAIN),
                Some("Lorem fork"),
                Some("/home/user/projects/lorem")
            ),
            (ROUTED, None, None, Some("/home/user/projects/ipsum")),
            (
                LEGACY,
                None,
                Some("Sunt in culpa"),
                Some("/home/user/projects/ipsum")
            ),
        ]
    );
    assert_eq!(
        batch.sessions[0].started_at,
        Some(ts("2026-11-20T09:00:00Z"))
    );
}

#[test]
fn rereading_returns_nothing_new() {
    let db = main_db(&fixture(ROOT));
    let first = read(&db, &Cursor::empty());
    assert_eq!(first.events.len(), 5);
    let again = read(&db, &first.next_cursor);
    assert!(again.events.is_empty());
    assert!(again.sessions.is_empty());
    assert_eq!(again.next_cursor, first.next_cursor);
}

#[test]
fn new_events_are_read_once() {
    let (_dir, root) = copy_to_temp(&fixture(ROOT));
    let db = main_db(&root);
    let first = read(&db, &Cursor::empty());
    add_event(
        &db,
        MAIN,
        7,
        "assistant",
        r#"{"type":"message","id":"a1000000-0000-4000-8000-000000000008","timestamp":"2026-11-20T10:20:00.000Z","message":{"role":"assistant","provider":"anthropic","model":"claude-opus-4-5","usage":{"input":500,"output":50,"cacheRead":0,"cacheWrite":0}}}"#,
    );
    let second = read(&db, &first.next_cursor);
    assert_eq!(
        dedup_keys(&second),
        ["a1000000-0000-4000-8000-000000000008"]
    );
    assert_eq!(tokens(&second, 0), (500, 50, 0, 0, 0, 0));
    assert_eq!(second.events[0].model, "claude-opus-4-5");
    assert_eq!(second.events[0].ts, ts("2026-11-20T10:20:00Z"));
    assert_eq!(
        second.events[0].project_path.as_deref(),
        Some("/home/user/projects/lorem")
    );
    assert_eq!(second.sessions.len(), 1);
    assert!(read(&db, &second.next_cursor).events.is_empty());
}

#[test]
fn database_without_transcripts_reads_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("openclaw-agent.sqlite");
    Connection::open(&db)
        .unwrap()
        .execute_batch("CREATE TABLE other (a);")
        .unwrap();
    let batch = read(&db, &Cursor::empty());
    assert!(batch.events.is_empty() && batch.warnings.is_empty());
}
