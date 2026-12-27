mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};
use support::*;
use tbt_core::{HarnessId, PrivacyLevel};
use tbt_store::COPYABLE_HARNESSES;
use tbt_sync::{Account, Counts, SyncError, connect, disconnect, last_sync, sync};

fn counts(sessions: u64, events: u64, messages: u64) -> Counts {
    Counts {
        sessions,
        events,
        messages,
    }
}

fn token(pc: &Pc) -> Option<String> {
    Account::load(pc.data()).unwrap().unwrap().token
}

fn refuse_event(server: &Server, key: &'static str, reply: impl Fn() -> Reply + Send + 'static) {
    server.hook(move |r| {
        let events = r.body["events"].as_array()?;
        events.iter().any(|e| e["dedup_key"] == key).then(&reply)
    });
}

fn two_pcs(a: &Pc, b: &Pc, tag: &str) {
    let id = |name: &str| format!("{tag}{name}");
    a.read(
        &CC,
        &[session(&CC, &id("a"), "from a")],
        &[event(&CC, &id("e1"), &id("a"))],
        &[message(&id("m1"), &id("a"), &id("e1"))],
    );
    b.read(
        &CC,
        &[session(&CC, &id("b"), "from b")],
        &[event(&CC, &id("e2"), &id("b"))],
        &[message(&id("m2"), &id("b"), &id("e2"))],
    );
    let first = a.sync_ok(PREVIEW);
    assert_eq!(first.pushed, counts(1, 1, 1));
    let second = b.sync_ok(PREVIEW);
    assert_eq!(second.pushed, counts(1, 1, 1));
    a.sync_ok(PREVIEW);
    for pc in [a, b] {
        let mine = |all: Vec<String>| -> Vec<String> {
            all.into_iter().filter(|k| k.starts_with(tag)).collect()
        };
        assert_eq!(mine(pc.events()), [id("e1"), id("e2")]);
        assert_eq!(mine(pc.messages()), [id("m1"), id("m2")]);
        assert_eq!(pc.title(&id("a")), "from a");
        assert_eq!(pc.title(&id("b")), "from b");
        let again = pc.sync_ok(PREVIEW);
        assert_eq!(again.pushed, counts(0, 0, 0));
        assert_eq!((again.pulled, again.skipped), (counts(0, 0, 0), 0));
    }
}

#[test]
fn two_pcs_exchange_everything_once() {
    let server = Server::start();
    let (a, b) = (server.pc("a"), server.pc("b"));
    assert_eq!(last_sync(a.data()), None);
    two_pcs(&a, &b, "");
    assert!(last_sync(a.data()).is_some());
    assert_eq!(
        b.column("SELECT cost_micros FROM usage_event WHERE dedup_key = 'e1'"),
        ["1050"]
    );
    assert_eq!(
        b.column("SELECT COUNT(*) FROM message WHERE usage_event_id IS NOT NULL"),
        ["2"]
    );
    server.with(|s| {
        for e in s.of("event") {
            assert!(e["raw"].is_null());
            assert_eq!(e["reported_cost"], "0.012300");
        }
    });
    server.clear_log();
    a.sync_ok(PREVIEW);
    assert_eq!((server.sent("/push"), server.sent("/changes")), (0, 1));
}

#[test]
fn a_full_sync_repeats_everything_without_duplicates() {
    let server = Server::start();
    let (a, b) = (server.pc("a"), server.pc("b"));
    two_pcs(&a, &b, "");
    server.with(|s| s.records.retain(|r| r.id[3] != "e1"));
    let out = a.sync_full(PREVIEW);
    assert_eq!((out.error, out.full), (None, true));
    assert_eq!(out.pushed, counts(0, 1, 0));
    assert_eq!(a.events(), ["e1", "e2"]);
}

