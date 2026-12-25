mod common;

use std::path::Path;

use common::*;
use rusqlite::Connection;
use tbt_core::{
    HarnessId, Hour, MessageRecord, MessageRole, PricedEvent, PrivacyLevel, ProjectId, SessionId,
    SessionUpsert, UsageEvent,
};
use tbt_store::{DayBundle, Store, StoreError};

const META: PrivacyLevel = PrivacyLevel::MetadataOnly;
const GOOSE: HarnessId = HarnessId::GOOSE;

fn catalog(e: UsageEvent) -> PricedEvent {
    let cost = i64::try_from(e.tokens().total()).unwrap();
    priced(e, cost, Some(1))
}

fn usage(harness: &HarnessId, key: &str, session: &str, at: &str) -> UsageEvent {
    UsageEvent {
        harness: harness.clone(),
        ..event(key, session, at)
    }
}

fn session(harness: &HarnessId, ext_id: &str, start: &str) -> SessionUpsert {
    SessionUpsert {
        started_at: Some(ts(start)),
        ..SessionUpsert::new(harness.clone(), ext_id)
    }
}

fn message(session: &str, key: &str, at: &str, event: Option<&str>) -> MessageRecord {
    MessageRecord {
        session_ext_id: session.into(),
        key: key.into(),
        ts: ts(at),
        role: MessageRole::Assistant,
        kind: None,
        tool_name: None,
        preview: Some("secret".into()),
        event_dedup_key: event.map(Into::into),
    }
}

fn read(
    db: &mut Db,
    harness: &HarnessId,
    sessions: &[SessionUpsert],
    events: &[UsageEvent],
    messages: &[MessageRecord],
) {
    let mut tx = db
        .store
        .begin_source_tx(harness, Path::new("/log"))
        .unwrap();
    for s in sessions {
        let project = tx.upsert_project(s.project_path.as_deref()).unwrap();
        let id = tx.upsert_session(s, project).unwrap();
        for (linked, parent) in [(&s.parent_ext_id, true), (&s.resumed_from_ext_id, false)] {
            let Some(ext) = linked else { continue };
            let to: SessionId = match tx.session_id(harness, ext).unwrap() {
                Some(to) => to,
                None => tx
                    .upsert_session(
                        &session(harness, ext, "2026-01-01T00:00:00Z"),
                        ProjectId::NONE,
                    )
                    .unwrap(),
            };
            if parent {
                tx.set_parent_session(id, to).unwrap();
            } else {
                tx.link_resumed_session(id, to).unwrap();
            }
        }
    }
    let priced: Vec<PricedEvent> = events.iter().cloned().map(catalog).collect();
    tx.insert_events(&priced).unwrap();
    tx.insert_messages(messages).unwrap();
    tx.commit().unwrap();
}

/// Sends every day whose hash the receiver does not have. Returns the days and new events.
fn pull(to: &mut Store, from: &Store, machine: &str) -> (usize, usize) {
    let have = to.imported_days(machine).unwrap();
    let mut done = (0, 0);
    for (day, hash) in from.day_manifest(META).unwrap() {
        if have.get(&day) == Some(&hash) {
            continue;
        }
        let bundle = from.export_day(machine, day, META).unwrap();
        assert_eq!(bundle.hash, hash);
        done.0 += 1;
        done.1 += to
            .import_day(over_the_wire(&bundle), catalog, META)
            .unwrap();
        assert_eq!(to.imported_days(machine).unwrap()[&day], hash);
    }
    done
}

fn over_the_wire(bundle: &DayBundle) -> DayBundle {
    serde_json::from_str(&serde_json::to_string(bundle).unwrap()).unwrap()
}

fn sync(a: &mut Db, b: &mut Db) -> (usize, usize) {
    let to_b = pull(&mut b.store, &a.store, "a");
    let to_a = pull(&mut a.store, &b.store, "b");
    (to_b.1, to_a.1)
}

