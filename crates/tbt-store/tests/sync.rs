mod common;

use std::path::Path;

use common::*;
use proptest::prelude::*;
use rusqlite::Connection;
use tbt_core::{
    HarnessId, MessageRecord, MessageRole, PricedEvent, ProjectId, SessionUpsert, UsageEvent,
};
use tbt_store::{COPYABLE_HARNESSES, OutgoingSession, PullTx, Store};

const ZED: HarnessId = HarnessId::ZED;
const T10: &str = "2026-01-01T10:00:00Z";
const T11: &str = "2026-01-01T11:00:00Z";
const T12: &str = "2026-01-01T12:00:00Z";
const T13: &str = "2026-01-01T13:00:00Z";

fn ev(harness: &HarnessId, key: &str, session: &str, at: &str) -> UsageEvent {
    UsageEvent {
        harness: harness.clone(),
        ..event(key, session, at)
    }
}

fn p10(e: UsageEvent) -> PricedEvent {
    priced(e, 10, Some(1))
}

fn msg(key: &str, session: &str, event: Option<&str>) -> MessageRecord {
    MessageRecord {
        session_ext_id: session.into(),
        key: key.into(),
        ts: ts(T10),
        role: MessageRole::Assistant,
        kind: None,
        tool_name: None,
        preview: None,
        event_dedup_key: event.map(Into::into),
    }
}

fn meta(harness: &HarnessId, ext_id: &str, title: Option<&str>, at: &str) -> SessionUpsert {
    SessionUpsert {
        title: title.map(Into::into),
        started_at: Some(ts(at)),
        ended_at: Some(ts(at)),
        ..SessionUpsert::new(harness.clone(), ext_id)
    }
}