#[test]
fn conflicting_titles_settle() {
    let server = Server::start();
    let (a, b) = (server.pc("a"), server.pc("b"));
    a.read(&CC, &[session(&CC, "s", "one")], &[], &[]);
    b.read(&CC, &[session(&CC, "s", "two")], &[], &[]);
    for _ in 0..2 {
        a.sync_ok(PREVIEW);
        b.sync_ok(PREVIEW);
    }
    let seq = server.with(|s| s.seq);
    server.clear_log();
    for _ in 0..3 {
        a.sync_ok(PREVIEW);
        b.sync_ok(PREVIEW);
    }
    assert_eq!(server.sent("/push"), 0);
    assert_eq!(server.with(|s| s.seq), seq);
    assert_eq!((a.title("s"), b.title("s")), ("one".into(), "two".into()));
}

#[test]
fn private_text_leaves_only_at_the_preview_level() {
    let server = Server::start();
    let pc = server.pc("a");
    pc.read(
        &CC,
        &[session(&CC, "s", "private title")],
        &[event(&CC, "e", "s")],
        &[message("m1", "s", "e")],
    );

    pc.sync_ok(PrivacyLevel::Off);
    server.with(|s| {
        assert!(s.of("message").is_empty());
        assert!(
            s.log
                .iter()
                .all(|r| !r.body.to_string().contains("private"))
        );
    });

    pc.sync_ok(METADATA);
    server.with(|s| {
        assert_eq!(s.of("message").len(), 1);
        assert!(
            s.log
                .iter()
                .all(|r| !r.body.to_string().contains("private"))
        );
    });

    pc.read(&CC, &[], &[], &[message("m2", "s", "e")]);
    pc.sync_ok(PREVIEW);
    server.with(|s| {
        assert_eq!(s.of("session")[0]["title"], "private title");
        assert_eq!(s.of("message")[1]["preview"], "private text");
        assert!(s.of("event")[0]["raw"].is_null());
    });

    let other = server.pc("b");
    let out = other.sync_ok(PrivacyLevel::Off);
    assert_eq!((out.pulled, out.skipped), (counts(1, 1, 0), 0));
    let other = server.pc("c");
    other.sync_ok(METADATA);
    assert_eq!(
        other.column("SELECT preview FROM message"),
        ["NULL", "NULL"]
    );
}

#[test]
fn a_replaced_server_gets_everything_again() {
    let server = Server::start();
    let (a, b) = (server.pc("a"), server.pc("b"));
    two_pcs(&a, &b, "");
    server.with(|s| {
        s.server_id = "two".into();
        s.records.clear();
        s.seq = 100;
    });
    let out = a.sync_ok(PREVIEW);
    assert!(out.full);
    assert_eq!(out.pushed, counts(1, 1, 1));
    assert_eq!(server.with(|s| s.records.len()), 3);
    assert_eq!(
        a.store().sync_state().unwrap().server_id.as_deref(),
        Some("two")
    );
    b.sync_ok(PREVIEW);
    assert_eq!(server.with(|s| s.records.len()), 6);
    assert_eq!(a.events(), ["e1", "e2"]);
}

#[test]
fn a_restored_server_gets_what_it_lost() {
    let server = Server::start();
    let (a, b) = (server.pc("a"), server.pc("b"));
    two_pcs(&a, &b, "");
    server.with(|s| {
        s.records.truncate(1);
        s.seq = 1;
    });
    let out = a.sync_ok(PREVIEW);
    assert!(out.full);
    assert_eq!(server.with(|s| s.of("event").len()), 1);
}

#[test]
fn starting_over_has_an_end() {
    let server = Server::start();
    let pc = server.pc("a");
    pc.read(&CC, &[], &[event(&CC, "e", "s")], &[]);
    server.hook(|r| {
        r.path
            .ends_with("/changes")
            .then(|| error(409, "cursor_ahead"))
    });
    assert_eq!(pc.sync(METADATA).error, Some(SyncError::CursorAhead));
    assert_eq!(server.sent("/changes"), 3);

    let mut n = 0;
    server.hook(move |r| {
        r.path.ends_with("/changes").then(|| {
            n += 1;
            let page = json!({"server_id": n.to_string(), "records": [], "next": 0,
                              "has_more": false});
            Reply::Json(200, page)
        })
    });
    pc.sync_ok(METADATA);
    pc.store().reset_sync(Some("0")).unwrap();
    assert_eq!(pc.sync(METADATA).error, Some(SyncError::ServerReplaced));
    assert!(last_sync(pc.data()).is_some());
}

