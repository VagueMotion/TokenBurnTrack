#![cfg(feature = "oh_my_pi")]

mod common;

use std::path::{Path, PathBuf};

use common::*;
use tbt_adapters::OhMyPiAdapter;
use tbt_core::{Cursor, SourceKind, SourceRef};

const ROOT: &str = "oh_my_pi/19.4.0/sessions";
const LOREM: &str = "-projects-lorem";
const MAIN: &str = "019ab2c0-4e10-7a01-8c3d-5e6f7a8b9c01";
const MAIN_STEM: &str = "2026-11-25T09-00-00-000Z_019ab2c0-4e10-7a01-8c3d-5e6f7a8b9c01";
const FORK_FILE: &str = "2026-11-26T10-00-00-000Z_019ab7e6-a400-7b02-9d4e-6f7a8b9c0d02.jsonl";

fn path(root: &Path, rel: &str) -> PathBuf {
    root.join(LOREM).join(rel)
}

fn source(root: &Path, rel: &str) -> SourceRef {
    SourceRef::new(path(root, rel), SourceKind::JsonlFile)
}

#[test]
fn golden() {
    let batch = read_all(&OhMyPiAdapter::new(), &[fixture(ROOT)]);
    assert_unique_dedup_keys(&batch);
    insta::assert_yaml_snapshot!("fixture", Projection::of(&batch));
}

#[test]
fn reads_turns_and_side_calls() {
    let root = fixture(ROOT);
    let batch = read_to_end(
        &OhMyPiAdapter::new(),
        &source(&root, &format!("{MAIN_STEM}.jsonl")),
        &Cursor::empty(),
    );
    let models: Vec<_> = batch.events.iter().map(|e| e.model.as_str()).collect();
    assert_eq!(
        models,
        [
            "claude-sonnet-4-5",
            "claude-haiku-4-5",
            "gpt-5.1-codex",
            "claude-sonnet-4-5"
        ]
    );
    let first = &batch.events[0];
    assert_eq!(
        (first.cache_write_5m_tokens, first.cache_write_1h_tokens),
        (2000, 6000)
    );
    assert_eq!(batch.events[2].reasoning_tokens, 512);
    assert_eq!(
        batch.sessions[0].title.as_deref(),
        Some("Consectetur adipiscing")
    );
}

#[test]
fn subagent_and_advisor_are_linked_to_their_session() {
    let root = fixture(ROOT);
    let adapter = OhMyPiAdapter::new();
    for rel in ["Explore.jsonl", "__advisor.jsonl"] {
        let batch = read_to_end(
            &adapter,
            &source(&root, &format!("{MAIN_STEM}/{rel}")),
            &Cursor::empty(),
        );
        assert_eq!(batch.events.len(), 1, "{rel}");
        assert_eq!(batch.sessions[0].parent_ext_id.as_deref(), Some(MAIN));
        assert_eq!(batch.sessions[0].resumed_from_ext_id, None);
    }
    let sub = read_to_end(
        &adapter,
        &source(&root, &format!("{MAIN_STEM}/Explore.jsonl")),
        &Cursor::empty(),
    );
    let e = &sub.events[0];
    assert_eq!(
        (e.input_tokens, e.cache_read_tokens, e.output_tokens),
        (1700, 1000, 340)
    );
}

#[test]
fn fork_skips_entries_copied_from_the_parent() {
    let root = fixture(ROOT);
    let fork = read_to_end(
        &OhMyPiAdapter::new(),
        &source(&root, FORK_FILE),
        &Cursor::empty(),
    );
    let [only] = fork.events.as_slice() else {
        panic!("expected one fork event: {:?}", fork.events);
    };
    assert_eq!(only.model, "deepseek-chat");
    assert_eq!(fork.sessions[0].resumed_from_ext_id.as_deref(), Some(MAIN));
}

#[test]
fn appended_turns_are_read_incrementally() {
    let (_dir, root) = copy_to_temp(&fixture(ROOT));
    let adapter = OhMyPiAdapter::new();
    let src = source(&root, &format!("{MAIN_STEM}.jsonl"));
    let first = read_to_end(&adapter, &src, &Cursor::empty());
    assert_eq!(first.events.len(), 4);

    append(
        &src.path,
        concat!(
            r#"{"type":"message","id":"b100000d","parentId":"b100000c","timestamp":"2026-11-25T09:06:00.000Z","#,
            r#""message":{"role":"assistant","content":[],"api":"anthropic-messages","provider":"anthropic","#,
            r#""model":"claude-sonnet-4-5","usage":{"input":10,"output":20,"cacheRead":300,"cacheWrite":0,"#,
            r#""totalTokens":330,"cost":{"total":0.001}},"stopReason":"stop","timestamp":1795165560000}}"#,
            "\n"
        ),
    );
    let next = read_to_end(&adapter, &src, &first.next_cursor);
    let [event] = next.events.as_slice() else {
        panic!("expected one new event: {:?}", next.events);
    };
    assert_eq!(event.session_ext_id, MAIN);
    assert_eq!(event.cache_read_tokens, 300);
    assert_eq!(
        next.sessions[0].title.as_deref(),
        Some("Consectetur adipiscing")
    );
}

#[test]
fn other_jsonl_in_a_session_folder_is_skipped_quietly() {
    let (_dir, root) = copy_to_temp(&fixture(ROOT));
    let src = source(&root, &format!("{MAIN_STEM}/changes.jsonl"));
    std::fs::write(&src.path, "{\"path\":\"src/a.rs\",\"hunks\":2}\n").unwrap();
    let batch = read_to_end(&OhMyPiAdapter::new(), &src, &Cursor::empty());
    assert!(batch.events.is_empty());
    assert!(batch.sessions.is_empty());
    assert!(batch.warnings.is_empty(), "{:?}", batch.warnings);
}
