use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::path::Path;

use jiff::civil::Date;
use jiff::tz::TimeZone;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use tbt_core::{
    HarnessId, MessageRecord, Micros, PricedEvent, PrivacyLevel, ProjectId, SessionId,
    SessionUpsert, Timestamp, UsageEvent,
};

use crate::api::{Result, StoreError};
use crate::db::{DbTs, corrupt, ts_opt};
use crate::{ingest, recompute};

/// These store differences or database-local ids, so a copy of the same data yields
/// other events on each machine and dedup keys cannot match them up.
const SPLIT_PER_MACHINE: [HarnessId; 4] = [
    HarnessId::GOOSE,
    HarnessId::ZED,
    HarnessId::HERMES_AGENT,
    HarnessId::GROK_BUILD,
];

/// Far above any real call, and low enough that the integer rollups cannot overflow.
const MAX_TOKENS: u64 = 1_000_000_000_000;
const MAX_COST: Micros = Micros(1_000_000 * Micros::PER_USD);

/// The rows one machine read for one UTC day, with the sessions they belong to and
/// those sessions' parent and resumed-from sessions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DayBundle {
    pub machine_id: String,
    pub day: Date,
    /// Covers the sessions, events and messages. Opaque to the receiver.
    pub hash: String,
    pub sessions: Vec<SessionUpsert>,
    pub events: Vec<UsageEvent>,
    pub messages: BTreeMap<HarnessId, Vec<MessageRecord>>,
}

/// Identifies this machine to its peers without revealing the operating system's id.
pub fn machine_id(os_id: &str, data_dir: &Path) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(os_id.as_bytes());
    hasher.update(&[0]);
    hasher.update(data_dir.as_os_str().as_encoded_bytes());
    hasher.finalize().to_hex()[..32].to_owned()
}

pub(crate) fn day_manifest(
    conn: &Connection,
    privacy: PrivacyLevel,
) -> Result<BTreeMap<Date, String>> {
    let mut next_ts = conn.prepare(
        "SELECT MIN(ts) FROM (
           SELECT (SELECT ts FROM usage_event WHERE ts >= ?1 AND source_file_id IS NOT NULL
                   ORDER BY ts LIMIT 1) AS ts
           UNION ALL
           SELECT (SELECT ts FROM message WHERE ts >= ?1 AND imported = 0 ORDER BY ts LIMIT 1))",
    )?;
    let mut days = BTreeMap::new();
    let mut after = String::new();
    while let Some(ts) = next_ts.query_row([&after], |r| r.get::<_, Option<DbTs>>(0))? {
        let day = utc_day(ts.0);
        let bundle = export_day(conn, "", day, privacy)?;
        if !bundle.events.is_empty() || !bundle.messages.is_empty() {
            days.insert(day, bundle.hash);
        }
        after = day_bounds(day).1;
    }
    Ok(days)
}