#[test]
fn a_refused_token_is_removed_and_the_form_stays() {
    let server = Server::start();
    let pc = server.pc("a");
    server.with(|s| s.tokens.clear());
    let out = pc.sync(METADATA);
    assert_eq!(out.error, Some(SyncError::Unauthorized));
    assert_eq!(last_sync(pc.data()), None);
    let account = Account::load(pc.data()).unwrap().unwrap();
    assert!(!account.connected());
    assert_eq!(
        (account.username.as_str(), account.device.as_str()),
        ("me", "a")
    );
    assert_eq!(pc.sync(METADATA).error, Some(SyncError::NotConnected));

    connect(pc.data(), &server.url, "me", PASSWORD, "a").unwrap();
    pc.sync_ok(METADATA);
}

#[test]
fn a_token_that_was_replaced_meanwhile_stays() {
    let server = Server::start();
    let pc = server.pc("a");
    let (url, data) = (server.url.clone(), pc.data().join("sync_account.json"));
    server.hook(move |r| {
        r.path.ends_with("/changes").then(|| {
            let account = json!({"url": url, "username": "me", "device": "a", "token": "newer"});
            std::fs::write(&data, account.to_string()).unwrap();
            Reply::Raw(401, "", "<html>".into())
        })
    });
    assert_eq!(pc.sync(METADATA).error, Some(SyncError::Unauthorized));
    assert_eq!(token(&pc).as_deref(), Some("newer"));
}

#[test]
fn a_request_that_is_too_large_is_split() {
    let server = Server::start();
    let pc = server.pc("a");
    pc.read(&CC, &[session(&CC, "s", "t")], &events("e", 2100, "s"), &[]);
    server.hook(|r| (r.records() > 600).then(|| Reply::Raw(413, "", String::new())));
    let out = pc.sync_ok(METADATA);
    assert_eq!((out.pushed, out.skipped), (counts(1, 2100, 0), 0));
    assert_eq!(out.pulled, counts(0, 0, 0));
    server.with(|s| assert!(s.log.iter().all(|r| r.records() <= 2000)));
}

#[test]
fn one_refused_record_does_not_block_the_rest() {
    let refusals: [fn() -> Reply; 3] = [
        || error(422, "invalid"),
        || error(422, "bad_request"),
        || error(413, "bad_request"),
    ];
    for refusal in refusals {
        let server = Server::start();
        let pc = server.pc("a");
        pc.read(&CC, &[], &events("e", 20, "s"), &[]);
        refuse_event(&server, "e00007", refusal);
        let out = pc.sync_ok(METADATA);
        assert_eq!((out.pushed.events, out.skipped), (19, 1));
        server.clear_log();
        let out = pc.sync_ok(METADATA);
        assert_eq!((out.skipped, server.sent("/push")), (0, 0));

        server.unhook();
        assert_eq!(pc.sync_full(METADATA).pushed.events, 1);
    }
}

#[test]
fn a_server_that_refuses_everything_ends_the_run() {
    let server = Server::start();
    let pc = server.pc("a");
    pc.read(&CC, &[], &events("e", 500, "s"), &[]);
    server
        .hook(|r| (r.records() > 0 && !r.body["events"].is_null()).then(|| error(422, "invalid")));
    let out = pc.sync(METADATA);
    assert!(matches!(out.error, Some(SyncError::Invalid(_))));
    assert_eq!((out.pushed.events, out.skipped), (0, 20));
    assert!(server.sent("/push") < 100);

    server.unhook();
    assert_eq!(pc.sync_ok(METADATA).pushed.events, 480);
    assert_eq!(pc.sync_full(METADATA).pushed.events, 20);
}

