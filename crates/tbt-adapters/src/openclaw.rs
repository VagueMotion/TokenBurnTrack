use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tbt_core::{
    Cursor, Decimal, Error, HarnessAdapter, HarnessId, ParseWarning, ReadBatch, Result,
    SessionUpsert, SourceKind, SourceRef, Timestamp, TokenCounts, UsageEvent,
};

use crate::sqlite::{is_busy, is_read_only, open_read_only, table_exists, wal_path};

const HARNESS: HarnessId = HarnessId::OPENCLAW;

const DB_FILE: &str = "openclaw-agent.sqlite";
const UNKNOWN: &str = "unknown";
const PROVIDER_BILLED: &str = "provider-billed";
const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy)]
pub struct OpenClawAdapter {
    busy_timeout: Duration,
}

impl Default for OpenClawAdapter {
    fn default() -> Self {
        OpenClawAdapter::new()
    }
}

impl OpenClawAdapter {
    pub fn new() -> OpenClawAdapter {
        OpenClawAdapter {
            busy_timeout: DEFAULT_BUSY_TIMEOUT,
        }
    }
}

pub fn roots_from(state_dir: Option<OsString>, home: Option<PathBuf>) -> Vec<PathBuf> {
    match state_dir.map(PathBuf::from).filter(|d| d.is_absolute()) {
        Some(dir) => vec![dir],
        None => home.map(|h| h.join(".openclaw")).into_iter().collect(),
    }
}

impl HarnessAdapter for OpenClawAdapter {
    fn id(&self) -> HarnessId {
        HARNESS
    }

    fn display_name(&self) -> &str {
        "OpenClaw"
    }

    fn default_roots(&self) -> Vec<PathBuf> {
        roots_from(std::env::var_os("OPENCLAW_STATE_DIR"), std::env::home_dir())
    }

    fn discover(&self, roots: &[PathBuf]) -> Result<Vec<SourceRef>> {
        let mut found = Vec::new();
        for root in roots {
            match std::fs::metadata(root) {
                Ok(meta) if meta.is_file() => found.push(root.clone()),
                Ok(meta) if meta.is_dir() => agent_dbs(root, &mut found),
                _ => {}
            }
        }
        found.sort();
        found.dedup();
        Ok(found
            .into_iter()
            .map(|p| SourceRef::new(p, SourceKind::Sqlite))
            .collect())
    }

    fn read(&self, src: &SourceRef, cursor: &Cursor) -> Result<ReadBatch> {
        let mut warnings = Vec::new();
        let state = match cursor.state::<State>() {
            Ok(state) => state.unwrap_or_default(),
            Err(e) => {
                warnings.push(warning(src, format!("{e}; reading from the start")));
                State::default()
            }
        };
        if !src.path.is_file() {
            return Err(Error::io(
                &src.path,
                std::io::Error::new(std::io::ErrorKind::NotFound, "database not found"),
            ));
        }
        match self.read_db(src, &state) {
            Ok((mut batch, state)) => {
                warnings.append(&mut batch.warnings);
                batch.warnings = warnings;
                batch.next_cursor = Cursor::from_state(&state)?;
                Ok(batch)
            }
            Err(e) if is_busy(&e) => {
                warnings.push(warning(
                    src,
                    format!("database is locked ({e}); will retry on the next run"),
                ));
                Ok(ReadBatch {
                    warnings,
                    ..ReadBatch::unchanged(cursor.clone())
                })
            }
            Err(e) => Err(Error::other(format!("{}: {e}", src.path.display()))),
        }
    }
}

fn agent_dbs(root: &Path, found: &mut Vec<PathBuf>) {
    let direct = root.join(DB_FILE);
    if direct.is_file() {
        found.push(direct);
    }
    let Ok(agents) = std::fs::read_dir(root.join("agents")) else {
        return;
    };
    for agent in agents.flatten() {
        let db = agent.path().join("agent").join(DB_FILE);
        if db.is_file() {
            found.push(db);
        }
    }
}

impl OpenClawAdapter {
    fn read_db(&self, src: &SourceRef, state: &State) -> rusqlite::Result<(ReadBatch, State)> {
        match self.read_db_with(src, state, false) {
            Err(e) if is_read_only(&e) && !wal_path(&src.path).exists() => {
                self.read_db_with(src, state, true)
            }
            other => other,
        }
    }