pub(crate) fn export_day(
    conn: &Connection,
    machine_id: &str,
    day: Date,
    privacy: PrivacyLevel,
) -> Result<DayBundle> {
    let (start, end) = day_bounds(day);
    let mut touched = BTreeSet::new();

    let mut stmt = conn.prepare_cached(&format!(
        "{} WHERE e.ts >= ?1 AND e.ts < ?2 AND e.source_file_id IS NOT NULL
         ORDER BY e.ts, e.harness_id, e.dedup_key",
        recompute::EVENT_ROWS
    ))?;
    let mut events = Vec::new();
    for row in stmt.query_map([&start, &end], recompute::event_row)? {
        let row = row?;
        touched.insert(row.session.0);
        events.push(row.event);
    }

    let mut messages: BTreeMap<HarnessId, Vec<MessageRecord>> = BTreeMap::new();
    if privacy != PrivacyLevel::Off {
        let mut stmt = conn.prepare_cached(
            "SELECT m.session_id, s.harness_id, s.ext_id, m.key, m.ts, m.role, m.kind,
                    m.tool_name, m.preview, e.dedup_key
             FROM message m
             JOIN session s ON s.id = m.session_id
             LEFT JOIN usage_event e ON e.id = m.usage_event_id
             WHERE m.ts >= ?1 AND m.ts < ?2 AND m.imported = 0
             ORDER BY m.ts, m.key, s.harness_id, s.ext_id",
        )?;
        let mut rows = stmt.query([&start, &end])?;
        while let Some(r) = rows.next()? {
            touched.insert(r.get(0)?);
            messages
                .entry(HarnessId::new(r.get::<_, String>(1)?))
                .or_default()
                .push(message_row(r)?);
        }
        for list in messages.values_mut() {
            *list = privacy.apply(std::mem::take(list));
        }
    }

    let mut sessions = export_sessions(conn, &touched)?;
    if privacy == PrivacyLevel::Off {
        // A title often quotes the first message.
        for s in &mut sessions {
            s.title = None;
        }
    }
    let hash = content_hash(&(&sessions, &events, &messages))?;
    Ok(DayBundle {
        machine_id: machine_id.to_owned(),
        day,
        hash,
        sessions,
        events,
        messages,
    })
}

fn message_row(r: &Row<'_>) -> Result<MessageRecord> {
    Ok(MessageRecord {
        session_ext_id: r.get(2)?,
        key: r.get(3)?,
        ts: r.get::<_, DbTs>(4)?.0,
        role: r.get::<_, String>(5)?.parse().map_err(corrupt)?,
        kind: r
            .get::<_, Option<String>>(6)?
            .map(|k| k.parse().map_err(corrupt))
            .transpose()?,
        tool_name: r.get(7)?,
        preview: r.get(8)?,
        event_dedup_key: r.get(9)?,
    })
}

fn export_sessions(conn: &Connection, touched: &BTreeSet<i64>) -> Result<Vec<SessionUpsert>> {
    let mut stmt = conn.prepare_cached(
        "SELECT s.harness_id, s.ext_id, CASE WHEN s.project_id = 0 THEN NULL ELSE p.path END,
                s.title, s.git_branch, s.harness_version, s.started_at, s.ended_at,
                parent.ext_id, resumed.ext_id, s.parent_session_id, s.resumed_from_session_id
         FROM session s
         JOIN project p ON p.id = s.project_id
         LEFT JOIN session parent ON parent.id = s.parent_session_id
         LEFT JOIN session resumed ON resumed.id = s.resumed_from_session_id
         WHERE s.id = ?1",
    )?;
    let mut read = |id: i64| {
        stmt.query_row([id], |r| {
            let linked: [Option<i64>; 2] = [r.get(10)?, r.get(11)?];
            let session = SessionUpsert {
                harness: HarnessId::new(r.get::<_, String>(0)?),
                ext_id: r.get(1)?,
                project_path: r.get(2)?,
                title: r.get(3)?,
                git_branch: r.get(4)?,
                harness_version: r.get(5)?,
                started_at: Some(r.get::<_, DbTs>(6)?.0),
                ended_at: ts_opt(r.get(7)?),
                parent_ext_id: r.get(8)?,
                resumed_from_ext_id: r.get(9)?,
                baseline_hint: None,
            };
            Ok((session, linked))
        })
    };
    let mut sessions = Vec::with_capacity(touched.len());
    let mut linked_only = BTreeSet::new();
    for id in touched {
        let (session, linked) = read(*id)?;
        sessions.push(session);
        linked_only.extend(
            linked
                .into_iter()
                .flatten()
                .filter(|l| !touched.contains(l)),
        );
    }
    for id in linked_only {
        sessions.push(read(id)?.0);
    }
    sessions.sort_by(|a, b| (&a.harness, &a.ext_id).cmp(&(&b.harness, &b.ext_id)));
    Ok(sessions)
}

