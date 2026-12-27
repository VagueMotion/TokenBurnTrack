use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use tbt_core::{
    EventId, HarnessId, Hour, MessageRecord, ModelPrice, PricedEvent, ProjectId, SessionId,
    SessionUpsert, Timestamp, UsageEvent,
};

use crate::api::{Result, Store};
use crate::db::{DbTs, corrupt, to_u64, ts_opt};
use crate::ingest::{self, Origin};
use crate::{admin, recompute};

pub const COPYABLE_HARNESSES: [HarnessId; 3] = [
    HarnessId::ZED,
    HarnessId::HERMES_AGENT,
    HarnessId::GROK_BUILD,
];

pub(crate) fn is_copyable(harness: &str) -> bool {
    COPYABLE_HARNESSES.iter().any(|h| h.as_str() == harness)
}

pub(crate) fn copyable_sql() -> String {
    COPYABLE_HARNESSES
        .map(|h| format!("'{}'", h.as_str()))
        .join(", ")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncState {
    pub machine_id: String,
    pub server_id: Option<String>,
    pub cursor: i64,
    pub pushed_event: i64,
    pub pushed_message: i64,
    pub last_sync: Option<Timestamp>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncBounds {
    pub event: i64,
    pub message: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OutgoingSession {
    pub id: SessionId,
    pub session: SessionUpsert,
    pub json: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingMessage {
    pub id: i64,
    pub harness: HarnessId,
    pub message: MessageRecord,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingUsage {
    pub session: SessionId,
    pub events: u64,
}

#[derive(Debug, Clone)]
pub struct OutgoingUsage {
    pub harness: HarnessId,
    pub session_ext_id: String,
    pub events: Vec<UsageEvent>,
}

pub(crate) fn next_event_id(conn: &Connection) -> Result<Option<i64>> {
    next_id(
        conn,
        "SELECT freed_event + 1 FROM sync_state
         WHERE freed_event > (SELECT COALESCE(MAX(id), 0) FROM usage_event)",
    )
}

pub(crate) fn next_message_id(conn: &Connection) -> Result<Option<i64>> {
    next_id(
        conn,
        "SELECT freed_message + 1 FROM sync_state
         WHERE freed_message > (SELECT COALESCE(MAX(id), 0) FROM message)",
    )
}

fn next_id(conn: &Connection, sql: &str) -> Result<Option<i64>> {
    Ok(conn
        .prepare_cached(sql)?
        .query_row([], |r| r.get(0))
        .optional()?)
}

pub(crate) fn drop_pulled_usage(conn: &Connection, session: i64) -> Result<()> {
    conn.execute(
        "UPDATE sync_state SET
           freed_message = max(freed_message, (SELECT COALESCE(MAX(id), 0) FROM message))",
        [],
    )?;
    conn.execute(
        "DELETE FROM message WHERE session_id = ?1 AND local = 0",
        [session],
    )?;
    drop_pulled_events(conn, session)
}

fn drop_pulled_events(conn: &Connection, session: i64) -> Result<()> {
    let hours: BTreeSet<Hour> = conn
        .prepare_cached(
            "SELECT ts FROM usage_event WHERE session_id = ?1 AND source_file_id IS NULL",
        )?
        .query_map([session], |r| Ok(Hour::containing(r.get::<_, DbTs>(0)?.0)))?
        .collect::<rusqlite::Result<_>>()?;
    if hours.is_empty() {
        return Ok(());
    }
    conn.execute(
        "UPDATE sync_state SET
           freed_event = max(freed_event, (SELECT COALESCE(MAX(id), 0) FROM usage_event))",
        [],
    )?;
    conn.execute(
        "UPDATE message SET usage_event_id = NULL WHERE usage_event_id IN
           (SELECT id FROM usage_event WHERE session_id = ?1 AND source_file_id IS NULL)",
        [session],
    )?;
    conn.execute(
        "DELETE FROM usage_event WHERE session_id = ?1 AND source_file_id IS NULL",
        [session],
    )?;
    conn.execute("DELETE FROM session_model WHERE session_id = ?1", [session])?;
    recompute::rebuild_session_totals(conn, &[SessionId(session)])?;
    recompute::rebuild_hourly(conn, &hours.into_iter().collect::<Vec<_>>())
}

const SESSION_ROWS: &str = "SELECT s.id, s.harness_id, s.ext_id,
        CASE WHEN s.project_id = 0 THEN NULL ELSE pr.path END, s.title, s.git_branch,
        s.harness_version, s.started_at, s.ended_at, parent.ext_id, original.ext_id, s.synced_json
    FROM session s
    JOIN project pr ON pr.id = s.project_id
    LEFT JOIN session parent ON parent.id = s.parent_session_id
    LEFT JOIN session original ON original.id = s.resumed_from_session_id
    WHERE s.local = 1";

type ExportRow = (SessionId, SessionUpsert, Option<String>);

fn export_row(r: &Row<'_>) -> rusqlite::Result<ExportRow> {
    Ok((
        SessionId(r.get(0)?),
        SessionUpsert {
            harness: HarnessId::new(r.get::<_, String>(1)?),
            ext_id: r.get(2)?,
            project_path: r.get(3)?,
            title: r.get(4)?,
            git_branch: r.get(5)?,
            harness_version: r.get(6)?,
            started_at: Some(r.get::<_, DbTs>(7)?.0),
            ended_at: ts_opt(r.get(8)?),
            parent_ext_id: r.get(9)?,
            resumed_from_ext_id: r.get(10)?,
            baseline_hint: None,
        },
        r.get(11)?,
    ))
}

fn outgoing(row: ExportRow, titles: bool) -> Result<(OutgoingSession, bool)> {
    let (id, mut session, synced) = row;
    if !titles {
        session.title = None;
    }
    let json = serde_json::to_string(&session)?;
    let pending = synced.as_deref() != Some(json.as_str());
    Ok((OutgoingSession { id, session, json }, pending))
}

impl Store {
    pub fn sync_state(&self) -> Result<SyncState> {
        Ok(self.conn.query_row(
            "SELECT machine_id, server_id, cursor, pushed_event, pushed_message, last_sync
             FROM sync_state",
            [],
            |r| {
                Ok(SyncState {
                    machine_id: r.get(0)?,
                    server_id: r.get(1)?,
                    cursor: r.get(2)?,
                    pushed_event: r.get(3)?,
                    pushed_message: r.get(4)?,
                    last_sync: ts_opt(r.get(5)?),
                })
            },
        )?)
    }

    pub fn sync_bounds(&self) -> Result<SyncBounds> {
        Ok(self.conn.query_row(
            "SELECT (SELECT COALESCE(MAX(id), 0) FROM usage_event),
                    (SELECT COALESCE(MAX(id), 0) FROM message)",
            [],
            |r| {
                Ok(SyncBounds {
                    event: r.get(0)?,
                    message: r.get(1)?,
                })
            },
        )?)
    }

    pub fn reset_sync(&mut self, server_id: Option<&str>) -> Result<()> {
        self.writable()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE sync_state SET server_id = ?1, cursor = 0, pushed_event = 0,
                                   pushed_message = 0",
            [server_id],
        )?;
        tx.execute(
            "UPDATE session SET synced_json = NULL WHERE synced_json IS NOT NULL",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn sessions_to_push(&self, titles: bool) -> Result<Vec<OutgoingSession>> {
        let mut stmt = self
            .conn
            .prepare(&format!("{SESSION_ROWS} ORDER BY s.id"))?;
        let mut out = Vec::new();
        for row in stmt.query_map([], export_row)? {
            let (session, pending) = outgoing(row?, titles)?;
            if pending {
                out.push(session);
            }
        }
        Ok(out)
    }

    pub fn mark_sessions_pushed(&mut self, sent: &[OutgoingSession]) -> Result<()> {
        self.writable()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for s in sent {
            tx.prepare_cached("UPDATE session SET synced_json = ?2 WHERE id = ?1")?
                .execute(params![s.id.0, s.json])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn usage_to_push(&self, after: i64, upto: i64) -> Result<Vec<PendingUsage>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT s.id, s.events FROM session s WHERE s.id IN
               (SELECT session_id FROM usage_event
                WHERE id > ?1 AND id <= ?2 AND source_file_id IS NOT NULL
                  AND +harness_id IN ({}))
             ORDER BY s.id",
            copyable_sql()
        ))?;
        let rows = stmt.query_map([after, upto], |r| {
            Ok(PendingUsage {
                session: SessionId(r.get(0)?),
                events: to_u64(r.get(1)?),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn load_usage(&self, sessions: &[PendingUsage]) -> Result<Vec<OutgoingUsage>> {
        let mut out = Vec::with_capacity(sessions.len());
        for s in sessions {
            let events = recompute::local_session_events(&self.conn, s.session)?;
            if let Some(first) = events.first() {
                out.push(OutgoingUsage {
                    harness: first.harness.clone(),
                    session_ext_id: first.session_ext_id.clone(),
                    events,
                });
            }
        }
        Ok(out)
    }

    pub fn events_to_push(
        &self,
        after: i64,
        upto: i64,
        limit: usize,
    ) -> Result<Vec<(EventId, UsageEvent)>> {
        recompute::local_events(&self.conn, after, upto, limit)
    }

    pub fn messages_to_push(
        &self,
        after: i64,
        upto: i64,
        limit: usize,
    ) -> Result<Vec<OutgoingMessage>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT m.id, s.harness_id, s.ext_id, m.key, m.ts, m.role, m.kind, m.tool_name,
                    m.preview, e.dedup_key
             FROM message m
             JOIN session s ON s.id = m.session_id
             LEFT JOIN usage_event e ON e.id = m.usage_event_id
             WHERE m.id > ?1 AND m.id <= ?2 AND m.local = 1
             ORDER BY m.id LIMIT ?3",
        )?;
        let mut rows = stmt.query(params![
            after,
            upto,
            i64::try_from(limit).unwrap_or(i64::MAX)
        ])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let role: String = r.get(5)?;
            let kind: Option<String> = r.get(6)?;
            out.push(OutgoingMessage {
                id: r.get(0)?,
                harness: HarnessId::new(r.get::<_, String>(1)?),
                message: MessageRecord {
                    session_ext_id: r.get(2)?,
                    key: r.get(3)?,
                    ts: r.get::<_, DbTs>(4)?.0,
                    role: role.parse().map_err(corrupt)?,
                    kind: kind.map(|k| k.parse()).transpose().map_err(corrupt)?,
                    tool_name: r.get(7)?,
                    preview: r.get(8)?,
                    event_dedup_key: r.get(9)?,
                },
            });
        }
        Ok(out)
    }

    pub fn mark_events_pushed(&mut self, upto: i64) -> Result<()> {
        self.writable()?;
        self.conn.execute(
            "UPDATE sync_state SET pushed_event = max(pushed_event, ?1)",
            [upto],
        )?;
        Ok(())
    }

    pub fn mark_messages_pushed(&mut self, upto: i64) -> Result<()> {
        self.writable()?;
        self.conn.execute(
            "UPDATE sync_state SET pushed_message = max(pushed_message, ?1)",
            [upto],
        )?;
        Ok(())
    }

    pub fn set_last_sync(&mut self, at: Timestamp) -> Result<()> {
        self.writable()?;
        self.conn
            .execute("UPDATE sync_state SET last_sync = ?1", [DbTs(at)])?;
        Ok(())
    }

    pub fn begin_pull_tx(&mut self, titles: bool) -> Result<PullTx<'_>> {
        self.writable()?;
        Ok(PullTx {
            tx: self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?,
            titles,
            pending_before: BTreeMap::new(),
        })
    }
}

pub struct PullTx<'a> {
    tx: rusqlite::Transaction<'a>,
    titles: bool,
    pending_before: BTreeMap<SessionId, bool>,
}

impl PullTx<'_> {
    pub fn model_prices(&self) -> Result<Vec<ModelPrice>> {
        admin::model_prices(&self.tx)
    }

    pub fn session_is_local(&self, harness: &HarnessId, ext_id: &str) -> Result<bool> {
        ingest::session_is_local(&self.tx, harness.as_str(), ext_id)
    }

    pub fn upsert_session(&mut self, s: &SessionUpsert) -> Result<()> {
        match self.track_local(s.harness.as_str(), &s.ext_id)? {
            Some(id) => self.fill_local_session(id, s),
            None => {
                let project =
                    ingest::upsert_project(&self.tx, s.project_path.as_deref(), Origin::Pulled)?;
                let id = ingest::upsert_session(&self.tx, s, project, Origin::Pulled)?;
                if let Some(parent) = self.linked_session(s, s.parent_ext_id.as_deref())? {
                    ingest::link_session(&self.tx, "parent_session_id", id, parent)?;
                }
                if let Some(original) = self.linked_session(s, s.resumed_from_ext_id.as_deref())? {
                    ingest::link_session(&self.tx, "resumed_from_session_id", id, original)?;
                }
                Ok(())
            }
        }
    }

    pub fn insert_events(&mut self, events: &[PricedEvent]) -> Result<usize> {
        let sessions: BTreeSet<(&str, &str)> = events
            .iter()
            .map(|e| (e.event.harness.as_str(), e.event.session_ext_id.as_str()))
            .collect();
        for (harness, ext_id) in sessions {
            self.track_local(harness, ext_id)?;
        }
        ingest::insert_events(&self.tx, None, events)
    }

    pub fn replace_usage(
        &mut self,
        harness: &HarnessId,
        ext_id: &str,
        events: &[PricedEvent],
    ) -> Result<usize> {
        if self.session_is_local(harness, ext_id)? {
            return Ok(0);
        }
        if let Some(id) = ingest::session_id(&self.tx, harness.as_str(), ext_id)? {
            drop_pulled_events(&self.tx, id.0)?;
        }
        self.insert_events(events)
    }

    pub fn insert_messages(
        &mut self,
        harness: &HarnessId,
        messages: &[MessageRecord],
    ) -> Result<usize> {
        ingest::insert_messages(&self.tx, harness.as_str(), messages, Origin::Pulled)
    }

    pub fn commit(self, server_id: &str, cursor: i64) -> Result<()> {
        for (id, pending) in &self.pending_before {
            if *pending {
                continue;
            }
            if let Some((now, true)) = self.exported(*id)? {
                self.tx
                    .prepare_cached("UPDATE session SET synced_json = ?2 WHERE id = ?1")?
                    .execute(params![id.0, now.json])?;
            }
        }
        self.tx.execute(
            "UPDATE sync_state SET server_id = ?1, cursor = ?2",
            params![server_id, cursor],
        )?;
        self.tx.commit()?;
        Ok(())
    }

    fn exported(&self, id: SessionId) -> Result<Option<(OutgoingSession, bool)>> {
        self.tx
            .prepare_cached(&format!("{SESSION_ROWS} AND s.id = ?1"))?
            .query_row([id.0], export_row)
            .optional()?
            .map(|row| outgoing(row, self.titles))
            .transpose()
    }

    fn track_local(&mut self, harness: &str, ext_id: &str) -> Result<Option<SessionId>> {
        let Some(id) = ingest::session_id(&self.tx, harness, ext_id)? else {
            return Ok(None);
        };
        if self.pending_before.contains_key(&id) {
            return Ok(Some(id));
        }
        let Some((_, pending)) = self.exported(id)? else {
            return Ok(None);
        };
        self.pending_before.insert(id, pending);
        Ok(Some(id))
    }

    fn linked_session(&self, s: &SessionUpsert, ext_id: Option<&str>) -> Result<Option<SessionId>> {
        let Some(ext_id) = ext_id.filter(|e| !e.is_empty() && *e != s.ext_id) else {
            return Ok(None);
        };
        if let Some(id) = ingest::session_id(&self.tx, s.harness.as_str(), ext_id)? {
            return Ok(Some(id));
        }
        let placeholder = SessionUpsert::new(s.harness.clone(), ext_id);
        ingest::upsert_session(&self.tx, &placeholder, ProjectId::NONE, Origin::Pulled).map(Some)
    }

    fn fill_local_session(&self, id: SessionId, s: &SessionUpsert) -> Result<()> {
        let (no_project, no_parent, no_original): (bool, bool, bool) = self
            .tx
            .prepare_cached(
                "SELECT project_id = 0, parent_session_id IS NULL, resumed_from_session_id IS NULL
                 FROM session WHERE id = ?1",
            )?
            .query_row([id.0], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        if no_project {
            let project =
                ingest::upsert_project(&self.tx, s.project_path.as_deref(), Origin::Pulled)?;
            self.tx
                .prepare_cached("UPDATE session SET project_id = ?2 WHERE id = ?1")?
                .execute([id.0, project.0])?;
        }
        if no_parent && let Some(parent) = self.linked_session(s, s.parent_ext_id.as_deref())? {
            ingest::link_session(&self.tx, "parent_session_id", id, parent)?;
        }
        if no_original
            && let Some(original) = self.linked_session(s, s.resumed_from_ext_id.as_deref())?
        {
            ingest::link_session(&self.tx, "resumed_from_session_id", id, original)?;
        }
        self.tx
            .prepare_cached(
                "UPDATE session SET
                   title = COALESCE(title, ?2),
                   git_branch = COALESCE(git_branch, ?3),
                   harness_version = COALESCE(harness_version, ?4),
                   started_at = min(started_at, COALESCE(?5, started_at)),
                   ended_at = COALESCE(max(ended_at, ?6), ended_at, ?6)
                 WHERE id = ?1",
            )?
            .execute(params![
                id.0,
                s.title,
                s.git_branch,
                s.harness_version,
                s.started_at.map(DbTs),
                s.ended_at.map(DbTs),
            ])?;
        Ok(())
    }
}