fn pull(store: &mut Store, cursor: i64, f: impl FnOnce(&mut PullTx<'_>)) {
    let mut tx = store.begin_pull_tx(true).unwrap();
    f(&mut tx);
    tx.commit("srv", cursor).unwrap();
}

fn read(
    store: &mut Store,
    harness: &HarnessId,
    session: Option<&SessionUpsert>,
    events: &[PricedEvent],
    messages: &[MessageRecord],
) -> (usize, usize) {
    let mut tx = store.begin_source_tx(harness, Path::new("/src")).unwrap();
    if let Some(s) = session {
        let project = tx.upsert_project(s.project_path.as_deref()).unwrap();
        tx.upsert_session(s, project).unwrap();
    }
    let n = (
        tx.insert_events(events).unwrap(),
        tx.insert_messages(messages).unwrap(),
    );
    tx.commit().unwrap();
    n
}

fn push_all(store: &mut Store) -> (Vec<OutgoingSession>, Vec<String>, Vec<String>) {
    let sessions = store.sessions_to_push(true).unwrap();
    store.mark_sessions_pushed(&sessions).unwrap();
    let state = store.sync_state().unwrap();
    let bounds = store.sync_bounds().unwrap();
    let events = store
        .events_to_push(state.pushed_event, bounds.event, 100)
        .unwrap();
    let messages = store
        .messages_to_push(state.pushed_message, bounds.message, 100)
        .unwrap();
    store.mark_events_pushed(bounds.event).unwrap();
    store.mark_messages_pushed(bounds.message).unwrap();
    (
        sessions,
        events.into_iter().map(|(_, e)| e.dedup_key).collect(),
        messages.into_iter().map(|m| m.message.key).collect(),
    )
}

fn usage_after(store: &Store, after: i64) -> Vec<(String, Vec<String>)> {
    let pending = store.usage_to_push(after, i64::MAX).unwrap();
    let usage = store.load_usage(&pending).unwrap();
    assert_eq!(
        pending.iter().map(|p| p.events).collect::<Vec<_>>(),
        usage
            .iter()
            .map(|u| u.events.len() as u64)
            .collect::<Vec<_>>()
    );
    usage
        .into_iter()
        .map(|u| {
            let keys = u.events.into_iter().map(|e| e.dedup_key).collect();
            (u.session_ext_id, keys)
        })
        .collect()
}

fn session_col(conn: &Connection, ext_id: &str, column: &str) -> Option<String> {
    conn.query_row(
        &format!("SELECT CAST({column} AS TEXT) FROM session WHERE ext_id = ?1"),
        [ext_id],
        |r| r.get(0),
    )
    .unwrap()
}

fn project_local(conn: &Connection, path: &str) -> Option<bool> {
    conn.prepare("SELECT local FROM project WHERE path = ?1")
        .unwrap()
        .query_map([path], |r| r.get(0))
        .unwrap()
        .next()
        .transpose()
        .unwrap()
}

#[test]
fn state_bounds_and_reset() {
    let mut db = Db::new();
    let first = db.store.sync_state().unwrap();
    assert_eq!(first.machine_id.len(), 32);
    assert_ne!(
        Db::new().store.sync_state().unwrap().machine_id,
        first.machine_id
    );
    read(
        &mut db.store,
        &CC,
        Some(&meta(&CC, "s", Some("t"), T10)),
        &[p10(ev(&CC, "k", "s", T10))],
        &[msg("m", "s", Some("k"))],
    );
    let (sessions, events, messages) = push_all(&mut db.store);
    assert_eq!((sessions.len(), events.len(), messages.len()), (1, 1, 1));
    pull(&mut db.store, 7, |_| {});
    db.store.set_last_sync(ts(T12)).unwrap();
    db.store.mark_events_pushed(0).unwrap();
    let state = db.store.sync_state().unwrap();
    assert_eq!(
        (state.server_id.as_deref(), state.cursor, state.last_sync),
        (Some("srv"), 7, Some(ts(T12)))
    );
    assert_eq!((state.pushed_event, state.pushed_message), (1, 1));
    let (sessions, events, messages) = push_all(&mut db.store);
    assert_eq!((sessions.len(), events.len(), messages.len()), (0, 0, 0));

    db.store.reset_sync(Some("new")).unwrap();
    let state = db.store.sync_state().unwrap();
    assert_eq!((state.server_id.as_deref(), state.cursor), (Some("new"), 0));
    assert_eq!(state.machine_id, first.machine_id);
    let (sessions, events, messages) = push_all(&mut db.store);
    assert_eq!((sessions.len(), events.len(), messages.len()), (1, 1, 1));
}

#[test]
fn exported_records_carry_what_is_stored() {
    let mut db = Db::new();
    let mut e = ev(&CC, "k", "child", T10);
    e.reported_cost = Some("0.0123".parse().unwrap());
    e.project_path = Some("/nonexistent/p".into());
    e.git_branch = Some("main".into());
    let mut tx = db.store.begin_source_tx(&CC, Path::new("/a")).unwrap();
    let parent = tx
        .upsert_session(&meta(&CC, "parent", None, T10), ProjectId::NONE)
        .unwrap();
    let child = tx
        .upsert_session(&meta(&CC, "child", Some("secret"), T10), ProjectId::NONE)
        .unwrap();
    tx.set_parent_session(child, parent).unwrap();
    tx.link_resumed_session(child, parent).unwrap();
    tx.insert_events(&[p10(e)]).unwrap();
    tx.insert_messages(&[msg("m", "child", Some("k")), msg("n", "child", None)])
        .unwrap();
    tx.commit().unwrap();

    let sessions = db.store.sessions_to_push(false).unwrap();
    assert_eq!(sessions[0].session.project_path, None);
    let child = &sessions[1];
    assert_eq!(child.session.title, None);
    assert!(!child.json.contains("secret"));
    assert_eq!(child.session.parent_ext_id.as_deref(), Some("parent"));
    assert_eq!(child.session.resumed_from_ext_id.as_deref(), Some("parent"));
    assert_eq!(
        child.session.project_path.as_deref(),
        Some("/nonexistent/p")
    );
    assert_eq!(
        serde_json::from_str::<SessionUpsert>(&child.json).unwrap(),
        child.session
    );
    db.store.mark_sessions_pushed(&sessions).unwrap();
    assert!(db.store.sessions_to_push(false).unwrap().is_empty());
    let with_title = db.store.sessions_to_push(true).unwrap();
    assert_eq!(with_title.len(), 1);
    assert_eq!(with_title[0].session.title.as_deref(), Some("secret"));

    let events = db.store.events_to_push(0, i64::MAX, 10).unwrap();
    let e = &events[0].1;
    assert_eq!(e.reported_cost, Some("0.0123".parse().unwrap()));
    assert_eq!(e.project_path.as_deref(), Some("/nonexistent/p"));
    assert!(e.git_branch.is_none() && e.raw.is_none());
    let messages = db.store.messages_to_push(0, i64::MAX, 10).unwrap();
    assert_eq!(messages[0].harness, CC);
    assert_eq!(messages[0].message, msg("m", "child", Some("k")));
    assert_eq!(messages[1].message, msg("n", "child", None));
    assert_eq!(db.store.messages_to_push(0, i64::MAX, 1).unwrap().len(), 1);
    assert!(
        db.store
            .messages_to_push(messages[1].id, i64::MAX, 9)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn pulled_records_are_not_pushed_and_count_in_rollups() {
    let mut db = Db::new();
    pull(&mut db.store, 1, |tx| {
        assert_eq!(tx.model_prices().unwrap().len(), 1);
        let events = [
            p10(ev(&CC, "k1", "s", T10)),
            p10(ev(&CC, "k1", "s", T10)),
            priced(ev(&CC, "k2", "s", T11), 0, None),
        ];
        assert_eq!(tx.insert_events(&events).unwrap(), 2);
        assert_eq!(
            tx.insert_messages(&CC, &[msg("m", "s", Some("k1"))])
                .unwrap(),
            1
        );
        assert!(!tx.session_is_local(&CC, "s").unwrap());
        let s = SessionUpsert {
            project_path: Some("/other/p".into()),
            parent_ext_id: Some("later".into()),
            ..meta(&CC, "s", Some("one"), T10)
        };
        tx.upsert_session(&s).unwrap();
        tx.upsert_session(&meta(&CC, "s", Some("two"), T12))
            .unwrap();
        tx.upsert_session(&meta(&CC, "s", None, T11)).unwrap();
    });
    let raw = db.raw();
    assert_eq!(session_col(&raw, "s", "title").as_deref(), Some("two"));
    assert!(
        session_col(&raw, "s", "started_at")
            .unwrap()
            .contains("T10")
    );
    assert!(session_col(&raw, "s", "ended_at").unwrap().contains("T12"));
    assert!(session_col(&raw, "s", "parent_session_id").is_some());
    assert_eq!(project_local(&raw, "/other/p"), Some(false));
    let (sessions, events, messages) = push_all(&mut db.store);
    assert!(sessions.is_empty() && events.is_empty() && messages.is_empty());
    assert_rollups_match_rebuild(&mut db);
}

#[test]
fn a_dropped_pull_changes_nothing() {
    let mut db = Db::new();
    let mut tx = db.store.begin_pull_tx(true).unwrap();
    tx.insert_events(&[p10(ev(&CC, "k", "s", T10))]).unwrap();
    drop(tx);
    assert_eq!(count(&db.raw(), "usage_event"), 0);
    assert_eq!(db.store.sync_state().unwrap().cursor, 0);
}

#[test]
fn a_known_pulled_event_changes_nothing() {
    let mut db = Db::new();
    db.ingest("/a", &[p10(ev(&CC, "k", "s", T10))]);
    let raw = db.raw();
    let before = (rollups(&raw), sessions(&raw));
    pull(&mut db.store, 1, |tx| {
        let mut e = ev(&CC, "k", "elsewhere", T12);
        e.project_path = Some("/other/p".into());
        assert_eq!(tx.insert_events(&[p10(e)]).unwrap(), 0);
    });
    assert_eq!((rollups(&raw), sessions(&raw)), before);
    assert_eq!(project_local(&raw, "/other/p"), None);
}

#[test]
fn reading_pulled_records_claims_them() {
    let mut db = Db::new();
    let other = |key| {
        let mut e = ev(&CC, key, "s", T10);
        e.project_path = Some("/nonexistent/p".into());
        p10(e)
    };
    pull(&mut db.store, 1, |tx| {
        tx.upsert_session(&meta(&CC, "s", Some("theirs"), T10))
            .unwrap();
        tx.insert_events(&[other("k1"), other("k2")]).unwrap();
        tx.insert_messages(&CC, &[msg("m1", "s", None), msg("m2", "s", None)])
            .unwrap();
    });
    let raw = db.raw();
    let before = rollups(&raw);
    let mut mine = msg("m1", "s", Some("k1"));
    mine.preview = Some("hi".into());
    assert_eq!(
        read(&mut db.store, &CC, None, &[other("k1")], &[mine.clone()]),
        (0, 0)
    );
    assert_eq!(rollups(&raw), before);
    assert_eq!(project_local(&raw, "/nonexistent/p"), Some(true));
    let (sessions, events, messages) = push_all(&mut db.store);
    assert_eq!(sessions.len(), 1);
    assert_eq!((events, messages), (vec!["k1".into()], vec!["m1".into()]));
    let stored = db.store.messages_to_push(0, i64::MAX, 10).unwrap();
    assert_eq!(stored[0].message, mine);
    assert_rollups_match_rebuild(&mut db);
}

#[test]
fn local_session_values_win_over_pulled_ones() {
    let mut db = Db::new();
    read(
        &mut db.store,
        &CC,
        Some(&meta(&CC, "s", Some("mine"), T11)),
        &[],
        &[],
    );
    push_all(&mut db.store);
    let theirs = SessionUpsert {
        git_branch: Some("main".into()),
        project_path: Some("/other/p".into()),
        parent_ext_id: Some("parent".into()),
        started_at: Some(ts(T10)),
        ..meta(&CC, "s", Some("theirs"), T12)
    };
    pull(&mut db.store, 1, |tx| {
        tx.upsert_session(&theirs).unwrap();
        tx.insert_events(&[p10(ev(&CC, "k", "s", T13))]).unwrap();
        assert!(tx.session_is_local(&CC, "s").unwrap());
    });
    let raw = db.raw();
    assert_eq!(session_col(&raw, "s", "title").as_deref(), Some("mine"));
    assert_eq!(
        session_col(&raw, "s", "git_branch").as_deref(),
        Some("main")
    );
    assert!(
        session_col(&raw, "s", "started_at")
            .unwrap()
            .contains("T10")
    );
    assert!(session_col(&raw, "s", "ended_at").unwrap().contains("T13"));
    assert!(session_col(&raw, "s", "parent_session_id").is_some());
    assert!(db.store.sessions_to_push(true).unwrap().is_empty());

    pull(&mut db.store, 2, |tx| {
        let again = SessionUpsert {
            git_branch: Some("dev".into()),
            project_path: Some("/other/q".into()),
            parent_ext_id: Some("another".into()),
            ..theirs.clone()
        };
        tx.upsert_session(&again).unwrap();
    });
    assert_eq!(
        session_col(&raw, "s", "git_branch").as_deref(),
        Some("main")
    );
    assert_eq!(project_local(&raw, "/other/q"), None);
    assert_eq!(count(&raw, "session"), 2);
    assert!(db.store.sessions_to_push(true).unwrap().is_empty());
    assert_rollups_match_rebuild(&mut db);
}

#[test]
fn a_pending_session_stays_pending_after_a_pull() {
    let mut db = Db::new();
    let mine = meta(&CC, "s", Some("one"), T11);
    read(&mut db.store, &CC, Some(&mine), &[], &[]);
    let stale = db.store.sessions_to_push(true).unwrap();
    read(
        &mut db.store,
        &CC,
        Some(&meta(&CC, "s", Some("two"), T11)),
        &[],
        &[],
    );
    db.store.mark_sessions_pushed(&stale).unwrap();
    pull(&mut db.store, 1, |tx| {
        tx.insert_events(&[p10(ev(&CC, "k", "s", T12))]).unwrap();
        tx.upsert_session(&meta(&CC, "s", Some("x"), T13)).unwrap();
    });
    let pending = db.store.sessions_to_push(true).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].session.title.as_deref(), Some("two"));
}

#[test]
fn a_session_known_only_by_reference_is_not_local() {
    let mut db = Db::new();
    let mut tx = db.store.begin_source_tx(&ZED, Path::new("/a")).unwrap();
    let project = tx.upsert_project(Some("/nonexistent/p")).unwrap();
    let child = tx
        .upsert_session(&meta(&ZED, "child", None, T10), project)
        .unwrap();
    let parent = tx
        .upsert_session(&SessionUpsert::new(ZED, "parent"), project)
        .unwrap();
    tx.set_parent_session(child, parent).unwrap();
    tx.commit().unwrap();
    let sent = db.store.sessions_to_push(true).unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].session.parent_ext_id.as_deref(), Some("parent"));
    pull(&mut db.store, 1, |tx| {
        assert_eq!(
            tx.insert_events(&[p10(ev(&ZED, "k", "parent", T10))])
                .unwrap(),
            1
        );
    });
    assert_rollups_match_rebuild(&mut db);
}