fn content_hash(content: &impl Serialize) -> Result<String> {
    let mut out = std::io::BufWriter::with_capacity(64 * 1024, blake3::Hasher::new());
    serde_json::to_writer(&mut out, content)?;
    out.flush()?;
    Ok(out.get_ref().finalize().to_hex().to_string())
}

pub(crate) fn imported_days(conn: &Connection, machine_id: &str) -> Result<BTreeMap<Date, String>> {
    let mut stmt = conn.prepare("SELECT day, hash FROM sync_peer_day WHERE machine_id = ?1")?;
    let rows = stmt.query_map([machine_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    rows.map(|row| {
        let (day, hash) = row?;
        Ok((day.parse().map_err(corrupt)?, hash))
    })
    .collect()
}

pub(crate) fn import_day(
    conn: &Connection,
    bundle: DayBundle,
    price: impl Fn(UsageEvent) -> PricedEvent,
    privacy: PrivacyLevel,
) -> Result<usize> {
    validate(&bundle)?;
    let DayBundle {
        machine_id,
        day,
        hash,
        sessions,
        events,
        mut messages,
    } = bundle;

    let mut index = HashMap::new();
    let mut targets = Vec::with_capacity(sessions.len());
    for (i, s) in sessions.iter().enumerate() {
        index.insert((s.harness.as_str(), s.ext_id.as_str()), i);
        targets.push(target(conn, &machine_id, s)?);
    }

    // A session of which only skipped rows are left is not created.
    let mut wanted = vec![false; sessions.len()];
    let mut keep = |harness: &str, ext_id: &mut String| -> Result<bool> {
        let i = *index
            .get(&(harness, ext_id.as_str()))
            .ok_or_else(|| invalid(format!("session {ext_id:?} is missing")))?;
        if targets[i].copied {
            return Ok(false);
        }
        wanted[i] = true;
        ext_id.clone_from(&targets[i].ext_id);
        Ok(true)
    };
    let mut priced = Vec::with_capacity(events.len());
    for mut e in events {
        if !keep(e.harness.as_str(), &mut e.session_ext_id)? {
            continue;
        }
        e.dedup_key = local_id(&machine_id, &e.harness, e.dedup_key);
        e.raw = None;
        let pe = price(e);
        if pe.cost.0.unsigned_abs() > MAX_COST.0.unsigned_abs() {
            return Err(invalid(format!("cost of event {:?}", pe.event.dedup_key)));
        }
        priced.push(pe);
    }
    for (harness, list) in &mut messages {
        let mut kept = Vec::with_capacity(list.len());
        for mut m in list.drain(..) {
            if keep(harness.as_str(), &mut m.session_ext_id)? {
                m.event_dedup_key = m
                    .event_dedup_key
                    .map(|key| local_id(&machine_id, harness, key));
                kept.push(m);
            }
        }
        *list = privacy.apply(kept);
    }
    let touched = wanted.clone();
    for (s, _) in sessions.iter().zip(touched).filter(|(_, t)| *t) {
        for linked in [&s.parent_ext_id, &s.resumed_from_ext_id]
            .into_iter()
            .flatten()
        {
            if let Some(i) = index.get(&(s.harness.as_str(), linked.as_str())) {
                wanted[*i] = true;
            }
        }
    }

    let mut links = Vec::new();
    for (i, s) in sessions.iter().enumerate() {
        if wanted[i] && !targets[i].copied {
            links.extend(import_session(conn, s, &targets[i].ext_id)?);
        }
    }
    for link in links {
        let ext_id = match index.get(&(link.harness.as_str(), link.ext_id)) {
            Some(i) => targets[*i].ext_id.clone(),
            None => local_id(&machine_id, link.harness, link.ext_id.to_owned()),
        };
        if let Some(to) = ingest::session_id(conn, link.harness.as_str(), &ext_id)? {
            ingest::link_session(conn, link.column, link.session, to)?;
        }
    }

    let inserted = ingest::insert_events(conn, None, &priced)?;
    for (harness, list) in &messages {
        ingest::insert_messages(conn, harness.as_str(), list, true)?;
    }
    conn.execute(
        "INSERT INTO sync_peer_day(machine_id, day, hash) VALUES (?1, ?2, ?3)
         ON CONFLICT(machine_id, day) DO UPDATE SET hash = excluded.hash",
        params![machine_id, day.to_string(), hash],
    )?;
    Ok(inserted)
}

/// Where a peer's session goes in this database.
struct Target {
    ext_id: String,
    /// This machine read the same session itself, so the peer's rows are left out.
    copied: bool,
}

fn target(conn: &Connection, machine_id: &str, s: &SessionUpsert) -> Result<Target> {
    let copied = SPLIT_PER_MACHINE.contains(&s.harness)
        && conn
            .prepare_cached(
                "SELECT 1 FROM session s
                 WHERE s.harness_id = ?1 AND s.ext_id = ?2 AND (?3 IS NULL OR s.started_at = ?3)
                   AND EXISTS (SELECT 1 FROM usage_event e
                               WHERE e.session_id = s.id AND e.source_file_id IS NOT NULL)",
            )?
            .exists(params![
                s.harness.as_str(),
                s.ext_id,
                s.started_at
                    .filter(|_| s.harness == HarnessId::GOOSE)
                    .map(DbTs)
            ])?;
    Ok(Target {
        ext_id: if copied {
            s.ext_id.clone()
        } else {
            local_id(machine_id, &s.harness, s.ext_id.clone())
        },
        copied,
    })
}

/// Goose ids are only unique inside one Goose database.
fn local_id(machine_id: &str, harness: &HarnessId, id: String) -> String {
    if *harness == HarnessId::GOOSE {
        format!("{machine_id}/{id}")
    } else {
        id
    }
}

struct Link<'a> {
    harness: &'a HarnessId,
    session: SessionId,
    column: &'static str,
    ext_id: &'a str,
}

/// Creates or updates a session and returns the links to set once all of the bundle's
/// sessions exist. The peer's values replace local ones only if the peer saw the
/// session later.
fn import_session<'a>(
    conn: &Connection,
    s: &'a SessionUpsert,
    ext_id: &str,
) -> Result<Vec<Link<'a>>> {
    let stored = StoredSession::find(conn, s.harness.as_str(), ext_id)?;
    let newer = match &stored {
        Some(local) => {
            s.ended_at > local.ended_at
                || (s.ended_at == local.ended_at && local.only_imported(conn)?)
        }
        None => true,
    };
    let has = |field: fn(&StoredSession) -> bool| !newer && stored.as_ref().is_some_and(field);
    let pick = |value: &Option<String>, local: bool| value.clone().filter(|_| !local);

    let project = if has(|l| l.project) {
        ProjectId::NONE
    } else {
        ingest::upsert_project(conn, s.project_path.as_deref())?
    };
    let session = ingest::upsert_session(
        conn,
        &SessionUpsert {
            title: pick(&s.title, has(|l| l.title)),
            git_branch: pick(&s.git_branch, has(|l| l.git_branch)),
            harness_version: pick(&s.harness_version, has(|l| l.harness_version)),
            started_at: s.started_at,
            ended_at: s.ended_at,
            ..SessionUpsert::new(s.harness.clone(), ext_id)
        },
        project,
    )?;
    Ok([
        ("parent_session_id", &s.parent_ext_id, has(|l| l.parent)),
        (
            "resumed_from_session_id",
            &s.resumed_from_ext_id,
            has(|l| l.resumed_from),
        ),
    ]
    .into_iter()
    .filter(|(_, _, local)| !local)
    .filter_map(|(column, linked, _)| {
        Some(Link {
            harness: &s.harness,
            session,
            column,
            ext_id: linked.as_deref()?,
        })
    })
    .collect())
}