#[test]
fn a_refusal_by_a_proxy_marks_nothing_as_pushed() {
    let server = Server::start();
    let pc = server.pc("a");
    pc.read(&CC, &[], &events("e", 5, "s"), &[]);
    server.hook(|r| {
        (r.records() > 0 && !r.body["events"].is_null())
            .then(|| Reply::Raw(400, "", "<html>".into()))
    });
    let out = pc.sync(METADATA);
    assert!(matches!(
        out.error,
        Some(SyncError::BadRequest { status: 400, .. })
    ));
    server.unhook();
    assert_eq!(pc.sync_ok(METADATA).pushed.events, 5);
}

#[test]
fn records_without_a_valid_id_are_left_out() {
    let server = Server::start();
    let pc = server.pc("a");
    let long = "x".repeat(1025);
    pc.read(
        &CC,
        &[session(&CC, "", "t"), session(&CC, &long, "t")],
        &[
            event(&CC, "", "s"),
            event(&CC, &long, "s"),
            event(&CC, "e", "s"),
        ],
        &[message("", "s", "e"), message("m", "s", &long)],
    );
    let goose = HarnessId::GOOSE;
    pc.read(&goose, &[], &[event(&goose, &"g".repeat(1000), "s")], &[]);
    let out = pc.sync_ok(METADATA);
    assert_eq!((out.pushed.events, out.pushed.messages), (1, 1));
    assert_eq!(out.skipped, 6);
    server.with(|s| assert!(s.of("message")[0]["event_dedup_key"].is_null()));
    assert_eq!(pc.sync_ok(METADATA).skipped, 0);
}

#[test]
fn a_lost_answer_is_sent_again() {
    let server = Server::start();
    let pc = server.pc("a");
    pc.read(
        &CC,
        &[session(&CC, "s", "t")],
        &events("e", 3, "s"),
        &[message("m", "s", "e00000")],
    );
    refuse_event(&server, "e00000", || Reply::HandleThenDrop);
    let out = pc.sync(METADATA);
    assert!(matches!(out.error, Some(SyncError::Unreachable(_))));
    assert_eq!(out.pushed, counts(1, 0, 0));
    server.unhook();
    let out = pc.sync_ok(METADATA);
    assert_eq!(out.pushed, counts(0, 0, 1));
    assert_eq!(server.with(|s| s.of("event").len()), 3);
    assert_eq!(pc.events().len(), 3);
}

#[test]
fn a_server_error_keeps_the_data() {
    let server = Server::start();
    let pc = server.pc("a");
    pc.read(&CC, &[], &events("e", 3, "s"), &[]);
    server.once("/push", error(500, "internal"));
    assert_eq!(
        pc.sync(METADATA).error,
        Some(SyncError::Server { status: 500 })
    );
    server.once("/push", Reply::Raw(200, "", "<html>portal</html>".into()));
    assert_eq!(pc.sync(METADATA).error, Some(SyncError::UnexpectedAnswer));
    assert_eq!(pc.sync_ok(METADATA).pushed.events, 3);
}

#[test]
fn goose_ids_do_not_collide_between_pcs() {
    let goose = HarnessId::GOOSE;
    let server = Server::start();
    let (a, b) = (server.pc("a"), server.pc("b"));
    for (pc, title) in [(&a, "from a"), (&b, "from b")] {
        let mut child = session(&goose, "1", title);
        child.parent_ext_id = Some("0".into());
        pc.read(
            &goose,
            &[child],
            &[event(&goose, "k", "1")],
            &[message("m", "1", "k")],
        );
    }
    for _ in 0..2 {
        a.sync_ok(PREVIEW);
        b.sync_ok(PREVIEW);
    }
    let out = a.sync_full(PREVIEW);
    assert_eq!((out.error, out.pushed.events), (None, 0));
    let id = |pc: &Pc| pc.store().sync_state().unwrap().machine_id;
    let (ia, ib) = (id(&a), id(&b));
    server.with(|s| {
        assert_eq!(s.of("event").len(), 2);
        let e = s.of("event")[0];
        assert_eq!(e["dedup_key"], format!("{ia}/k"));
        assert_eq!(e["session_ext_id"], format!("{ia}/1"));
        let m = s.of("message")[0];
        assert_eq!(m["session_ext_id"], format!("{ia}/1"));
        assert_eq!(m["event_dedup_key"], format!("{ia}/k"));
        assert_eq!(m["key"], "m");
        assert_eq!(s.of("session")[0]["parent_ext_id"], format!("{ia}/0"));
    });
    for (pc, other, title) in [(&a, &ib, "from a"), (&b, &ia, "from b")] {
        let mut want = vec!["k".to_owned(), format!("{other}/k")];
        want.sort();
        assert_eq!(pc.events(), want);
        assert_eq!(pc.title("1"), title);
        assert_eq!(pc.messages(), ["m", "m"]);
        assert_eq!(
            pc.column(&format!(
                "SELECT p.ext_id FROM session s JOIN session p ON p.id = s.parent_session_id
                 WHERE s.ext_id = '{other}/1'"
            )),
            [format!("{other}/0")]
        );
    }
}