#[test]
fn claiming_a_copied_session_replaces_its_pulled_usage() {
    for harness in COPYABLE_HARNESSES {
        for with_session in [true, false] {
            claim_copied(&harness, with_session);
        }
    }
}

fn claim_copied(harness: &HarnessId, with_session: bool) {
    let mut db = Db::new();
    read(
        &mut db.store,
        harness,
        None,
        &[p10(ev(harness, "own", "local", T10))],
        &[],
    );
    pull(&mut db.store, 1, |tx| {
        let mut events = vec![
            p10(ev(harness, "s:1", "s", T10)),
            p10(ev(harness, "s:2", "s", T11)),
            p10(ev(harness, "o:1", "other", T11)),
            p10(ev(harness, "s:3", "s", T12)),
            p10(ev(harness, "s:4", "s", T12)),
        ];
        events[1].event.model = "claude-opus-4-5".into();
        tx.insert_events(&events).unwrap();
        tx.insert_messages(
            harness,
            &[
                msg("o", "other", Some("s:2")),
                msg("m1", "s", Some("s:1")),
                msg("m2", "s", Some("s:4")),
            ],
        )
        .unwrap();
    });
    let upto = db.store.sync_bounds().unwrap();
    db.store.mark_events_pushed(upto.event).unwrap();
    db.store.mark_messages_pushed(upto.message).unwrap();

    let session = meta(harness, "s", None, T10);
    let (events, messages) = read(
        &mut db.store,
        harness,
        with_session.then_some(&session),
        &[
            p10(ev(harness, "a:1", "a", T10)),
            p10(ev(harness, "s:1", "s", T10)),
            p10(ev(harness, "s:9", "s", T10)),
        ],
        &[msg("m1", "s", Some("s:1"))],
    );
    assert_eq!((events, messages), (3, 1));

    let raw = db.raw();
    let state = db.store.sync_state().unwrap();
    assert_eq!(
        usage_after(&db.store, state.pushed_event),
        [
            ("s".into(), vec!["s:1".into(), "s:9".into()]),
            ("a".into(), vec!["a:1".into()]),
        ]
    );
    let sent = db
        .store
        .messages_to_push(state.pushed_message, i64::MAX, 10)
        .unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].message, msg("m1", "s", Some("s:1")));
    assert_eq!(count(&raw, "usage_event"), 5);
    assert_eq!(count(&raw, "message"), 2);
    assert_eq!(session_col(&raw, "s", "events").as_deref(), Some("2"));
    let models: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM session_model m JOIN session s ON s.id = m.session_id
             WHERE s.ext_id = 's'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(models, 1);
    assert_rollups_match_rebuild(&mut db);

    pull(&mut db.store, 2, |tx| {
        assert_eq!(
            tx.insert_events(&[p10(ev(harness, "s:3", "s", T12))])
                .unwrap(),
            0
        );
        assert_eq!(
            tx.replace_usage(harness, "s", &[p10(ev(harness, "s:3", "s", T12))])
                .unwrap(),
            0
        );
        assert_eq!(
            tx.insert_messages(harness, &[msg("m2", "s", None)])
                .unwrap(),
            0
        );
    });
    assert_eq!(count(&raw, "usage_event"), 5);
    assert_eq!(count(&raw, "message"), 2);
}