/// Which values a session already has.
struct StoredSession {
    id: i64,
    ended_at: Option<Timestamp>,
    title: bool,
    git_branch: bool,
    harness_version: bool,
    project: bool,
    parent: bool,
    resumed_from: bool,
}

impl StoredSession {
    fn find(conn: &Connection, harness: &str, ext_id: &str) -> Result<Option<StoredSession>> {
        Ok(conn
            .prepare_cached(
                "SELECT id, ended_at, title IS NOT NULL, git_branch IS NOT NULL,
                        harness_version IS NOT NULL, project_id != 0,
                        parent_session_id IS NOT NULL, resumed_from_session_id IS NOT NULL
                 FROM session WHERE harness_id = ?1 AND ext_id = ?2",
            )?
            .query_row([harness, ext_id], |r| {
                Ok(StoredSession {
                    id: r.get(0)?,
                    ended_at: ts_opt(r.get(1)?),
                    title: r.get(2)?,
                    git_branch: r.get(3)?,
                    harness_version: r.get(4)?,
                    project: r.get(5)?,
                    parent: r.get(6)?,
                    resumed_from: r.get(7)?,
                })
            })
            .optional()?)
    }

    /// True if peers sent this session's rows and this machine read none of them. Its
    /// metadata then follows the peer, so a new title arrives without new usage.
    fn only_imported(&self, conn: &Connection) -> Result<bool> {
        Ok(conn
            .prepare_cached(
                "SELECT COALESCE(MIN(imported), 0) FROM (
                   SELECT source_file_id IS NULL AS imported FROM usage_event
                   WHERE session_id = ?1
                   UNION ALL
                   SELECT imported FROM message WHERE session_id = ?1)",
            )?
            .query_row([self.id], |r| r.get(0))?)
    }
}