#[test]
fn hermes_keys_do_not_reveal_the_provider_address() {
    let hermes = HarnessId::HERMES_AGENT;
    let server = Server::start();
    let (a, b) = (server.pc("a"), server.pc("b"));
    let key = "s:model:lmstudio:https://bob:hunter2@llm.internal/v1:1";
    a.read(
        &hermes,
        &[session(&hermes, "s", "t")],
        &[event(&hermes, key, "s")],
        &[message("m", "s", key)],
    );
    a.sync_ok(PREVIEW);
    b.sync_ok(PREVIEW);
    server.with(|s| {
        assert_eq!(
            s.of("message")[0]["event_dedup_key"],
            s.of("event")[0]["dedup_key"]
        );
        for r in &s.log {
            assert!(!r.body.to_string().contains("llm.internal"));
        }
    });
    a.sync_full(PREVIEW);
    assert_eq!(a.events(), [key]);
    assert_eq!((b.events().len(), b.messages().len()), (1, 1));
}

#[test]
fn usage_of_copied_sessions_is_not_counted_twice() {
    for harness in COPYABLE_HARNESSES {
        let server = Server::start();
        let (a, b) = (server.pc("a"), server.pc("b"));
        for (pc, key) in [(&a, "a"), (&b, "b")] {
            pc.read(
                &harness,
                &[session(&harness, "s", "t")],
                &[event(&harness, key, "s")],
                &[message(key, "s", key)],
            );
        }
        a.read(&harness, &[], &[event(&harness, "x", "only a")], &[]);
        for _ in 0..2 {
            a.sync_ok(METADATA);
            b.sync_ok(METADATA);
        }
        assert_eq!(a.events(), ["a", "x"]);
        let events = b.events();
        assert_eq!(events.len(), 2, "{harness:?}");
        assert!(events.contains(&"b".to_owned()));
        assert_eq!(
            (a.messages(), b.messages()),
            (vec!["a".into()], vec!["b".into()])
        );
    }
}

