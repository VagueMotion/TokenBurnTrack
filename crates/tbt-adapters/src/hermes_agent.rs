use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tbt_core::{
    Cursor, Error, HarnessAdapter, HarnessId, ParseWarning, ReadBatch, Result, SessionUpsert,
    SourceKind, SourceRef, Timestamp, TokenCounts, UsageEvent,
};

use crate::sqlite::{is_busy, is_read_only, open_read_only, table_exists, wal_path};

const HARNESS: HarnessId = HarnessId::HERMES_AGENT;

const DB_FILE: &str = "state.db";
const PROFILES_DIR: &str = "profiles";
const UNKNOWN_MODEL: &str = "unknown";
const LOCAL_PROVIDERS: [&str; 2] = ["lmstudio", "custom"];
const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy)]
pub struct HermesAgentAdapter {
    busy_timeout: Duration,
}

impl Default for HermesAgentAdapter {
    fn default() -> Self {
        HermesAgentAdapter::new()
    }
}

impl HermesAgentAdapter {
    pub fn new() -> HermesAgentAdapter {
        HermesAgentAdapter {
            busy_timeout: DEFAULT_BUSY_TIMEOUT,
        }
    }
}

pub fn roots_from(
    hermes_home: Option<PathBuf>,
    home: Option<PathBuf>,
    local_appdata: Option<PathBuf>,
    windows: bool,
) -> Vec<PathBuf> {
    if let Some(dir) = hermes_home.filter(|p| p.is_absolute()) {
        let in_profiles = dir
            .parent()
            .is_some_and(|p| p.file_name() == Some(PROFILES_DIR.as_ref()));
        return match dir.parent().and_then(Path::parent) {
            Some(root) if in_profiles => vec![root.to_path_buf()],
            _ => vec![dir],
        };
    }
    let base = if windows {
        local_appdata
            .or_else(|| home.map(|h| h.join("AppData").join("Local")))
            .map(|d| d.join("hermes"))
    } else {
        home.map(|h| h.join(".hermes"))
    };
    base.into_iter().collect()
}

fn default_roots() -> Vec<PathBuf> {
    let var = |name: &str| {
        std::env::var_os(name)
            .filter(|v: &OsString| !v.is_empty())
            .map(PathBuf::from)
    };
    roots_from(
        var("HERMES_HOME"),
        std::env::home_dir(),
        var("LOCALAPPDATA"),
        cfg!(windows),
    )
}

fn state_dbs(root: &Path, found: &mut Vec<PathBuf>) {
    let is_file = |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.is_file());
    let own = root.join(DB_FILE);
    if is_file(&own) {
        found.push(own);
    }
    let Ok(entries) = std::fs::read_dir(root.join(PROFILES_DIR)) else {
        return;
    };
    for entry in entries.flatten() {
        let db = entry.path().join(DB_FILE);
        if is_file(&db) {
            found.push(db);
        }
    }
}

impl HarnessAdapter for HermesAgentAdapter {
    fn id(&self) -> HarnessId {
        HARNESS
    }

    fn display_name(&self) -> &str {
        "Hermes Agent"
    }

    fn default_roots(&self) -> Vec<PathBuf> {
        default_roots()
    }

