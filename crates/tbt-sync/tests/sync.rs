mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};
use support::*;
use tbt_core::{HarnessId, PrivacyLevel};
use tbt_store::{COPYABLE_HARNESSES, SyncState};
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

fn session_tokens(pc: &Pc, session: &str) -> String {
    pc.column(&format!(
        "SELECT COALESCE(SUM(e.input_tokens), 0) FROM usage_event e
         JOIN session s ON s.id = e.session_id WHERE s.ext_id = '{session}'"
    ))
    .remove(0)
}

fn hourly_tokens(pc: &Pc, session: &str) -> Vec<String> {
    pc.column(&format!(
        "SELECT substr(hour, 12, 2) || '=' || SUM(input_tokens) FROM hourly_usage
         WHERE model = '{session}' GROUP BY hour ORDER BY hour"
    ))
}

fn reread_after_deleting_the_database(a: &Pc, c: &Pc, harness: &HarnessId, s: &str) {
    a.read(harness, &[], &[turn(harness, s, "10:00", 1000)], &[]);
    a.sync_ok(METADATA);
    c.sync_ok(METADATA);
    assert_eq!(session_tokens(c, s), "1000");
    a.delete_database();
    a.read(harness, &[], &[turn(harness, s, "12:00", 1600)], &[]);
    a.sync_ok(METADATA);
    c.sync_ok(METADATA);
    for pc in [a, c] {
        assert_eq!(session_tokens(pc, s), "1600", "{harness:?}");
        assert_eq!(hourly_tokens(pc, s), ["12=1600"]);
    }
}