fn events(conn: &Connection) -> Vec<(String, String, String, i64)> {
    conn.prepare(
        "SELECT e.dedup_key, s.ext_id, e.ts, e.cost_micros
         FROM usage_event e JOIN session s ON s.id = e.session_id
         ORDER BY e.harness_id, e.dedup_key",
    )
    .unwrap()
    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

fn rollups(conn: &Connection) -> Vec<Vec<String>> {
    [
        "SELECT * FROM hourly_usage ORDER BY 1, 2, 3, 4",
        "SELECT * FROM hourly_model_usage ORDER BY 1, 2, 3, 4, 5, 6",
        "SELECT * FROM hourly_session_usage ORDER BY 1, 2, 3",
        "SELECT * FROM session_model ORDER BY 1, 2",
        "SELECT id, events, input_tokens, output_tokens, cache_write_tokens, cache_read_tokens,
                cost_micros, unpriced_events, active_seconds FROM session ORDER BY id",
    ]
    .iter()
    .map(|sql| {
        let mut stmt = conn.prepare(sql).unwrap();
        let columns = stmt.column_count();
        stmt.query_map([], |r| {
            (0..columns)
                .map(|i| Ok(format!("{:?}", r.get_ref(i)?)))
                .collect::<rusqlite::Result<Vec<_>>>()
                .map(|c| c.join("|"))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    })
    .collect()
}

fn assert_rollups_match_events(db: &mut Db) {
    let raw = db.raw();
    let kept = rollups(&raw);
    let ids = |sql: &str| -> Vec<String> {
        raw.prepare(sql)
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    let sessions: Vec<SessionId> = ids("SELECT CAST(id AS TEXT) FROM session")
        .iter()
        .map(|id| SessionId(id.parse().unwrap()))
        .collect();
    let hours: Vec<Hour> = ids("SELECT ts FROM usage_event")
        .iter()
        .map(|t| Hour::containing(ts(t)))
        .collect();
    let mut tx = db.store.begin_recompute_tx().unwrap();
    tx.rebuild_session_totals(&sessions).unwrap();
    tx.rebuild_hourly(&hours).unwrap();
    tx.commit().unwrap();
    assert_eq!(rollups(&raw), kept);
}

fn text(conn: &Connection, sql: &str) -> Option<String> {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn title(db: &Db, ext_id: &str) -> Option<String> {
    text(
        &db.raw(),
        &format!("SELECT title FROM session WHERE ext_id = '{ext_id}'"),
    )
}

/// One session read on both PCs, one only here, and a message at each end of a day.
fn two_pcs() -> (Db, Db) {
    let (mut a, mut b) = (Db::new(), Db::new());
    read(
        &mut a,
        &CC,
        &[SessionUpsert {
            project_path: Some("/home/a/repo".into()),
            ..session(&CC, "s1", "2026-05-01T09:00:00Z")
        }],
        &[
            event("shared", "s1", "2026-05-01T10:00:00Z"),
            event("a1", "s1", "2026-05-01T23:59:59.999999999Z"),
            event("a2", "s1", "2026-05-02T00:00:00Z"),
        ],
        &[message("s1", "m1", "2026-05-01T10:00:00Z", Some("shared"))],
    );
    read(
        &mut b,
        &CC,
        &[],
        &[
            event("shared", "s1", "2026-05-01T10:00:00Z"),
            event("b1", "s2", "2026-05-02T12:00:00Z"),
        ],
        &[],
    );
    (a, b)
}

#[test]
fn two_stores_converge_and_repeating_adds_nothing() {
    let (mut a, mut b) = two_pcs();
    assert_eq!(sync(&mut a, &mut b), (2, 1));
    assert_eq!(events(&a.raw()), events(&b.raw()));
    assert_eq!(events(&a.raw()).len(), 4);
    assert_eq!(hourly(&a.raw()).len(), 4);
    let linked = "SELECT e.dedup_key FROM message m JOIN usage_event e ON e.id = m.usage_event_id";
    assert_eq!(text(&b.raw(), linked).as_deref(), Some("shared"));

    // Merged session times can change a hash once more, never the rows.
    sync(&mut a, &mut b);
    assert_eq!(pull(&mut b.store, &a.store, "a"), (0, 0));
    assert_eq!(pull(&mut a.store, &b.store, "b"), (0, 0));

    let before = rollups(&b.raw());
    for day in a.store.day_manifest(META).unwrap().into_keys() {
        let bundle = a.store.export_day("a", day, META).unwrap();
        assert_eq!(b.store.import_day(bundle, catalog, META).unwrap(), 0);
    }
    assert_eq!(rollups(&b.raw()), before);
    assert_eq!(count(&b.raw(), "message"), 1);
    assert_rollups_match_events(&mut a);
    assert_rollups_match_events(&mut b);
}

#[test]
fn days_are_utc_and_split_at_midnight() {
    let (a, _) = two_pcs();
    let days: Vec<(String, usize)> = a
        .store
        .day_manifest(META)
        .unwrap()
        .into_keys()
        .map(|d| {
            let bundle = a.store.export_day("a", d, META).unwrap();
            (d.to_string(), bundle.events.len())
        })
        .collect();
    assert_eq!(
        days,
        [("2026-05-01".to_owned(), 2), ("2026-05-02".to_owned(), 1)]
    );
}

#[test]
fn imported_rows_are_not_exported_but_local_ones_stay_exportable() {
    let (mut a, mut b) = two_pcs();
    sync(&mut a, &mut b);
    let mut keys = Vec::new();
    for day in b.store.day_manifest(META).unwrap().into_keys() {
        let bundle = b.store.export_day("b", day, META).unwrap();
        keys.extend(bundle.events.into_iter().map(|e| e.dedup_key));
        assert!(bundle.messages.is_empty());
    }
    assert_eq!(keys, ["shared", "b1"]);

    let mut c = Db::new();
    pull(&mut c.store, &a.store, "a");
    assert!(c.store.day_manifest(META).unwrap().is_empty());
}

#[test]
fn local_message_stays_local_when_a_peer_sends_it() {
    let (mut a, mut b) = (Db::new(), Db::new());
    let m = [message("s", "m", "2026-05-01T10:00:00Z", None)];
    read(&mut a, &CC, &[], &[], &m);
    read(&mut b, &CC, &[], &[], &m);
    let before = b.store.day_manifest(META).unwrap();
    assert_eq!(before.len(), 1);
    sync(&mut a, &mut b);
    assert_eq!(count(&b.raw(), "message"), 1);
    assert_eq!(b.store.day_manifest(META).unwrap(), before);
}

#[test]
fn hash_does_not_depend_on_insert_order() {
    let (mut a, mut b) = (Db::new(), Db::new());
    let s = [
        session(&CC, "s1", "2026-05-01T09:00:00Z"),
        session(&CC, "s2", "2026-05-01T09:00:00Z"),
    ];
    let e = [
        event("k1", "s1", "2026-05-01T10:00:00Z"),
        event("k2", "s2", "2026-05-01T10:00:00Z"),
    ];
    let m = [
        message("s1", "m1", "2026-05-01T10:00:00Z", Some("k1")),
        message("s2", "m1", "2026-05-01T10:00:00Z", Some("k2")),
    ];
    read(&mut a, &CC, &s, &e, &m);
    let reversed = |i: usize| (s[1 - i].clone(), e[1 - i].clone(), m[1 - i].clone());
    for i in 0..2 {
        let (s, e, m) = reversed(i);
        read(&mut b, &CC, &[s], &[e], &[m]);
    }
    assert_eq!(
        a.store.day_manifest(META).unwrap(),
        b.store.day_manifest(META).unwrap()
    );
}

#[test]
fn restored_backup_heals_on_the_next_sync() {
    let (mut a, mut b) = two_pcs();
    let backup = b.dir.path().join("backup.sqlite");
    b.raw()
        .execute("VACUUM INTO ?1", [backup.to_str().unwrap()])
        .unwrap();
    sync(&mut a, &mut b);
    let want = events(&b.raw());

    let mut restored = Store::open(&backup).unwrap();
    assert_eq!(pull(&mut restored, &a.store, "a").1, 2);
    assert_eq!(events(&Connection::open(&backup).unwrap()), want);

    // The sender goes back to an older state: nothing is lost or added.
    let mut old = Db::new();
    read(
        &mut old,
        &CC,
        &[],
        &[event("shared", "s1", "2026-05-01T10:00:00Z")],
        &[],
    );
    assert_eq!(pull(&mut b.store, &old.store, "a"), (1, 0));
    assert_eq!(events(&b.raw()), want);
    assert_eq!(pull(&mut b.store, &a.store, "a").1, 0);
}

#[test]
fn goose_ids_of_two_databases_are_kept_apart() {
    let (mut a, mut b) = (Db::new(), Db::new());
    for (db, start) in [
        (&mut a, "2026-05-01T09:00:00Z"),
        (&mut b, "2026-05-01T09:30:00Z"),
    ] {
        read(
            db,
            &GOOSE,
            &[
                session(&GOOSE, "20260501_1", start),
                SessionUpsert {
                    parent_ext_id: Some("20260501_1".into()),
                    resumed_from_ext_id: Some("20260501_1".into()),
                    ..session(&GOOSE, "20260501_2", start)
                },
            ],
            &[
                usage(&GOOSE, "ledger:1", "20260501_1", "2026-05-01T10:00:00Z"),
                usage(&GOOSE, "ledger:2", "20260501_2", "2026-05-01T10:00:00Z"),
            ],
            &[message(
                "20260501_1",
                "m",
                "2026-05-01T10:00:00Z",
                Some("ledger:1"),
            )],
        );
    }
    assert_eq!(sync(&mut a, &mut b), (2, 2));
    let keys: Vec<(String, String)> = events(&b.raw())
        .into_iter()
        .map(|(key, session, _, _)| (key, session))
        .collect();
    let pair = |k: &str, s: &str| (k.to_owned(), s.to_owned());
    assert_eq!(
        keys,
        [
            pair("a/ledger:1", "a/20260501_1"),
            pair("a/ledger:2", "a/20260501_2"),
            pair("ledger:1", "20260501_1"),
            pair("ledger:2", "20260501_2"),
        ]
    );
    let raw = b.raw();
    for column in ["parent_session_id", "resumed_from_session_id"] {
        let sql = format!(
            "SELECT p.ext_id FROM session s JOIN session p ON p.id = s.{column}
             WHERE s.ext_id = 'a/20260501_2'"
        );
        assert_eq!(text(&raw, &sql).as_deref(), Some("a/20260501_1"));
    }
    let linked = "SELECT e.dedup_key FROM message m JOIN usage_event e ON e.id = m.usage_event_id
                  WHERE m.imported = 1";
    assert_eq!(text(&raw, linked).as_deref(), Some("a/ledger:1"));
    assert_eq!(sync(&mut a, &mut b), (0, 0));
}

#[test]
fn copied_goose_database_adds_nothing() {
    let (mut a, mut b) = (Db::new(), Db::new());
    let copied = [
        SessionUpsert {
            parent_ext_id: Some("no_usage".into()),
            ..session(&GOOSE, "20260501_1", "2026-05-01T09:00:00Z")
        },
        session(&GOOSE, "no_usage", "2026-05-01T08:00:00Z"),
    ];
    let e = [usage(
        &GOOSE,
        "ledger:1",
        "20260501_1",
        "2026-05-01T10:00:00Z",
    )];
    let m = [message("20260501_1", "m", "2026-05-01T10:00:00Z", None)];
    read(&mut a, &GOOSE, &copied, &e, &m);
    read(&mut b, &GOOSE, &copied, &e, &m);
    let before = (sessions(&b.raw()), rollups(&b.raw()));
    assert_eq!(sync(&mut a, &mut b), (0, 0));
    assert_eq!((sessions(&b.raw()), rollups(&b.raw())), before);
    assert_eq!(count(&b.raw(), "message"), 1);
    assert_eq!(pull(&mut b.store, &a.store, "a"), (0, 0));

    // A new session continues from the copied one, which keeps its local id.
    read(
        &mut a,
        &GOOSE,
        &[SessionUpsert {
            parent_ext_id: Some("20260501_1".into()),
            ..session(&GOOSE, "20260502_1", "2026-05-02T09:00:00Z")
        }],
        &[usage(
            &GOOSE,
            "ledger:2",
            "20260502_1",
            "2026-05-02T10:00:00Z",
        )],
        &[],
    );
    assert_eq!(pull(&mut b.store, &a.store, "a").1, 1);
    let parent = "SELECT p.ext_id FROM session s JOIN session p ON p.id = s.parent_session_id
                  WHERE s.ext_id = 'a/20260502_1'";
    assert_eq!(text(&b.raw(), parent).as_deref(), Some("20260501_1"));
}

#[test]
fn copied_sessions_split_differently_are_left_out() {
    for harness in [
        HarnessId::ZED,
        HarnessId::HERMES_AGENT,
        HarnessId::GROK_BUILD,
    ] {
        let (mut a, mut b) = (Db::new(), Db::new());
        let copied = session(&harness, "s1", "2026-05-01T09:00:00Z");
        let day = "2026-05-01T10:00:00Z";
        read(
            &mut a,
            &harness,
            &[
                copied.clone(),
                session(&harness, "s2", "2026-05-01T09:00:00Z"),
            ],
            &[
                usage(&harness, "s1:100", "s1", day),
                usage(&harness, "s1:200", "s1", day),
                usage(&harness, "s2:50", "s2", day),
            ],
            &[message("s1", "m", day, None)],
        );
        read(
            &mut b,
            &harness,
            &[copied],
            &[usage(&harness, "s1:200", "s1", day)],
            &[],
        );
        assert_eq!(pull(&mut b.store, &a.store, "a").1, 1, "{harness}");
        let keys: Vec<String> = events(&b.raw()).into_iter().map(|e| e.0).collect();
        assert_eq!(keys, ["s1:200", "s2:50"]);
        assert_eq!(count(&b.raw(), "message"), 0);
    }
}

fn titled(title: Option<&str>, end: &str) -> SessionUpsert {
    SessionUpsert {
        title: title.map(Into::into),
        git_branch: title.map(|t| format!("branch-{t}")),
        harness_version: title.map(|t| format!("v-{t}")),
        project_path: title.map(|t| format!("/p/{t}")),
        ended_at: Some(ts(end)),
        ..session(&CC, "s", "2026-05-01T09:00:00Z")
    }
}

#[test]
fn metadata_of_the_later_reader_wins() {
    let metadata = "SELECT concat_ws(' ', title, git_branch, harness_version, p.path)
                    FROM session s JOIN project p ON p.id = s.project_id";
    let all = |t: &str| Some(format!("{t} branch-{t} v-{t} /p/{t}"));
    // The peer's event is later than the local end in every case, which must not matter.
    for (local, local_end, peer, peer_end, want) in [
        (Some("mine"), "20:00", Some("theirs"), "19:00", "mine"),
        (Some("mine"), "20:00", Some("theirs"), "20:00", "mine"),
        (Some("mine"), "18:00", Some("theirs"), "19:00", "theirs"),
        (Some("mine"), "18:00", None, "19:00", "mine"),
        (None, "20:00", Some("theirs"), "19:00", "theirs"),
    ] {
        let (mut a, mut b) = (Db::new(), Db::new());
        let end = |t: &str| format!("2026-05-01T{t}:00Z");
        read(
            &mut a,
            &CC,
            &[titled(peer, &end(peer_end))],
            &[event("a", "s", "2026-05-01T18:30:00Z")],
            &[],
        );
        read(
            &mut b,
            &CC,
            &[titled(local, &end(local_end))],
            &[event("b", "s", "2026-05-01T10:00:00Z")],
            &[],
        );
        pull(&mut b.store, &a.store, "a");
        assert_eq!(
            text(&b.raw(), metadata),
            all(want),
            "{local:?} {local_end} {peer:?} {peer_end}"
        );
    }
}

#[test]
fn changed_title_is_sent_again() {
    let (mut a, mut b) = (Db::new(), Db::new());
    let end = "2026-05-01T11:00:00Z";
    read(
        &mut a,
        &CC,
        &[titled(Some("old"), end)],
        &[event("a", "s", "2026-05-01T10:00:00Z")],
        &[],
    );
    pull(&mut b.store, &a.store, "a");
    assert_eq!(title(&b, "s").as_deref(), Some("old"));

    read(&mut a, &CC, &[titled(Some("new"), end)], &[], &[]);
    assert_eq!(pull(&mut b.store, &a.store, "a"), (1, 0));
    assert_eq!(title(&b, "s").as_deref(), Some("new"));
    assert_eq!(pull(&mut b.store, &a.store, "a"), (0, 0));
}

#[test]
fn parent_without_rows_is_sent_and_linked() {
    let (mut a, mut b) = (Db::new(), Db::new());
    read(
        &mut a,
        &CC,
        &[
            SessionUpsert {
                title: Some("parent".into()),
                ..session(&CC, "z-parent", "2026-04-01T09:00:00Z")
            },
            SessionUpsert {
                parent_ext_id: Some("z-parent".into()),
                resumed_from_ext_id: Some("original".into()),
                ..session(&CC, "child", "2026-05-01T09:00:00Z")
            },
        ],
        &[event("k", "child", "2026-05-01T10:00:00Z")],
        &[],
    );
    pull(&mut b.store, &a.store, "a");
    assert_eq!(count(&b.raw(), "session"), 3);
    assert_eq!(title(&b, "z-parent").as_deref(), Some("parent"));
    let links = "SELECT p.ext_id || ' ' || r.ext_id FROM session s
                 JOIN session p ON p.id = s.parent_session_id
                 JOIN session r ON r.id = s.resumed_from_session_id WHERE s.ext_id = 'child'";
    assert_eq!(text(&b.raw(), links).as_deref(), Some("z-parent original"));
}

#[test]
fn titles_are_not_sent_with_privacy_off() {
    let mut a = Db::new();
    let end = "2026-05-01T11:00:00Z";
    let usage = [event("k", "s", "2026-05-01T10:00:00Z")];
    read(&mut a, &CC, &[titled(Some("secret"), end)], &usage, &[]);
    for (level, sent) in [
        (PrivacyLevel::Off, None),
        (PrivacyLevel::MetadataOnly, Some("secret")),
    ] {
        let day = *a.store.day_manifest(level).unwrap().keys().next().unwrap();
        let bundle = a.store.export_day("a", day, level).unwrap();
        assert_eq!(bundle.sessions[0].title.as_deref(), sent);
    }
}

#[test]
fn both_sides_apply_their_own_privacy() {
    let mut a = Db::new();
    read(
        &mut a,
        &CC,
        &[],
        &[event("k", "s", "2026-05-01T10:00:00Z")],
        &[
            message("s", "m1", "2026-05-01T10:00:00Z", None),
            message("s", "m2", "2026-05-02T10:00:00Z", None),
        ],
    );
    let levels = [
        PrivacyLevel::Off,
        PrivacyLevel::MetadataOnly,
        PrivacyLevel::TruncatedPreview,
    ];
    let [off, meta, preview] = levels.map(|l| a.store.day_manifest(l).unwrap());
    assert_eq!((off.len(), meta.len(), preview.len()), (1, 2, 2));
    let day = *off.keys().next().unwrap();
    assert!(off[&day] != meta[&day] && meta[&day] != preview[&day] && off[&day] != preview[&day]);

    for (sender, receiver, messages, previews) in [
        (levels[2], levels[2], 1, 1),
        (levels[2], levels[1], 1, 0),
        (levels[2], levels[0], 0, 0),
        (levels[1], levels[2], 1, 0),
        (levels[0], levels[2], 0, 0),
    ] {
        let mut b = Db::new();
        let bundle = a.store.export_day("a", day, sender).unwrap();
        b.store.import_day(bundle, catalog, receiver).unwrap();
        assert_eq!(count(&b.raw(), "message"), messages);
        let with_preview = b
            .raw()
            .query_row("SELECT COUNT(preview) FROM message", [], |r| r.get(0));
        assert_eq!(with_preview, Ok(previews));
    }
}

#[test]
fn cost_is_priced_here_and_raw_json_is_dropped() {
    let (mut a, mut b) = (Db::new(), Db::new());
    let mut e = event("k", "s", "2026-05-01T10:00:00Z");
    e.reported_cost = Some("0.0123".parse().unwrap());
    e.raw = Some(tbt_core::RawValue::from_string("{\"a\":1}".into()).unwrap());
    read(&mut a, &CC, &[], &[e.clone()], &[]);
    let day = *a.store.day_manifest(META).unwrap().keys().next().unwrap();
    let mut bundle = a.store.export_day("a", day, META).unwrap();
    assert!(bundle.events[0].raw.is_none());
    bundle.events[0].raw = e.raw;
    b.store
        .import_day(bundle, |e| priced(e, 7, None), META)
        .unwrap();
    let row = b.raw().query_row(
        "SELECT cost_micros, reported_cost_micros, raw_json IS NULL, source_file_id IS NULL
         FROM usage_event",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    );
    assert_eq!(row, Ok((7, 12_300, true, true)));
}

#[test]
fn malformed_bundles_are_rejected_and_rolled_back() {
    let mut a = Db::new();
    read(
        &mut a,
        &CC,
        &[],
        &[
            event("k1", "s", "2026-05-01T10:00:00Z"),
            event("k2", "s", "2026-05-01T11:00:00Z"),
        ],
        &[message("s", "m", "2026-05-01T10:00:00Z", None)],
    );
    let day = *a.store.day_manifest(META).unwrap().keys().next().unwrap();
    let good = a.store.export_day("a", day, META).unwrap();
    let mut b = Db::new();

    let breakages: [fn(&mut DayBundle); 11] = [
        |x| x.machine_id.clear(),
        |x| x.machine_id = "a/b".into(),
        |x| x.day = x.day.tomorrow().unwrap(),
        |x| x.sessions.clear(),
        |x| x.sessions[0].started_at = None,
        |x| x.sessions[0].ended_at = Some(tbt_core::Timestamp::MIN),
        |x| x.events[1].input_tokens = u64::MAX,
        |x| x.events[1].reported_cost = Some(tbt_core::Decimal::MIN),
        |x| x.events[1].ts = ts("2026-05-02T00:00:00Z"),
        |x| x.messages.values_mut().next().unwrap()[0].session_ext_id = "other".into(),
        |x| x.messages.values_mut().next().unwrap()[0].ts = ts("2026-04-30T23:59:59Z"),
    ];
    for (i, damage) in breakages.iter().enumerate() {
        let mut bundle = good.clone();
        damage(&mut bundle);
        let result = b.store.import_day(bundle, catalog, META);
        assert!(
            matches!(result, Err(StoreError::InvalidBundle(_))),
            "{i}: {result:?}"
        );
    }
    // Fails inside the insert, after the session was written.
    let unknown_price = |e| priced(e, 1, Some(99));
    assert!(
        b.store
            .import_day(good.clone(), unknown_price, META)
            .is_err()
    );
    let overpriced = |e| priced(e, i64::MIN, None);
    assert!(b.store.import_day(good.clone(), overpriced, META).is_err());

    for table in ["session", "usage_event", "message", "sync_peer_day"] {
        assert_eq!(count(&b.raw(), table), 0, "{table}");
    }
    assert_eq!(b.store.import_day(good, catalog, META).unwrap(), 2);
}

#[test]
fn read_only_store_exports_but_does_not_import() {
    let (a, _) = two_pcs();
    let mut ro = Store::open_read_only(&a.path).unwrap();
    let day = *ro.day_manifest(META).unwrap().keys().next().unwrap();
    let bundle = ro.export_day("a", day, META).unwrap();
    assert!(matches!(
        ro.import_day(bundle, catalog, META),
        Err(StoreError::ReadOnly)
    ));
}