#[test]
fn copied_sessions_are_pushed_whole_and_not_as_events() {
    for harness in COPYABLE_HARNESSES {
        let mut db = Db::new();
        let own = |key: &str, session: &str| p10(ev(&harness, key, session, T10));
        read(
            &mut db.store,
            &harness,
            None,
            &[own("a1", "a"), own("b1", "b")],
            &[],
        );
        db.ingest("/cc", &[p10(ev(&CC, "k", "c", T10))]);
        pull(&mut db.store, 1, |tx| {
            tx.insert_events(&[own("p1", "pulled")]).unwrap();
        });
        assert_eq!(
            usage_after(&db.store, 0),
            [
                ("a".into(), vec!["a1".into()]),
                ("b".into(), vec!["b1".into()]),
            ]
        );
        let (_, events, _) = push_all(&mut db.store);
        assert_eq!(events, ["k"]);

        let mark = db.store.sync_state().unwrap().pushed_event;
        assert!(usage_after(&db.store, mark).is_empty());
        read(&mut db.store, &harness, None, &[own("a2", "a")], &[]);
        assert_eq!(
            usage_after(&db.store, mark),
            [("a".into(), vec!["a1".into(), "a2".into()])]
        );
        assert!(db.store.usage_to_push(mark, mark).unwrap().is_empty());
    }
}