#[test]
fn bad_records_are_skipped_and_counted() {
    let server = Server::start();
    let pc = server.pc("a");
    let e = event(&CC, "bad", "s");
    let s = session(&CC, "bad", "t");
    let m = json!({"harness": "codex", "session_ext_id": "s", "key": "good",
                   "ts": "2026-01-01T10:00:00Z", "role": "user", "kind": null,
                   "tool_name": null, "preview": null, "event_dedup_key": null});
    let bad: Vec<(&str, Value)> = vec![
        ("event", json!("text")),
        ("event", json!({"harness": "codex"})),
        ("event", wire(&e, &[("dedup_key", json!(""))])),
        ("event", wire(&e, &[("harness", json!(""))])),
        (
            "event",
            wire(&e, &[("session_ext_id", json!("x".repeat(1025)))]),
        ),
        ("event", wire(&e, &[("input_tokens", json!(u64::MAX))])),
        ("event", wire(&e, &[("output_tokens", json!(-1))])),
        (
            "event",
            wire(&e, &[("ts", json!("-000100-01-01T00:00:00Z"))]),
        ),
        ("event", wire(&e, &[("ts", json!("9999-01-01T00:00:00Z"))])),
        (
            "event",
            wire(
                &e,
                &[("reported_cost", json!("79228162514264337593543950335"))],
            ),
        ),
        ("event", wire(&e, &[("reported_cost", json!("-1"))])),
        ("session", wire(&s, &[("ext_id", json!(""))])),
        ("session", wire(&s, &[("started_at", json!("soon"))])),
        ("message", wire(&m, &[("role", json!("king"))])),
        ("message", wire(&m, &[("key", json!(""))])),
        ("invoice", json!({})),
    ];
    let n = bad.len() as u64;
    server.with(|state| {
        for (i, (kind, data)) in bad.into_iter().enumerate() {
            state.add_raw(kind, &i.to_string(), data);
        }
        state.add_raw("message", "good", m);
        state.add_raw("event", "good", wire(&event(&CC, "good", "s"), &[]));
    });
    let out = pc.sync_ok(METADATA);
    assert_eq!((out.pulled, out.skipped), (counts(0, 1, 1), n));
    assert_eq!(pc.events(), ["good"]);
    assert_eq!(pc.sync_ok(METADATA).skipped, 0);
}

#[test]
fn a_page_without_progress_is_an_error() {
    let server = Server::start();
    let pc = server.pc("a");
    for (next, has_more) in [(0, true), (-1, false)] {
        let page = json!({"server_id": "one", "records": [], "next": next, "has_more": has_more});
        server.once("/changes", Reply::Json(200, page));
        assert_eq!(pc.sync(METADATA).error, Some(SyncError::UnexpectedAnswer));
    }
}

#[test]
fn a_pull_that_fails_halfway_resumes() {
    let server = Server::start();
    let (a, b) = (server.pc("a"), server.pc("b"));
    a.read(&CC, &[], &events("e", 2500, "s"), &[]);
    a.sync_ok(METADATA);
    server.hook(|r| {
        let since: i64 = r.query.get("since")?.parse().unwrap();
        (since >= 2000).then_some(Reply::Drop)
    });
    let out = b.sync(METADATA);
    assert!(matches!(out.error, Some(SyncError::Unreachable(_))));
    let stored = out.pulled.events;
    assert!((1990..2000).contains(&stored), "{stored}");
    assert_eq!(b.events().len() as u64, stored);
    assert_eq!(b.store().sync_state().unwrap().cursor, 2000);
    assert_eq!(last_sync(b.data()), None);

    server.unhook();
    server.clear_log();
    let out = b.sync_ok(METADATA);
    assert_eq!(out.pulled.events, 2500 - stored);
    server.with(|s| assert_eq!(s.log[0].query["since"], "2000"));
    assert_eq!(server.sent("/changes"), 1);
}

#[test]
fn cancel_stops_between_requests() {
    let server = Server::start();
    let pc = server.pc("a");
    pc.read(&CC, &[session(&CC, "s", "t")], &events("e", 4500, "s"), &[]);
    let cancel = Arc::new(AtomicBool::new(false));
    let (flag, seen) = (Arc::clone(&cancel), AtomicUsize::new(0));
    server.hook(move |r| {
        if r.body["events"].is_array() && seen.fetch_add(1, Ordering::Relaxed) == 1 {
            flag.store(true, Ordering::Relaxed);
        }
        None
    });
    server.clear_log();
    let out = sync(pc.data(), METADATA, false, &cancel);
    assert_eq!(out.error, Some(SyncError::Cancelled));
    assert_eq!(out.pushed, counts(1, 4000, 0));
    assert_eq!(server.with(|s| s.log.len()), 3);
    assert_eq!(pc.sync_ok(METADATA).pushed.events, 500);

    server.clear_log();
    let out = sync(pc.data(), METADATA, false, &AtomicBool::new(true));
    assert_eq!(out.error, Some(SyncError::Cancelled));
    assert_eq!(server.with(|s| s.log.len()), 0);
}