fn invalid(what: impl std::fmt::Display) -> StoreError {
    StoreError::InvalidBundle(what.to_string())
}

/// Rejects what the insert code trusts adapters not to produce: values that overflow the
/// rollups or that cannot be read back.
fn validate(b: &DayBundle) -> Result<()> {
    if b.machine_id.is_empty() || b.machine_id.contains('/') {
        return Err(invalid(format!("machine id {:?}", b.machine_id)));
    }
    if b.day.year() < 0 {
        return Err(invalid(format!("day {}", b.day)));
    }
    for s in &b.sessions {
        if s.started_at.is_none() {
            return Err(invalid(format!("session {:?} has no start", s.ext_id)));
        }
        for ts in [s.started_at, s.ended_at].into_iter().flatten() {
            if utc_day(ts).year() < 0 {
                return Err(invalid(format!("time {ts} of session {:?}", s.ext_id)));
            }
        }
    }
    let max_cost = MAX_COST.to_usd();
    for e in &b.events {
        let t = e.tokens();
        let tokens_ok = [
            t.input,
            t.output,
            t.cache_write_5m,
            t.cache_write_1h,
            t.cache_read,
            t.reasoning,
        ]
        .iter()
        .all(|n| *n <= MAX_TOKENS);
        if !tokens_ok || e.reported_cost.as_ref().is_some_and(|c| c.abs() > max_cost) {
            return Err(invalid(format!("usage of event {:?}", e.dedup_key)));
        }
        if utc_day(e.ts) != b.day {
            return Err(invalid(format!(
                "event {:?} is not on {}",
                e.dedup_key, b.day
            )));
        }
    }
    for m in b.messages.values().flatten() {
        if utc_day(m.ts) != b.day {
            return Err(invalid(format!("message {:?} is not on {}", m.key, b.day)));
        }
    }
    Ok(())
}

fn utc_day(ts: Timestamp) -> Date {
    TimeZone::UTC.to_datetime(ts).date()
}

/// Bounds of a day in stored timestamps, which all start with `YYYY-MM-DDT`.
fn day_bounds(day: Date) -> (String, String) {
    (format!("{day}T"), format!("{day}U"))
}