#[test]
fn a_pulled_usage_record_replaces_the_pulled_events() {
    for harness in COPYABLE_HARNESSES {
        let mut db = Db::new();
        let at = |key: &str, session: &str, at: &str| p10(ev(&harness, key, session, at));
        pull(&mut db.store, 1, |tx| {
            let mut old = [
                at("s:1", "s", T10),
                at("s:2", "s", T11),
                at("o:1", "o", T11),
            ];
            old[1].event.model = "claude-opus-4-5".into();
            assert_eq!(tx.insert_events(&old).unwrap(), 3);
            tx.insert_messages(&harness, &[msg("m", "s", Some("s:2"))])
                .unwrap();
        });
        let highest = db.store.sync_bounds().unwrap().event;
        pull(&mut db.store, 2, |tx| {
            let new = [at("s:1", "s", T10), at("s:3", "s", T12)];
            assert_eq!(tx.replace_usage(&harness, "s", &new).unwrap(), 2);
        });
        let raw = db.raw();
        let keys: Vec<String> = raw
            .prepare("SELECT dedup_key FROM usage_event ORDER BY dedup_key")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(keys, ["o:1", "s:1", "s:3"]);
        assert_eq!(count(&raw, "message"), 1);
        assert_eq!(session_col(&raw, "s", "events").as_deref(), Some("2"));
        let lowest: i64 = raw
            .query_row(
                "SELECT MIN(id) FROM usage_event WHERE dedup_key LIKE 's:%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(lowest > highest);
        assert!(usage_after(&db.store, 0).is_empty());
        assert_rollups_match_rebuild(&mut db);

        pull(&mut db.store, 3, |tx| {
            let new = [at("n:1", "new", T10)];
            assert_eq!(tx.replace_usage(&harness, "new", &new).unwrap(), 1);
        });
        assert_rollups_match_rebuild(&mut db);
    }
}

#[test]
fn freed_ids_are_not_covered_by_an_older_bound() {
    let mut db = Db::new();
    pull(&mut db.store, 1, |tx| {
        tx.insert_events(&[
            p10(ev(&ZED, "s:1", "s", T10)),
            p10(ev(&ZED, "s:2", "s", T10)),
        ])
        .unwrap();
        tx.insert_messages(&ZED, &[msg("m1", "s", None), msg("m2", "s", None)])
            .unwrap();
    });
    let bounds = db.store.sync_bounds().unwrap();
    read(
        &mut db.store,
        &ZED,
        Some(&meta(&ZED, "s", None, T10)),
        &[],
        &[],
    );
    assert_eq!(count(&db.raw(), "usage_event"), 0);
    read(
        &mut db.store,
        &CC,
        None,
        &[p10(ev(&CC, "k", "c", T10))],
        &[msg("m", "c", None)],
    );
    db.store.mark_events_pushed(bounds.event).unwrap();
    db.store.mark_messages_pushed(bounds.message).unwrap();
    let (_, events, messages) = push_all(&mut db.store);
    assert_eq!((events.len(), messages.len()), (1, 1));
}

#[test]
fn pulled_projects_are_never_resolved_on_disk() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let repo = root.join("repo");
    let sub = repo.join("src");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::create_dir_all(&sub).unwrap();
    let (repo, sub) = (repo.to_str().unwrap(), sub.to_str().unwrap());
    let at = |key, session| {
        let mut e = ev(&CC, key, session, T10);
        e.project_path = Some(sub.into());
        p10(e)
    };

    let mut db = Db::new();
    pull(&mut db.store, 1, |tx| {
        tx.insert_events(&[at("k1", "theirs")]).unwrap();
    });
    let raw = db.raw();
    assert_eq!(db.store.fold_projects_into_repos().unwrap(), 0);
    assert_eq!(project_local(&raw, sub), Some(false));
    assert_eq!(count(&raw, "worktree"), 0);

    db.ingest("/a", &[at("k2", "mine")]);
    assert_eq!(project_local(&raw, sub), Some(false));
    assert_eq!(project_local(&raw, repo), Some(true));
    let mine = db.store.events_to_push(0, i64::MAX, 10).unwrap();
    assert_eq!(mine[0].1.project_path.as_deref(), Some(repo));
    assert_eq!(db.store.fold_projects_into_repos().unwrap(), 0);
    assert_rollups_match_rebuild(&mut db);
}