fn session_read_on_two_pcs(a: &Pc, b: &Pc, c: &Pc, harness: &HarnessId, s: &str, a_first: bool) {
    a.read(harness, &[], &[turn(harness, s, "10:00", 1000)], &[]);
    a.read(harness, &[], &[turn(harness, s, "11:00", 600)], &[]);
    b.read(harness, &[], &[turn(harness, s, "12:00", 1600)], &[]);
    for pc in if a_first { [a, b] } else { [b, a] } {
        pc.sync_ok(METADATA);
        c.sync_ok(METADATA);
        assert_eq!(session_tokens(c, s), "1600", "{harness:?} {a_first}");
    }
    assert_eq!(hourly_tokens(c, s), ["10=1000", "11=600"]);
    for pc in [a, b] {
        pc.sync_ok(METADATA);
    }
    assert_eq!(hourly_tokens(a, s), ["10=1000", "11=600"]);
    assert_eq!(hourly_tokens(b, s), ["12=1600"]);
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

    connect(pc.data(), &server.url, "me", PASSWORD, "a", None).unwrap();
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
            s.of("usage")[0]["events"][0]["dedup_key"]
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
fn usage_read_again_after_deleting_the_database_counts_once() {
    for harness in COPYABLE_HARNESSES {
        let server = Server::start();
        let (a, c) = (server.pc("a"), server.pc("c"));
        reread_after_deleting_the_database(&a, &c, &harness, "s");
        let late = server.pc("late");
        late.sync_ok(METADATA);
        assert_eq!(hourly_tokens(&late, "s"), ["12=1600"]);
    }
}

#[test]
fn a_session_on_two_pcs_counts_once_on_a_third() {
    for harness in COPYABLE_HARNESSES {
        for a_first in [true, false] {
            let server = Server::start();
            let (a, b, c) = (server.pc("a"), server.pc("b"), server.pc("c"));
            session_read_on_two_pcs(&a, &b, &c, &harness, "s", a_first);
            let late = server.pc("late");
            late.sync_ok(METADATA);
            assert_eq!(hourly_tokens(&late, "s"), ["10=1000", "11=600"]);
        }
    }
}

#[test]
fn usage_doubled_by_an_older_version_is_repaired() {
    for harness in COPYABLE_HARNESSES {
        let server = Server::start();
        let (a, c) = (server.pc("a"), server.pc("c"));
        let old = json!({"events": [
            wire(&turn(&harness, "s", "10:00", 1000), &[]),
            wire(&turn(&harness, "s", "12:00", 1600), &[]),
            wire(&turn(&harness, "gone", "10:00", 70), &[]),
        ]});
        server.with(|s| drop(s.push(&old)));
        c.sync_ok(METADATA);
        assert_eq!(session_tokens(&c, "s"), "2600");

        a.read(&harness, &[], &[turn(&harness, "s", "12:00", 1600)], &[]);
        a.sync_ok(METADATA);
        server.with(|s| {
            drop(s.push(&old));
            assert_eq!((s.of("event").len(), s.of("usage").len()), (1, 1));
        });
        c.sync_ok(METADATA);
        assert_eq!(hourly_tokens(&c, "s"), ["12=1600"]);
        assert_eq!(session_tokens(&c, "gone"), "70");
    }
}

#[test]
fn reading_a_session_replaces_its_pulled_usage_record() {
    for harness in COPYABLE_HARNESSES {
        let server = Server::start();
        let (a, c) = (server.pc("a"), server.pc("c"));
        a.read(&harness, &[], &[turn(&harness, "s", "10:00", 1000)], &[]);
        a.sync_ok(METADATA);
        c.sync_ok(METADATA);
        c.read(&harness, &[], &[turn(&harness, "s", "12:00", 1600)], &[]);
        assert_eq!(hourly_tokens(&c, "s"), ["12=1600"]);
        a.read(&harness, &[], &[turn(&harness, "s", "13:00", 900)], &[]);
        a.sync_ok(METADATA);
        let out = c.sync_ok(METADATA);
        assert_eq!((out.pushed.events, out.pulled.events), (0, 0));
        assert_eq!(hourly_tokens(&c, "s"), ["12=1600"]);
    }
}

#[test]
fn an_interrupted_push_repeats_the_usage_records() {
    let grok = HarnessId::GROK_BUILD;
    for lost_answer in [true, false] {
        let server = Server::start();
        let (a, c) = (server.pc("a"), server.pc("c"));
        a.read(&grok, &[], &[turn(&grok, "s", "10:00", 1000)], &[]);
        a.read(&CC, &[], &[event(&CC, "e", "other")], &[]);
        server.hook(move |r| match lost_answer {
            true => r.body["usage"].is_array().then_some(Reply::HandleThenDrop),
            false => r.body["events"].is_array().then_some(Reply::Drop),
        });
        let out = a.sync(METADATA);
        assert!(matches!(out.error, Some(SyncError::Unreachable(_))));
        assert_eq!(a.store().sync_state().unwrap().pushed_event, 0);
        server.unhook();
        server.clear_log();
        assert_eq!(a.sync_ok(METADATA).pushed.events, 1);
        server.with(|s| {
            assert!(s.log.iter().any(|r| r.body["usage"].is_array()));
            assert_eq!((s.of("usage").len(), s.of("event").len()), (1, 1));
        });
        c.sync_ok(METADATA);
        assert_eq!(session_tokens(&c, "s"), "1000");
        server.clear_log();
        a.sync_ok(METADATA);
        assert_eq!(server.sent("/push"), 0);
    }
}

#[test]
fn usage_records_are_sent_in_limited_batches() {
    let zed = HarnessId::ZED;
    let server = Server::start();
    let pc = server.pc("a");
    for (session, n) in [("a", 1200), ("b", 700), ("c", 700), ("d", 2100), ("e", 1)] {
        let list: Vec<_> = (0..n)
            .map(|i| event(&zed, &format!("{session}{i}"), session))
            .collect();
        pc.read(&zed, &[], &list, &[]);
    }
    assert_eq!(pc.sync_ok(METADATA).pushed.events, 4701);
    let sent = |s: &mut State| -> Vec<usize> {
        s.log
            .iter()
            .filter_map(|r| r.body["usage"].as_array())
            .map(Vec::len)
            .collect()
    };
    assert_eq!(server.with(sent), [2, 1, 1, 1]);
    server.clear_log();
    server.hook(|r| (r.records() > 1).then(|| Reply::Raw(413, "", String::new())));
    let out = pc.sync_full(METADATA);
    assert_eq!((out.error, out.skipped), (None, 0));
}

#[test]
fn a_refused_usage_record_is_skipped() {
    let zed = HarnessId::ZED;
    let server = Server::start();
    let pc = server.pc("a");
    let mut list: Vec<_> = (0..30)
        .map(|i| event(&zed, &format!("k{i}"), &format!("s{i}")))
        .collect();
    list.push(event(&zed, "fine", "invalid"));
    list.push(event(&zed, &"x".repeat(1025), "invalid"));
    pc.read(&zed, &[], &list, &[]);
    server.hook(|r| {
        let usage = r.body["usage"].as_array()?;
        let refused = usage.iter().any(|u| u["session_ext_id"] == "s7");
        refused.then(|| error(422, "invalid"))
    });
    let out = pc.sync_ok(METADATA);
    assert_eq!((out.pushed.events, out.skipped), (29, 2));
    assert_eq!(pc.sync_ok(METADATA).skipped, 0);

    server.hook(|r| r.body["usage"].is_array().then(|| error(422, "invalid")));
    let out = pc.sync_full(METADATA);
    assert!(matches!(out.error, Some(SyncError::Invalid(_))));
    server.unhook();
    let out = pc.sync_ok(METADATA);
    assert_eq!((out.pushed.events, out.skipped), (1, 1));
}

#[test]
fn a_server_with_another_protocol_gets_nothing() {
    let server = Server::start();
    let pc = server.pc("a");
    let grok = HarnessId::GROK_BUILD;
    pc.read(&CC, &[session(&CC, "s", "t")], &events("e", 3, "s"), &[]);
    pc.sync_ok(METADATA);
    pc.read(&grok, &[], &[turn(&grok, "g", "10:00", 1000)], &[]);
    let state = |pc: &Pc| -> (SyncState, usize) {
        let store = pc.store();
        let pending = store.sessions_to_push(false).unwrap().len();
        (store.sync_state().unwrap(), pending)
    };
    let before = state(&pc);
    server.clear_log();
    let check = |want: SyncError| {
        for out in [pc.sync(METADATA), pc.sync_full(METADATA)] {
            assert_eq!(out.error, Some(want.clone()));
        }
        assert_eq!((server.sent("/push"), server.sent("/changes")), (0, 0));
        assert_eq!(state(&pc), before);
        assert!(token(&pc).is_some());
    };
    server.with(|s| s.protocol = 1);
    check(SyncError::WrongProtocol(1));
    server.with(|s| s.protocol = 2);
    for status in [401, 403, 404] {
        server.hook(move |r| r.path.ends_with("/info").then(|| error_page(status)));
        check(SyncError::UnexpectedAnswer);
    }
    server.hook(|r| r.path.ends_with("/info").then(|| error_page(502)));
    check(SyncError::Server { status: 502 });
    server.unhook();
    assert_eq!(pc.sync_ok(METADATA).pushed.events, 1);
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
    let usage = |events: &[Value]| json!({"harness": "claude_code", "session_ext_id": "s", "events": events});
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
        ("usage", usage(&[])),
        ("usage", usage(&[wire(&e, &[("harness", json!("zed"))])])),
        (
            "usage",
            usage(&[
                wire(&e, &[]),
                wire(&e, &[("session_ext_id", json!("other"))]),
            ]),
        ),
        (
            "usage",
            usage(&[wire(&e, &[]), wire(&e, &[("dedup_key", json!(""))])]),
        ),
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
    server.with(|s| assert_eq!(s.log[1].query["since"], "2000"));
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
    assert_eq!(server.with(|s| s.log.len()), 4);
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
        connect(pc.data(), url, " me ", password, device, None).unwrap_err()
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
    server.with(|s| s.protocol = 3);
    let error = try_connect(&server.url, PASSWORD, "a");
    assert_eq!(error, SyncError::WrongProtocol(3));
    assert!(error.to_string().contains("Update TokenBurnTrack"));
    assert!(
        SyncError::WrongProtocol(1)
            .to_string()
            .contains("Update the sync server")
    );
    server.with(|s| (s.protocol, s.setup_required) = (2, false));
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
    let account = connect(pc.data(), &url, " me ", PASSWORD, " a ", None).unwrap();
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
    let error = connect(pc.data(), &server.url, "me", PASSWORD, "a", None).unwrap_err();
    assert_eq!(error, want);
    for status in [302, 308] {
        server.once(
            "/login",
            to(status, "Location: https://sync.example.com/api/v1/login"),
        );
        let error = connect(pc.data(), &server.url, "me", PASSWORD, "a", None).unwrap_err();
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
fn a_redirect_to_https_never_gets_the_token() {
    let server = Server::start();
    let pc = server.pc("a");
    server.clear_log();
    server.hook(|r| {
        let location = "Location: https://sync.example.com/api/v1/info";
        r.path
            .ends_with("/info")
            .then(|| Reply::Raw(307, location, String::new()))
    });
    assert_eq!(
        pc.sync(METADATA).error,
        Some(SyncError::Redirected("https://sync.example.com".into()))
    );
    assert_eq!(disconnect(pc.data()), Ok(false));
    assert_eq!(token(&pc), None);
    assert_eq!(server.sent("/info"), 2);
    assert!(server.with(|s| s.log.iter().all(|r| r.token.is_none())));
}

#[test]
fn disconnecting_works_with_another_protocol() {
    let server = Server::start();
    let pc = server.pc("a");
    server.with(|s| s.protocol = 3);
    assert_eq!(disconnect(pc.data()), Ok(true));
    assert!(server.with(|s| s.tokens.is_empty()));
}

#[test]
fn only_the_trusted_certificate_is_accepted() {
    let certificate = Certificate::expired();
    let trusted = certificate.fingerprint.as_str();
    let server = Server::start_tls("127.0.0.1", &certificate);
    let pc = Pc::new();
    let try_connect = |trusted| connect(pc.data(), &server.url, "me", PASSWORD, "a", trusted);
    let unknown = SyncError::UntrustedCertificate {
        fingerprint: trusted.to_owned(),
    };
    let other = Certificate::expired();
    assert_eq!(try_connect(None), Err(unknown.clone()));
    assert_eq!(try_connect(Some(&other.fingerprint)), Err(unknown));
    assert_eq!(server.with(|s| s.log.len()), 0);
    assert_eq!(Account::load(pc.data()), Ok(None));

    let account = try_connect(Some(trusted)).unwrap();
    assert_eq!(account.certificate.as_deref(), Some(trusted));
    pc.read(&CC, &[], &events("e", 3, "s"), &[]);
    assert_eq!(pc.sync_ok(METADATA).pushed.events, 3);

    server.clear_log();
    server.use_certificate(&other, rustls::ALL_VERSIONS);
    assert_eq!(pc.sync(METADATA).error, Some(SyncError::CertificateChanged));
    assert!(token(&pc).is_some());
    assert_eq!(server.with(|s| s.log.len()), 0);

    server.use_certificate(&certificate, rustls::ALL_VERSIONS);
    assert_eq!(disconnect(pc.data()), Ok(true));
    assert!(server.with(|s| s.tokens.is_empty()));

    try_connect(Some(trusted)).unwrap();
    server.clear_log();
    server.use_certificate(&other, rustls::ALL_VERSIONS);
    assert_eq!(disconnect(pc.data()), Ok(false));
    assert_eq!(token(&pc), None);
    assert_eq!(server.with(|s| s.log.len()), 0);
}

#[test]
fn a_copied_certificate_without_its_key_is_refused() {
    let certificate = Certificate::expired();
    let trusted = certificate.fingerprint.clone();
    let server = Server::start_tls("127.0.0.1", &certificate);
    let copy = certificate.with_key_of(Certificate::expired());
    let pc = Pc::new();
    for version in rustls::ALL_VERSIONS {
        server.use_certificate(&copy, &[version]);
        let result = connect(pc.data(), &server.url, "me", PASSWORD, "a", Some(&trusted));
        assert!(
            matches!(&result, Err(SyncError::Unreachable(e)) if e.contains("BadSignature")),
            "{result:?}"
        );
    }
    assert_eq!(server.with(|s| s.log.len()), 0);
}

#[test]
fn an_ipv6_address_works_over_tls() {
    let certificate = Certificate::expired();
    let server = Server::start_tls("[::1]", &certificate);
    let trusted = Some(certificate.fingerprint.as_str());
    let pc = Pc::new();
    connect(pc.data(), &server.url, "me", PASSWORD, "a", trusted).unwrap();
    pc.sync_ok(METADATA);
}

#[test]
#[ignore = "needs TBT_SYNC_TEST_URL, TBT_SYNC_TEST_USER and TBT_SYNC_TEST_PASSWORD"]
fn real_server() {
    let var = |name: &str| std::env::var(format!("TBT_SYNC_TEST_{name}")).unwrap();
    let (url, user, password) = (var("URL"), var("USER"), var("PASSWORD"));
    let trusted = std::env::var("TBT_SYNC_TEST_FINGERPRINT").ok();
    let trusted = trusted.as_deref();
    let (a, b) = (Pc::new(), Pc::new());
    let tag = a.store().sync_state().unwrap().machine_id;
    let wrong = connect(a.data(), &url, &user, "not the password", "a", trusted);
    assert_eq!(wrong, Err(SyncError::BadCredentials));
    let join = |pc: &Pc, name: &str| {
        let device = format!("{name}-{tag}");
        connect(pc.data(), &url, &user, &password, &device, trusted).unwrap();
    };
    for (pc, name) in [(&a, "a"), (&b, "b")] {
        join(pc, name);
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

    let c = Pc::new();
    join(&c, "c");
    for harness in COPYABLE_HARNESSES {
        let s = |name: &str| format!("{tag}-{}-{name}", harness.as_str());
        session_read_on_two_pcs(&a, &b, &c, &harness, &s("a-first"), true);
        session_read_on_two_pcs(&a, &b, &c, &harness, &s("b-first"), false);
        let d = Pc::new();
        join(&d, "d");
        reread_after_deleting_the_database(&d, &c, &harness, &s("reread"));
        assert_eq!(disconnect(d.data()), Ok(true));
    }
    assert_eq!(disconnect(c.data()), Ok(true));
    b.sync_ok(PREVIEW);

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
