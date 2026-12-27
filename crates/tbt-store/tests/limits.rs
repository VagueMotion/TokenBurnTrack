mod common;

use std::path::Path;

use common::*;
use tbt_core::{HarnessId, LimitSample, LimitStatus, TimeRange, Timestamp};
use tbt_store::{BucketSize, QueryFilter};

fn sample(limit_id: &str, window: u32, at: &str) -> LimitSample {
    LimitSample {
        limit_id: limit_id.into(),
        window_minutes: window,
        observed_at: ts(at),
        used_bp: None,
        resets_at: None,
        status: LimitStatus::Ok,
        plan: None,
    }
}

fn insert(db: &mut Db, harness: &HarnessId, source: &str, samples: &[LimitSample]) {
    let mut tx = db
        .store
        .begin_source_tx(harness, Path::new(source))
        .unwrap();
    tx.insert_limit_samples(samples).unwrap();
    tx.commit().unwrap();
}

fn range(start: &str, end: &str) -> TimeRange {
    TimeRange::new(ts(start), ts(end))
}

fn filter(range: TimeRange, harnesses: Vec<HarnessId>) -> QueryFilter {
    let mut f = QueryFilter::new(range, BucketSize::Day);
    f.harnesses = harnesses;
    f
}

fn all() -> TimeRange {
    range("2000-01-01T00:00:00Z", "2100-01-01T00:00:00Z")
}

#[test]
fn limit_series_filters_by_time_and_harness() {
    let mut db = Db::new();
    insert(
        &mut db,
        &CC,
        "/spool.jsonl",
        &[
            LimitSample {
                used_bp: Some(2350),
                resets_at: Some(ts("2026-01-02T00:00:00Z")),
                ..sample("claude:five_hour", 300, "2026-01-01T10:00:00Z")
            },
            LimitSample {
                used_bp: Some(4100),
                ..sample("claude:seven_day", 10080, "2026-01-04T10:00:00Z")
            },
        ],
    );
    insert(
        &mut db,
        &HarnessId::CODEX,
        "/spool.jsonl",
        &[sample("codex:primary", 300, "2026-01-01T10:00:00Z")],
    );

    let rows = db.store.limit_series(&filter(all(), Vec::new())).unwrap();
    assert_eq!(rows.len(), 3);
    let fh = rows
        .iter()
        .find(|r| r.limit_id == "claude:five_hour")
        .unwrap();
    assert_eq!(fh.harness, CC);
    assert_eq!(fh.window_minutes, 300);
    assert_eq!(fh.used_bp, Some(2350));
    assert_eq!(fh.resets_at, Some(ts("2026-01-02T00:00:00Z")));
    assert_eq!(fh.first_seen, ts("2026-01-01T10:00:00Z"));
    assert_eq!(fh.last_seen, ts("2026-01-01T10:00:00Z"));

    let in_range = db
        .store
        .limit_series(&filter(
            range("2026-01-01T00:00:00Z", "2026-01-02T00:00:00Z"),
            Vec::new(),
        ))
        .unwrap();
    assert_eq!(
        in_range
            .iter()
            .map(|r| r.limit_id.as_str())
            .collect::<Vec<_>>(),
        ["claude:five_hour", "codex:primary"]
    );

    let only_cc = db
        .store
        .limit_series(&filter(all(), vec![HarnessId::CLAUDE_CODE]))
        .unwrap();
    assert_eq!(only_cc.len(), 2);
    assert!(only_cc.iter().all(|r| r.harness == CC));
}

#[test]
fn limit_current_returns_latest_per_window_and_marks_stale() {
    let mut db = Db::new();
    let mut older = sample("claude:five_hour", 300, "2026-01-01T10:00:00Z");
    older.used_bp = Some(2350);
    older.resets_at = Some(ts("2026-01-01T14:00:00Z"));
    let mut newer = older.clone();
    newer.observed_at = ts("2026-01-01T11:00:00Z");
    newer.used_bp = Some(3000);
    let rejected = LimitSample {
        limit_id: "claude:seven_day".into(),
        window_minutes: 10080,
        observed_at: ts("2026-01-01T10:30:00Z"),
        used_bp: None,
        resets_at: None,
        status: LimitStatus::Rejected,
        plan: Some("max".into()),
    };
    insert(&mut db, &CC, "/spool.jsonl", &[older, newer, rejected]);

    let now = ts("2026-01-01T12:00:00Z");
    let rows = db.store.limit_current(now).unwrap();
    assert_eq!(rows.len(), 2);

    let fh = rows
        .iter()
        .find(|r| r.limit_id == "claude:five_hour")
        .unwrap();
    assert_eq!(fh.observed_at, ts("2026-01-01T11:00:00Z"));
    assert_eq!(fh.used_bp, Some(3000));
    assert!(!fh.stale);

    let sd = rows
        .iter()
        .find(|r| r.limit_id == "claude:seven_day")
        .unwrap();
    assert_eq!(sd.status, LimitStatus::Rejected);
    assert_eq!(sd.used_bp, None);
    assert_eq!(sd.plan.as_deref(), Some("max"));
    assert!(!sd.stale);

    let stale_now = ts("2026-01-01T15:00:00Z");
    let rows = db.store.limit_current(stale_now).unwrap();
    let fh = rows
        .iter()
        .find(|r| r.limit_id == "claude:five_hour")
        .unwrap();
    assert!(fh.stale);
}