    fn read_db_with(
        &self,
        src: &SourceRef,
        state: &State,
        immutable: bool,
    ) -> rusqlite::Result<(ReadBatch, State)> {
        let conn = open_read_only(&src.path, immutable)?;
        conn.busy_timeout(self.busy_timeout)?;
        let tx = conn.unchecked_transaction()?;
        let data = read_data(&tx, state)?;
        let Some(data) = data else {
            tx.rollback()?;
            return Ok((ReadBatch::default(), state.clone()));
        };
        let mut reader = Reader {
            src,
            batch: ReadBatch::default(),
            has_zstd: data.has_zstd,
            windows: data.windows,
            headers: HashMap::new(),
            touched: Vec::new(),
        };
        for row in &data.rows {
            reader.row(&tx, row)?;
        }
        reader.upsert_sessions();
        tx.rollback()?;
        Ok((reader.batch, State { seqs: data.heads }))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct State {
    seqs: BTreeMap<String, i64>,
}

struct Window {
    created_at: Option<i64>,
    previous: Option<String>,
    title: Option<String>,
    provider: Option<String>,
    model: Option<String>,
}

struct Row {
    session_id: String,
    seq: i64,
    payload: Payload,
    created_at: i64,
}

enum Payload {
    Json(String),
    Zstd(Vec<u8>),
    Archived,
}

struct Data {
    has_zstd: bool,
    heads: BTreeMap<String, i64>,
    rows: Vec<Row>,
    windows: HashMap<String, Window>,
}

#[derive(Debug, Clone, Default)]
struct Header {
    cwd: Option<String>,
    copied_until: Option<Timestamp>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawHeader {
    cwd: Option<String>,
    timestamp: Option<Timestamp>,
    parent_session: Option<String>,
    inherited_through: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Entry {
    id: Option<String>,
    timestamp: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    usage: Option<Usage>,
    message: Option<Message>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Message {
    role: String,
    provider: Option<String>,
    model: Option<String>,
    usage: Option<Usage>,
    timestamp: Option<f64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Usage {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    cache_write_1h: u64,
    reasoning_tokens: u64,
    usage_report: Option<UsageReport>,
    cost: Option<Cost>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct UsageReport {
    state: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Cost {
    total: Option<f64>,
    total_origin: Option<String>,
}

impl Usage {
    fn tokens(&self) -> TokenCounts {
        let cache_write_1h = self.cache_write_1h.min(self.cache_write);
        TokenCounts {
            input: self.input,
            output: self.output,
            cache_write_5m: self.cache_write - cache_write_1h,
            cache_write_1h,
            cache_read: self.cache_read,
            reasoning: self.reasoning_tokens.min(self.output),
        }
    }

    fn reported_cost(&self) -> Option<Decimal> {
        let cost = self.cost.as_ref()?;
        if cost.total_origin.as_deref() != Some(PROVIDER_BILLED) {
            return None;
        }
        cost.total.and_then(cost_decimal)
    }
}

struct Reader<'a> {
    src: &'a SourceRef,
    batch: ReadBatch,
    has_zstd: bool,
    windows: HashMap<String, Window>,
    headers: HashMap<String, Header>,
    touched: Vec<String>,
}

impl Reader<'_> {
    fn warn(&mut self, row: &Row, message: impl Into<String>) {
        let (session, seq) = (&row.session_id, row.seq);
        let message = message.into();
        self.batch.warnings.push(warning(
            self.src,
            format!("session {session} event {seq}: {message}"),
        ));
    }

    fn row(&mut self, conn: &Connection, row: &Row) -> rusqlite::Result<()> {
        let value = match decode(&row.payload) {
            Ok(Some(v)) => v,
            Ok(None) => return Ok(()),
            Err(e) => {
                self.warn(row, e);
                return Ok(());
            }
        };
        let entry = match Entry::deserialize(&value) {
            Ok(e) => e,
            Err(e) => {
                self.warn(row, e.to_string());
                return Ok(());
            }
        };
        let Some(msg) = &entry.message else {
            return Ok(());
        };
        if !matches!(
            msg.role.as_str(),
            "assistant" | "user" | "tool" | "toolResult"
        ) {
            return Ok(());
        }
        let Some(usage) = msg.usage.as_ref().or(entry.usage.as_ref()) else {
            return Ok(());
        };
        if usage
            .usage_report
            .as_ref()
            .is_some_and(|r| r.state == "unavailable")
        {
            return Ok(());
        }
        let tokens = usage.tokens();
        if tokens.is_zero() {
            return Ok(());
        }
        let Some(id) = entry.id.clone().filter(|id| !id.is_empty()) else {
            self.warn(row, "usage entry has no `id`");
            return Ok(());
        };
        let ts = msg
            .timestamp
            .filter(|ms| ms.is_finite())
            .and_then(|ms| Timestamp::from_millisecond(ms as i64).ok())
            .or_else(|| entry.timestamp.as_deref().and_then(|t| t.parse().ok()))
            .or_else(|| Timestamp::from_millisecond(row.created_at).ok());
        let Some(ts) = ts else {
            self.warn(row, "usage entry has no valid timestamp");
            return Ok(());
        };
        let header = self.header(conn, &row.session_id)?;
        if header.copied_until.is_some_and(|until| ts <= until) {
            return Ok(());
        }
        let project_path = header.cwd;
        let window = self.windows.get(&row.session_id);
        let provider = msg
            .provider
            .clone()
            .or(entry.provider.clone())
            .or_else(|| window.and_then(|w| w.provider.clone()))
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| UNKNOWN.to_owned());
        let model = msg
            .model
            .clone()
            .or(entry.model.clone())
            .or_else(|| window.and_then(|w| w.model.clone()))
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| UNKNOWN.to_owned());
        let raw = value
            .pointer("/message/usage")
            .or_else(|| value.get("usage"));

        let mut event = UsageEvent {
            harness: HARNESS,
            dedup_key: id,
            session_ext_id: row.session_id.clone(),
            ts,
            provider,
            model,
            input_tokens: 0,
            output_tokens: 0,
            cache_write_5m_tokens: 0,
            cache_write_1h_tokens: 0,
            cache_read_tokens: 0,
            reasoning_tokens: 0,
            reported_cost: usage.reported_cost(),
            project_path,
            git_branch: None,
            raw: raw.and_then(|r| serde_json::value::to_raw_value(r).ok()),
        };
        event.set_tokens(tokens);
        self.batch.events.push(event);
        self.touched.push(row.session_id.clone());
        Ok(())
    }

    fn header(&mut self, conn: &Connection, session_id: &str) -> rusqlite::Result<Header> {
        if let Some(header) = self.headers.get(session_id) {
            return Ok(header.clone());
        }
        let header = read_header(conn, self.has_zstd, session_id)?
            .and_then(|h| decode(&h).ok().flatten())
            .filter(|v| v.get("type").and_then(Value::as_str) == Some("session"))
            .and_then(|v| RawHeader::deserialize(&v).ok())
            .map(|h| Header {
                cwd: h.cwd.filter(|c| !c.is_empty()),
                copied_until: h
                    .timestamp
                    .filter(|_| h.parent_session.is_some() || !h.inherited_through.is_empty()),
            })
            .unwrap_or_default();
        self.headers.insert(session_id.to_owned(), header.clone());
        Ok(header)
    }

    fn upsert_sessions(&mut self) {
        self.touched.sort();
        self.touched.dedup();
        for id in std::mem::take(&mut self.touched) {
            let mut session = SessionUpsert::new(HARNESS, id.clone());
            session.project_path = self.headers.get(&id).and_then(|h| h.cwd.clone());
            if let Some(w) = self.windows.get(&id) {
                session.title = w.title.clone();
                session.started_at = w
                    .created_at
                    .and_then(|ms| Timestamp::from_millisecond(ms).ok());
                session.resumed_from_ext_id = w.previous.clone().filter(|p| *p != id);
            }
            self.batch.sessions.push(session);
        }
    }
}

fn decode(payload: &Payload) -> std::result::Result<Option<Value>, String> {
    let mut out = String::new();
    let text = match payload {
        Payload::Json(text) => text,
        Payload::Zstd(data) => {
            ruzstd::decoding::StreamingDecoder::new(data.as_slice())
                .map_err(|e| format!("bad zstd data: {e}"))?
                .read_to_string(&mut out)
                .map_err(|e| format!("bad zstd data: {e}"))?;
            &out
        }
        Payload::Archived => return Ok(None),
    };
    serde_json::from_str(text)
        .map(Some)
        .map_err(|e| format!("invalid JSON: {e}"))
}

fn has_column(conn: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
        [table, column],
        |r| r.get(0),
    )
}

fn zstd_column(has_zstd: bool, alias: &str) -> String {
    if has_zstd {
        format!("{alias}event_zstd")
    } else {
        "NULL".to_owned()
    }
}

fn payload(json: Option<String>, zstd: Option<Vec<u8>>) -> Payload {
    match (json, zstd) {
        (Some(json), _) => Payload::Json(json),
        (None, Some(zstd)) => Payload::Zstd(zstd),
        (None, None) => Payload::Archived,
    }
}

fn read_header(
    conn: &Connection,
    has_zstd: bool,
    session_id: &str,
) -> rusqlite::Result<Option<Payload>> {
    let sql = format!(
        "SELECT event_json, {} FROM transcript_events WHERE session_id = ?1 ORDER BY seq LIMIT 1",
        zstd_column(has_zstd, "")
    );
    conn.query_row(&sql, [session_id], |r| Ok(payload(r.get(0)?, r.get(1)?)))
        .optional()
}

fn read_data(conn: &Connection, state: &State) -> rusqlite::Result<Option<Data>> {
    if !table_exists(conn, "transcript_events")? || !table_exists(conn, "session_windows")? {
        return Ok(None);
    }
    let heads = conn
        .prepare("SELECT session_id, MAX(seq) FROM transcript_events GROUP BY session_id")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<BTreeMap<String, i64>>>()?;

    let has_zstd = has_column(conn, "transcript_events", "event_zstd")?;
    let role_filter = if has_column(conn, "transcript_events", "message_role")? {
        "AND (e.message_role IS NULL OR e.message_role <> 'user')"
    } else {
        ""
    };
    let sql = format!(
        "SELECT e.session_id, e.seq, e.event_json, {}, e.created_at
         FROM transcript_events e
         LEFT JOIN json_each(?1) c ON c.key = e.session_id
         WHERE e.seq > coalesce(c.value, -1) {role_filter}
         ORDER BY e.created_at, e.session_id, e.seq",
        zstd_column(has_zstd, "e."),
    );
    let seqs = serde_json::to_string(&state.seqs).unwrap_or_else(|_| "{}".to_owned());
    let rows = conn
        .prepare(&sql)?
        .query_map([seqs], |r| {
            Ok(Row {
                session_id: r.get(0)?,
                seq: r.get(1)?,
                payload: payload(r.get(2)?, r.get(3)?),
                created_at: r.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let col = |c: &'static str| -> rusqlite::Result<String> {
        Ok(if has_column(conn, "session_windows", c)? {
            format!("w.{c}")
        } else {
            "NULL".to_owned()
        })
    };
    let windows_sql = format!(
        "SELECT w.session_id, w.created_at, {}, {}, {}, {} FROM session_windows w",
        col("previous_session_id")?,
        col("display_name")?,
        col("model_provider")?,
        col("model")?,
    );
    let windows = conn
        .prepare(&windows_sql)?
        .query_map([], |r| {
            let text = |i: usize| -> rusqlite::Result<Option<String>> {
                Ok(r.get::<_, Option<String>>(i)?
                    .filter(|s| !s.trim().is_empty()))
            };
            Ok((
                r.get::<_, String>(0)?,
                Window {
                    created_at: r.get(1)?,
                    previous: text(2)?,
                    title: text(3)?,
                    provider: text(4)?,
                    model: text(5)?,
                },
            ))
        })?
        .collect::<rusqlite::Result<HashMap<_, _>>>()?;
    Ok(Some(Data {
        has_zstd,
        heads,
        rows,
        windows,
    }))
}

fn cost_decimal(cost: f64) -> Option<Decimal> {
    if !cost.is_finite() || cost <= 0.0 {
        return None;
    }
    cost.to_string().parse().ok()
}

fn warning(src: &SourceRef, message: impl Into<String>) -> ParseWarning {
    ParseWarning::new(HARNESS, src, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roots_follow_openclaw_state_dir() {
        assert_eq!(
            roots_from(Some("/s".into()), Some("/h".into())),
            [PathBuf::from("/s")]
        );
        assert_eq!(
            roots_from(Some("rel".into()), Some("/h".into())),
            [PathBuf::from("/h/.openclaw")]
        );
        assert!(roots_from(None, None).is_empty());
    }

    #[test]
    fn cache_write_1h_is_a_subset() {
        let usage = Usage {
            input: 10,
            output: 20,
            cache_read: 30,
            cache_write: 40,
            cache_write_1h: 15,
            reasoning_tokens: 50,
            ..Usage::default()
        };
        let t = usage.tokens();
        assert_eq!(
            (
                t.input,
                t.output,
                t.cache_write_5m,
                t.cache_write_1h,
                t.cache_read,
                t.reasoning
            ),
            (10, 20, 25, 15, 30, 20)
        );
    }
}