    fn discover(&self, roots: &[PathBuf]) -> Result<Vec<SourceRef>> {
        let mut found = Vec::new();
        for root in roots {
            match std::fs::metadata(root) {
                Ok(meta) if meta.is_file() => found.push(root.clone()),
                Ok(meta) if meta.is_dir() => state_dbs(root, &mut found),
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

impl HermesAgentAdapter {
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
        let data = read_data(&tx)?;
        tx.rollback()?;
        let Some((sessions, rows)) = data else {
            return Ok((ReadBatch::default(), state.clone()));
        };
        let mut reader = Reader {
            src,
            batch: ReadBatch::default(),
            sessions,
            touched: Vec::new(),
        };
        let state = reader.read(state, rows);
        reader.upsert_sessions();
        Ok((reader.batch, state))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct State {
    totals: BTreeMap<String, Usage>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Usage {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    reasoning: u64,
    calls: u64,
}

impl Usage {
    fn counts(&self) -> TokenCounts {
        TokenCounts {
            input: self.input,
            output: self.output,
            cache_write_5m: self.cache_write,
            cache_write_1h: 0,
            cache_read: self.cache_read,
            reasoning: self.reasoning.min(self.output),
        }
    }

    fn since(&self, prev: &Usage) -> Usage {
        let d = |now: u64, before: u64| if now < before { now } else { now - before };
        Usage {
            input: d(self.input, prev.input),
            output: d(self.output, prev.output),
            cache_read: d(self.cache_read, prev.cache_read),
            cache_write: d(self.cache_write, prev.cache_write),
            reasoning: d(self.reasoning, prev.reasoning),
            calls: d(self.calls, prev.calls),
        }
    }

    fn has_tokens(&self) -> bool {
        self.counts().total() > 0
    }
}

struct SessionRow {
    source: Option<String>,
    parent_id: Option<String>,
    delegate_from: Option<String>,
    title: Option<String>,
    cwd: Option<String>,
    git_branch: Option<String>,
    started_at: Option<f64>,
    ended_at: Option<f64>,
    last_activity_at: Option<f64>,
}

impl SessionRow {
    fn parent(&self) -> Option<&str> {
        let subagent = self.source.as_deref() == Some("subagent");
        self.delegate_from
            .as_deref()
            .or(self.parent_id.as_deref().filter(|_| subagent))
            .filter(|p| !p.is_empty())
    }
}

struct UsageRow {
    session_id: String,
    model: String,
    provider: String,
    base_url: String,
    mode: String,
    task: String,
    usage: Usage,
    last_seen: Option<f64>,
}

impl UsageRow {
    fn key(&self, sep: &str) -> String {
        [
            self.session_id.as_str(),
            &self.model,
            &self.provider,
            &self.base_url,
            &self.mode,
            &self.task,
        ]
        .join(sep)
    }
}

struct Reader<'a> {
    src: &'a SourceRef,
    batch: ReadBatch,
    sessions: HashMap<String, SessionRow>,
    touched: Vec<String>,
}

impl Reader<'_> {
    fn read(&mut self, state: &State, rows: Vec<UsageRow>) -> State {
        let mut next = State::default();
        for row in rows {
            let key = row.key("\u{1f}");
            let prev = state.totals.get(&key).copied().unwrap_or_default();
            if row.usage == prev {
                if row.usage != Usage::default() {
                    next.totals.insert(key, prev);
                }
                continue;
            }
            let delta = row.usage.since(&prev);
            if !delta.has_tokens() {
                next.totals.insert(key, row.usage);
                continue;
            }
            if self.event(&row, delta) {
                next.totals.insert(key, row.usage);
            } else if prev != Usage::default() {
                next.totals.insert(key, prev);
            }
        }
        next
    }

    fn event(&mut self, row: &UsageRow, delta: Usage) -> bool {
        let session = self.sessions.get(&row.session_id);
        let ts = row
            .last_seen
            .or(session.and_then(|s| s.last_activity_at.or(s.ended_at).or(s.started_at)))
            .and_then(timestamp);
        let Some(ts) = ts else {
            let message = format!(
                "session {}: usage for {} has no valid time; skipped",
                row.session_id, row.model
            );
            self.batch.warnings.push(warning(self.src, message));
            return false;
        };
        let model = match row.model.trim() {
            "" => UNKNOWN_MODEL.to_owned(),
            m => m.to_owned(),
        };
        let raw = json!({
            "model": row.model,
            "billingProvider": row.provider,
            "billingMode": row.mode,
            "task": row.task,
            "total": row.usage,
        });
        let mut event = UsageEvent {
            harness: HARNESS,
            dedup_key: format!(
                "{}:{}:{}:{}",
                row.key(":"),
                row.usage.calls,
                row.usage.counts().total(),
                row.usage.reasoning
            ),
            session_ext_id: row.session_id.clone(),
            ts,
            provider: provider_for(&row.provider, &model),
            model,
            input_tokens: 0,
            output_tokens: 0,
            cache_write_5m_tokens: 0,
            cache_write_1h_tokens: 0,
            cache_read_tokens: 0,
            reasoning_tokens: 0,
            reported_cost: None,
            project_path: session.and_then(|s| s.cwd.clone()),
            git_branch: session.and_then(|s| s.git_branch.clone()),
            raw: serde_json::value::to_raw_value(&raw).ok(),
        };
        event.set_tokens(delta.counts());
        self.batch.events.push(event);
        self.touched.push(row.session_id.clone());
        true
    }

    fn upsert_sessions(&mut self) {
        self.touched.sort();
        self.touched.dedup();
        for id in std::mem::take(&mut self.touched) {
            let mut session = SessionUpsert::new(HARNESS, id.as_str());
            if let Some(s) = self.sessions.get(&id) {
                session.project_path = s.cwd.clone();
                session.title = s.title.clone();
                session.git_branch = s.git_branch.clone();
                session.started_at = s.started_at.and_then(timestamp);
                session.ended_at = s.ended_at.and_then(timestamp);
                session.parent_ext_id = s.parent().map(str::to_owned);
            }
            self.batch.sessions.push(session);
        }
    }
}

type Data = (HashMap<String, SessionRow>, Vec<UsageRow>);

fn read_data(conn: &Connection) -> rusqlite::Result<Option<Data>> {
    if !table_exists(conn, "sessions")? || !table_exists(conn, "session_model_usage")? {
        return Ok(None);
    }
    let has = |table: &str, column: &str| -> rusqlite::Result<bool> {
        conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
            [table, column],
            |r| r.get(0),
        )
    };
    let col = |column: &'static str| -> rusqlite::Result<&'static str> {
        Ok(if has("sessions", column)? {
            column
        } else {
            "NULL"
        })
    };
    let sql = format!(
        "SELECT id, source, parent_session_id, {}, {}, {}, {}, started_at, ended_at, {}
         FROM sessions",
        col("model_config")?,
        col("title")?,
        col("cwd")?,
        col("git_branch")?,
        col("last_activity_at")?,
    );
    let sessions = conn
        .prepare(&sql)?
        .query_map([], session_row)?
        .collect::<rusqlite::Result<HashMap<_, _>>>()?;
    let task = if has("session_model_usage", "task")? {
        "task"
    } else {
        "''"
    };
    let sql = format!(
        "SELECT session_id, model, billing_provider, billing_base_url, billing_mode, {task},
                input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                reasoning_tokens, api_call_count, last_seen
         FROM session_model_usage
         ORDER BY COALESCE(last_seen, first_seen, 0), session_id, model, billing_provider,
                  billing_base_url, billing_mode, {task}"
    );
    let rows = conn
        .prepare(&sql)?
        .query_map([], usage_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Some((sessions, rows)))
}

fn text(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<Option<String>> {
    Ok(r.get::<_, Option<String>>(i)?
        .filter(|s| !s.trim().is_empty()))
}

fn session_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(String, SessionRow)> {
    let model_config = text(r, 3)?;
    let delegate_from = model_config
        .as_deref()
        .and_then(|c| serde_json::from_str::<serde_json::Value>(c).ok())
        .and_then(|v| v.get("_delegate_from")?.as_str().map(str::to_owned));
    let session = SessionRow {
        source: text(r, 1)?,
        parent_id: text(r, 2)?,
        delegate_from,
        title: text(r, 4)?,
        cwd: text(r, 5)?,
        git_branch: text(r, 6)?,
        started_at: r.get(7)?,
        ended_at: r.get(8)?,
        last_activity_at: r.get(9)?,
    };
    Ok((r.get(0)?, session))
}

fn usage_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<UsageRow> {
    let n = |i: usize| -> rusqlite::Result<u64> {
        Ok(u64::try_from(r.get::<_, Option<i64>>(i)?.unwrap_or(0)).unwrap_or(0))
    };
    let s = |i: usize| -> rusqlite::Result<String> {
        Ok(r.get::<_, Option<String>>(i)?.unwrap_or_default())
    };
    Ok(UsageRow {
        session_id: r.get(0)?,
        model: s(1)?,
        provider: s(2)?,
        base_url: s(3)?,
        mode: s(4)?,
        task: s(5)?,
        usage: Usage {
            input: n(6)?,
            output: n(7)?,
            cache_read: n(8)?,
            cache_write: n(9)?,
            reasoning: n(10)?,
            calls: n(11)?,
        },
        last_seen: r.get(12)?,
    })
}

fn timestamp(seconds: f64) -> Option<Timestamp> {
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    Timestamp::from_millisecond((seconds * 1000.0).round() as i64).ok()
}

pub fn provider_for(billing_provider: &str, model: &str) -> String {
    let provider = billing_provider.trim();
    if LOCAL_PROVIDERS.contains(&provider) {
        return provider.to_owned();
    }
    match crate::models::known_provider(model) {
        Some(known) => known.to_owned(),
        None if provider.is_empty() => "hermes".to_owned(),
        None => provider.to_owned(),
    }
}

fn warning(src: &SourceRef, message: impl Into<String>) -> ParseWarning {
    ParseWarning::new(HARNESS, src, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roots_follow_hermes_home() {
        assert_eq!(
            roots_from(None, Some("/h".into()), None, false),
            [PathBuf::from("/h/.hermes")]
        );
        assert_eq!(
            roots_from(Some("/x/hermes".into()), Some("/h".into()), None, false),
            [PathBuf::from("/x/hermes")]
        );
        assert_eq!(
            roots_from(Some("/h/.hermes/profiles/work".into()), None, None, false),
            [PathBuf::from("/h/.hermes")]
        );
        assert_eq!(
            roots_from(None, Some("C:/U".into()), Some("C:/L".into()), true),
            [PathBuf::from("C:/L/hermes")]
        );
        assert_eq!(
            roots_from(Some("rel".into()), None, None, false),
            Vec::<PathBuf>::new()
        );
    }

    #[test]
    fn providers() {
        assert_eq!(provider_for("openrouter", "claude-sonnet-4-5"), "anthropic");
        assert_eq!(provider_for("openai-codex", "gpt-5.1-codex"), "openai");
        assert_eq!(provider_for("openrouter", "z-ai/glm-4.6"), "openrouter");
        assert_eq!(provider_for("lmstudio", "gpt-oss-20b"), "lmstudio");
        assert_eq!(provider_for("custom", "gpt-oss-20b"), "custom");
        assert_eq!(provider_for("", "unknown"), "hermes");
    }

    #[test]
    fn delta_resets_when_a_counter_goes_down() {
        let before = Usage {
            input: 100,
            output: 50,
            ..Usage::default()
        };
        let now = Usage {
            input: 140,
            output: 20,
            ..Usage::default()
        };
        let d = now.since(&before);
        assert_eq!((d.input, d.output), (40, 20));
    }
}