#[test]
fn limit_current_roundtrips_values() {
    let mut db = Db::new();
    let s = LimitSample {
        limit_id: "codex:primary".into(),
        window_minutes: 300,
        observed_at: ts("2026-01-01T10:00:00Z"),
        used_bp: Some(10000),
        resets_at: Some(ts("2026-01-01T10:05:00Z")),
        status: LimitStatus::Ok,
        plan: Some("pro".into()),
    };
    insert(&mut db, &HarnessId::CODEX, "/spool.jsonl", &[s]);

    let row = db
        .store
        .limit_current(Timestamp::from_second(0).unwrap())
        .unwrap()
        .remove(0);
    assert_eq!(row.harness, HarnessId::CODEX);
    assert_eq!(row.window_minutes, 300);
    assert_eq!(row.used_bp, Some(10000));
    assert_eq!(row.resets_at, Some(ts("2026-01-01T10:05:00Z")));
    assert_eq!(row.plan.as_deref(), Some("pro"));
}

#[test]
fn limit_series_carries_in_the_value_in_effect_at_range_start() {
    let mut db = Db::new();
    insert(
        &mut db,
        &HarnessId::CODEX,
        "/a.jsonl",
        &[
            LimitSample {
                used_bp: Some(100),
                resets_at: Some(ts("2026-01-01T12:00:00Z")),
                ..sample("codex:primary", 300, "2026-01-01T08:00:00Z")
            },
            LimitSample {
                used_bp: Some(200),
                resets_at: Some(ts("2026-01-30T00:00:00Z")),
                ..sample("codex:primary", 43_200, "2026-01-02T08:00:00Z")
            },
            LimitSample {
                used_bp: Some(300),
                resets_at: Some(ts("2026-01-30T00:00:00Z")),
                ..sample("codex:primary", 43_200, "2026-01-03T08:00:00Z")
            },
            LimitSample {
                status: LimitStatus::Rejected,
                ..sample("codex:primary", 43_200, "2026-01-04T08:00:00Z")
            },
        ],
    );
    let today = range("2026-01-05T00:00:00Z", "2026-01-06T00:00:00Z");
    let rows = db
        .store
        .limit_series(&filter(today, vec![HarnessId::CODEX]))
        .unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].used_bp, Some(300));
    assert_eq!(rows[0].window_minutes, 43_200);
    assert!(
        db.store
            .limit_series(&filter(today, vec![HarnessId::CLAUDE_CODE]))
            .unwrap()
            .is_empty()
    );
}

fn five_hour(at: &str, used_bp: Option<u16>, resets_at: Option<&str>) -> LimitSample {
    LimitSample {
        limit_id: "claude:five_hour".into(),
        window_minutes: 300,
        observed_at: ts(at),
        used_bp,
        resets_at: resets_at.map(ts),
        status: if used_bp.is_some() {
            LimitStatus::Ok
        } else {
            LimitStatus::Rejected
        },
        plan: None,
    }
}

fn current(samples: &[LimitSample]) -> tbt_store::LimitCurrent {
    let mut db = Db::new();
    insert(&mut db, &CC, "/spool.jsonl", samples);
    let mut rows = db.store.limit_current(ts("2026-01-01T12:00:00Z")).unwrap();
    assert_eq!(rows.len(), 1);
    rows.remove(0)
}

#[test]
fn limit_current_keeps_the_highest_value_of_the_window() {
    let reset = Some("2026-01-01T14:00:00Z");
    let row = current(&[
        five_hour("2026-01-01T10:00:00Z", Some(2300), reset),
        five_hour("2026-01-01T10:10:00Z", Some(6000), reset),
        five_hour("2026-01-01T10:11:00Z", Some(2300), reset),
    ]);
    assert_eq!(row.used_bp, Some(6000));
    assert_eq!(row.observed_at, ts("2026-01-01T10:11:00Z"));
}

#[test]
fn limit_current_keeps_the_percentage_after_a_rejection() {
    let reset = Some("2026-01-01T14:00:00Z");
    let row = current(&[
        five_hour("2026-01-01T10:00:00Z", Some(10_000), reset),
        five_hour("2026-01-01T10:01:00Z", None, reset),
    ]);
    assert_eq!(row.used_bp, Some(10_000));
    assert_eq!(row.status, LimitStatus::Rejected);
}

#[test]
fn limit_current_moves_to_a_new_window() {
    let old = five_hour(
        "2026-01-01T08:00:00Z",
        Some(9000),
        Some("2026-01-01T09:00:00Z"),
    );
    for reset in [Some("2026-01-01T14:00:00Z"), None] {
        let row = current(&[
            old.clone(),
            five_hour("2026-01-01T10:00:00Z", Some(500), reset),
        ]);
        assert_eq!(row.used_bp, Some(500));
        assert_eq!(row.resets_at, reset.map(ts));
    }
}