#[derive(Debug, Clone)]
struct Step {
    pulled: bool,
    replace: bool,
    with_session: bool,
    events: Vec<(u8, u8, u8, u8)>,
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let event = (0u8..3, 0u8..3, 0u8..12, 0u8..2);
    let step = (
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        prop::collection::vec(event, 1..8),
    )
        .prop_map(|(pulled, replace, with_session, events)| Step {
            pulled,
            replace,
            with_session,
            events,
        });
    prop::collection::vec(step, 1..12)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn mixed_inserts_keep_rollups_and_push_every_local_event(steps in steps()) {
        let mut db = Db::new();
        let mut pushed_usage = std::collections::BTreeSet::new();
        for (i, step) in steps.iter().enumerate() {
            for harness in [CC, ZED] {
                let events: Vec<PricedEvent> = step
                    .events
                    .iter()
                    .map(|(session, model, slot, project)| {
                        let at = format!("2026-01-01T{:02}:{:02}:00Z", slot / 4, slot % 4 * 15);
                        let mut e = ev(&harness, &format!("s{session}:{slot}"), &format!("s{session}"), &at);
                        e.model = format!("model-{model}");
                        e.project_path = (*project == 1).then(|| "/nonexistent/p".into());
                        priced(e, 7, (*model > 0).then_some(1))
                    })
                    .collect();
                let messages: Vec<MessageRecord> = events
                    .iter()
                    .map(|e| msg(&e.event.dedup_key, &e.event.session_ext_id, Some(&e.event.dedup_key)))
                    .collect();
                let session = meta(&harness, &events[0].event.session_ext_id, None, T10);
                if step.pulled {
                    pull(&mut db.store, i as i64, |tx| {
                        if step.replace {
                            for s in ["s0", "s1", "s2"] {
                                let of_session: Vec<_> = events
                                    .iter()
                                    .filter(|e| e.event.session_ext_id == s)
                                    .cloned()
                                    .collect();
                                if !of_session.is_empty() {
                                    tx.replace_usage(&harness, s, &of_session).unwrap();
                                }
                            }
                        } else {
                            tx.insert_events(&events).unwrap();
                        }
                        tx.insert_messages(&harness, &messages).unwrap();
                        if step.with_session {
                            tx.upsert_session(&session).unwrap();
                        }
                    });
                } else {
                    read(&mut db.store, &harness, step.with_session.then_some(&session), &events, &messages);
                }
            }
            if i % 3 == 0 {
                let state = db.store.sync_state().unwrap();
                let bounds = db.store.sync_bounds().unwrap();
                for (_, keys) in usage_after(&db.store, state.pushed_event) {
                    pushed_usage.extend(keys);
                }
                db.store.mark_events_pushed(bounds.event).unwrap();
            }
        }
        let raw = db.raw();
        let mixed: i64 = raw
            .query_row(
                "SELECT COUNT(*) FROM usage_event e JOIN session s ON s.id = e.session_id
                 WHERE e.harness_id = 'zed' AND (e.source_file_id IS NOT NULL) != s.local",
                [],
                |r| r.get(0),
            )
            .unwrap();
        prop_assert_eq!(mixed, 0);
        let mark = db.store.sync_state().unwrap().pushed_event;
        let covered: Vec<String> = raw
            .prepare(
                "SELECT dedup_key FROM usage_event
                 WHERE harness_id = 'zed' AND source_file_id IS NOT NULL AND id <= ?1",
            )
            .unwrap()
            .query_map([mark], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for key in covered {
            prop_assert!(pushed_usage.contains(&key));
        }
        assert_rollups_match_rebuild(&mut db);
    }
}