#[test]
fn a_second_sync_is_busy_and_the_database_stays_writable() {
    let server = Server::start();
    let pc = server.pc("a");
    pc.read(&CC, &[], &events("e", 3, "s"), &[]);
    let (started, on_start) = mpsc::channel();
    let (resume, on_resume) = mpsc::channel::<()>();
    server.hook(move |r| {
        if r.records() > 0 && !r.body["events"].is_null() {
            started.send(()).unwrap();
            on_resume.recv().unwrap();
        }
        None
    });
    std::thread::scope(|scope| {
        let first = scope.spawn(|| pc.sync(METADATA));
        on_start.recv_timeout(Duration::from_secs(20)).unwrap();
        assert_eq!(pc.sync(METADATA).error, Some(SyncError::Busy));
        let raw = rusqlite::Connection::open(tbt_store::paths::db_path(pc.data())).unwrap();
        raw.busy_timeout(Duration::ZERO).unwrap();
        raw.execute_batch("BEGIN IMMEDIATE; ROLLBACK;").unwrap();
        resume.send(()).unwrap();
        assert_eq!(first.join().unwrap().error, None);
    });
}

#[test]
fn connecting_checks_the_server_first() {
    let server = Server::start();
    let pc = Pc::new();
    let try_connect = |url: &str, password: &str, device: &str| {
        connect(pc.data(), url, " me ", password, device).unwrap_err()
    };
    for device in ["", "  ", &"x".repeat(65)] {
        assert_eq!(
            try_connect(&server.url, PASSWORD, device),
            SyncError::InvalidDevice
        );
    }
    assert_eq!(
        try_connect("example.com", PASSWORD, "a"),
        SyncError::InvalidUrl
    );
    assert_eq!(server.with(|s| s.log.len()), 0);
    assert_eq!(
        try_connect(&server.url, "wrong", "a"),
        SyncError::BadCredentials
    );
    server.with(|s| s.setup_required = true);
    assert_eq!(
        try_connect(&server.url, PASSWORD, "a"),
        SyncError::SetupRequired
    );
    server.with(|s| s.protocol = 2);
    let error = try_connect(&server.url, PASSWORD, "a");
    assert_eq!(error, SyncError::WrongProtocol(2));
    assert!(error.to_string().contains("Update TokenBurnTrack"));
    assert!(
        SyncError::WrongProtocol(0)
            .to_string()
            .contains("Update the sync server")
    );
    server.with(|s| (s.protocol, s.setup_required) = (1, false));
    server.once("/info", error_page(404));
    assert_eq!(
        try_connect(&server.url, PASSWORD, "a"),
        SyncError::UnexpectedAnswer
    );
    server.once("/login", Reply::Raw(429, "Retry-After: 42", String::new()));
    assert_eq!(
        try_connect(&server.url, PASSWORD, "a"),
        SyncError::TooManyAttempts { seconds: 42 }
    );
    server.once(
        "/login",
        Reply::Json(
            422,
            json!({"error": {"code": "invalid", "message": format!("not {PASSWORD}")}}),
        ),
    );
    let error = try_connect(&server.url, PASSWORD, "a");
    assert!(!format!("{error} {error:?}").contains(PASSWORD));
    assert_eq!(Account::load(pc.data()), Ok(None));

    let url = format!("{}/api/v1/", server.url);
    let account = connect(pc.data(), &url, " me ", PASSWORD, " a ").unwrap();
    assert_eq!(
        (account.url.as_str(), account.username.as_str()),
        (server.url.as_str(), "me")
    );
    assert_eq!(account.device, "a");
    let file = std::fs::read_to_string(pc.data().join("sync_account.json")).unwrap();
    assert!(!file.contains(PASSWORD));
}

fn error_page(status: u16) -> Reply {
    Reply::Raw(status, "Content-Type: text/html", "<html>".into())
}

#[test]
fn redirects_are_reported_and_not_followed() {
    let server = Server::start();
    let pc = server.pc("a");
    let to = |status, location| Reply::Raw(status, location, String::new());
    let want = SyncError::Redirected("https://sync.example.com".into());
    server.once(
        "/info",
        to(301, "Location: https://sync.example.com/api/v1/info"),
    );
    let error = connect(pc.data(), &server.url, "me", PASSWORD, "a").unwrap_err();
    assert_eq!(error, want);
    for status in [302, 308] {
        server.once(
            "/login",
            to(status, "Location: https://sync.example.com/api/v1/login"),
        );
        let error = connect(pc.data(), &server.url, "me", PASSWORD, "a").unwrap_err();
        assert_eq!(error, want);
    }
    server.once("/changes", to(302, "Location: /tbt/api/v1/changes?since=0"));
    assert_eq!(
        pc.sync(METADATA).error,
        Some(SyncError::Redirected(format!("{}/tbt", server.url)))
    );
    server.once("/changes", to(302, "Location: /sso"));
    assert_eq!(pc.sync(METADATA).error, Some(SyncError::UnexpectedAnswer));
}

#[test]
fn disconnecting_always_removes_the_token() {
    let server = Server::start();
    let pc = server.pc("a");
    assert_eq!(disconnect(pc.data()), Ok(true));
    assert!(server.with(|s| s.tokens.is_empty()));
    assert_eq!(token(&pc), None);
    assert_eq!(disconnect(pc.data()), Ok(true));

    let pc = server.pc("b");
    server.once("/logout", Reply::Drop);
    assert_eq!(disconnect(pc.data()), Ok(false));
    assert_eq!(token(&pc), None);
    assert_eq!(server.with(|s| s.tokens.len()), 1);
    assert_eq!(disconnect(Pc::new().data()), Ok(true));
}

#[test]
#[ignore = "needs TBT_SYNC_TEST_URL, TBT_SYNC_TEST_USER and TBT_SYNC_TEST_PASSWORD"]
fn real_server() {
    let var = |name: &str| std::env::var(format!("TBT_SYNC_TEST_{name}")).unwrap();
    let (url, user, password) = (var("URL"), var("USER"), var("PASSWORD"));
    let (a, b) = (Pc::new(), Pc::new());
    let tag = a.store().sync_state().unwrap().machine_id;
    let wrong = connect(a.data(), &url, &user, "not the password", "a");
    assert_eq!(wrong, Err(SyncError::BadCredentials));
    for (pc, name) in [(&a, "a"), (&b, "b")] {
        connect(pc.data(), &url, &user, &password, &format!("{name}-{tag}")).unwrap();
        pc.sync_ok(PREVIEW);
    }
    two_pcs(&a, &b, &tag);

    let goose = HarnessId::GOOSE;
    for pc in [&a, &b] {
        pc.read(&goose, &[], &[event(&goose, "k", "1")], &[]);
    }
    for _ in 0..2 {
        a.sync_ok(PREVIEW);
        b.sync_ok(PREVIEW);
    }
    for pc in [&a, &b] {
        let sql = "SELECT COUNT(*) FROM usage_event WHERE harness_id = 'goose'
                   AND dedup_key LIKE '%k'";
        assert_eq!(pc.column(sql), ["2"]);
    }

    a.read(&CC, &[], &events(&tag, 2500, &tag), &[]);
    assert_eq!(a.sync_ok(METADATA).pushed.events, 2500);
    assert_eq!(b.sync_ok(METADATA).pulled.events, 2500);

    let before = b.events();
    let full = b.sync_full(PREVIEW);
    assert_eq!((full.error, full.skipped), (None, 0));
    assert_eq!(full.pushed, counts(0, 0, 0));
    assert_eq!(b.events(), before);

    let used = token(&b);
    assert_eq!(disconnect(b.data()), Ok(true));
    let mut account = Account::load(b.data()).unwrap().unwrap();
    account.token = used;
    let file = b.data().join("sync_account.json");
    std::fs::write(file, serde_json::to_vec(&account).unwrap()).unwrap();
    assert_eq!(b.sync(PREVIEW).error, Some(SyncError::Unauthorized));
    assert_eq!(token(&b), None);
    assert_eq!(disconnect(a.data()), Ok(true));
}
