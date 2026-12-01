use std::ffi::OsString;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tbt_core::jsonl::{FileCursor, JsonlLine, JsonlReader, ReadStart};
use tbt_core::{
    Cursor, Decimal, HarnessAdapter, HarnessId, ParseWarning, ReadBatch, Result, SessionUpsert,
    SourceKind, SourceRef, Timestamp, TokenCounts, UsageEvent,
};

use crate::discover;

const UNKNOWN: &str = "unknown";

#[derive(Debug, Clone, Copy, Default)]
pub struct OhMyPiAdapter;

impl OhMyPiAdapter {
    pub fn new() -> OhMyPiAdapter {
        OhMyPiAdapter
    }
}

pub fn default_roots_from(home: Option<PathBuf>, xdg_data: Option<OsString>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = home {
        let base = home.join(".omp");
        roots.push(base.join("agent").join("sessions"));
        for profile in subdirs(&base.join("profiles")) {
            roots.push(profile.join("agent").join("sessions"));
        }
    }
    if let Some(xdg) = xdg_data.filter(|d| !d.is_empty()) {
        let base = PathBuf::from(xdg).join("omp");
        roots.push(base.join("sessions"));
        for profile in subdirs(&base.join("profiles")) {
            roots.push(profile.join("sessions"));
        }
    }
    roots
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    dirs.sort();
    dirs
}

impl HarnessAdapter for OhMyPiAdapter {
    fn id(&self) -> HarnessId {
        HarnessId::OH_MY_PI
    }

    fn display_name(&self) -> &str {
        "oh-my-pi"
    }

    fn default_roots(&self) -> Vec<PathBuf> {
        let xdg = if cfg!(any(target_os = "linux", target_os = "macos")) {
            std::env::var_os("XDG_DATA_HOME")
        } else {
            None
        };
        default_roots_from(std::env::home_dir(), xdg)
    }

    fn discover(&self, roots: &[PathBuf]) -> Result<Vec<SourceRef>> {
        Ok(discover::sources_with_extension(
            roots,
            "jsonl",
            SourceKind::JsonlFile,
        ))
    }

    fn read(&self, src: &SourceRef, cursor: &Cursor) -> Result<ReadBatch> {
        let mut warnings = Vec::new();
        let mut state = match cursor.state::<State>() {
            Ok(state) => state.unwrap_or_default(),
            Err(e) => {
                warnings.push(warning(src, format!("{e}; reading from the start")));
                State::default()
            }
        };

        let mut reader = JsonlReader::open(&src.path, &state.file)?;
        match reader.start() {
            ReadStart::Unchanged => return Ok(ReadBatch::unchanged(cursor.clone())),
            ReadStart::Continue => {}
            ReadStart::Fresh | ReadStart::Restarted(_) => state = State::default(),
        }

        let mut b = Builder {
            src,
            state,
            batch: ReadBatch {
                warnings,
                ..ReadBatch::default()
            },
            touched: false,
        };
        for line in reader.by_ref() {
            match line {
                Ok(line) => b.line(&line),
                Err(e) => {
                    b.batch.warnings.push(warning(src, e.to_string()));
                    break;
                }
            }
        }
        b.finish(reader.into_cursor())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    #[serde(flatten)]
    file: FileCursor,
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<Header>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_ts: Option<Timestamp>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Header {
    id: String,
    timestamp: Option<Timestamp>,
    cwd: Option<String>,
    #[serde(rename = "parentSession", skip_serializing_if = "Option::is_none")]
    parent_session: Option<String>,
    #[serde(skip_serializing)]
    title: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Entry {
    #[serde(rename = "type")]
    kind: String,
    id: Option<String>,
    timestamp: Option<String>,
    message: Option<Message>,
    provider: Option<String>,
    model: Option<String>,
    usage: Option<Usage>,
    title: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Message {
    role: String,
    provider: Option<String>,
    model: Option<String>,
    usage: Option<Usage>,
    timestamp: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Usage {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    reasoning_tokens: u64,
    cttl: Option<CacheTtl>,
    orchestration: Option<Orchestration>,
    cost: Option<Cost>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct CacheTtl {
    ephemeral1h: u64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Orchestration {
    input: u64,
    cache_read: u64,
    output: u64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Cost {
    total: Option<f64>,
}

impl Usage {
    fn tokens(&self) -> TokenCounts {
        let orch = self.orchestration.as_ref();
        let output = self.output + orch.map_or(0, |o| o.output);
        let cache_write_1h = self
            .cttl
            .as_ref()
            .map_or(0, |c| c.ephemeral1h)
            .min(self.cache_write);
        TokenCounts {
            input: self.input + orch.map_or(0, |o| o.input),
            output,
            cache_write_5m: self.cache_write - cache_write_1h,
            cache_write_1h,
            cache_read: self.cache_read + orch.map_or(0, |o| o.cache_read),
            reasoning: self.reasoning_tokens.min(output),
        }
    }
}

struct Builder<'a> {
    src: &'a SourceRef,
    state: State,
    batch: ReadBatch,
    touched: bool,
}

impl Builder<'_> {
    fn warn(&mut self, line: &JsonlLine, message: impl Into<String>) {
        self.batch
            .warnings
            .push(warning(self.src, message).at(line.line_no, line.offset));
    }

    fn set_title(&mut self, title: Option<&str>) {
        if let Some(title) = title.filter(|t| !t.is_empty()) {
            self.state.title = Some(title.to_owned());
            self.touched = true;
        }
    }

    fn line(&mut self, line: &JsonlLine) {
        let value: Value = match serde_json::from_str(&line.text) {
            Ok(v) => v,
            Err(e) => return self.warn(line, format!("invalid JSON: {e}")),
        };
        if value.get("type").and_then(Value::as_str) == Some("session") {
            match Header::deserialize(&value) {
                Ok(h) if !h.id.is_empty() => {
                    if self.state.title.is_none() {
                        self.set_title(h.title.as_deref());
                    }
                    self.state.session = Some(h);
                    self.touched = true;
                }
                Ok(_) => self.warn(line, "session header has no `id`"),
                Err(e) => self.warn(line, format!("session header: {e}")),
            }
            return;
        }
        let entry = match Entry::deserialize(&value) {
            Ok(e) => e,
            Err(e) => return self.warn(line, e.to_string()),
        };
        if entry.kind == "title" {
            return self.set_title(entry.title.as_deref());
        }
        if self.state.session.is_none() {
            return self.warn(line, "entry before the session header");
        }
        let ts = entry.timestamp.as_deref().and_then(|t| t.parse().ok());

        match entry.kind.as_str() {
            "title_change" => self.set_title(entry.title.as_deref()),
            "message" => {
                let Some(msg) = &entry.message else { return };
                if msg.role != "assistant" {
                    return;
                }
                let ts = msg
                    .timestamp
                    .filter(|ms| *ms > 0)
                    .and_then(|ms| Timestamp::from_millisecond(ms).ok())
                    .or(ts);
                self.usage(
                    line,
                    &entry,
                    (msg.provider.as_deref(), msg.model.as_deref()),
                    msg.usage.as_ref(),
                    value.pointer("/message/usage"),
                    ts,
                );
            }
            "model_usage" => self.usage(
                line,
                &entry,
                (entry.provider.as_deref(), entry.model.as_deref()),
                entry.usage.as_ref(),
                value.get("usage"),
                ts,
            ),
            _ => {}
        }
    }

    fn usage(
        &mut self,
        line: &JsonlLine,
        entry: &Entry,
        (provider, model): (Option<&str>, Option<&str>),
        usage: Option<&Usage>,
        raw: Option<&Value>,
        ts: Option<Timestamp>,
    ) {
        let Some(usage) = usage else { return };
        let tokens = usage.tokens();
        if tokens.is_zero() {
            return;
        }
        let Some(ts) = ts else {
            return self.warn(line, format!("{} entry has no valid timestamp", entry.kind));
        };
        let Some(header) = self.state.session.as_ref() else {
            return;
        };
        if header.parent_session.is_some() && header.timestamp.is_some_and(|h| ts <= h) {
            return;
        }
        let session_ext_id = header.id.clone();
        let project_path = header.cwd.clone();
        let Some(id) = entry.id.as_deref() else {
            return self.warn(line, format!("{} entry has no `id`", entry.kind));
        };

        self.state.last_ts = Some(self.state.last_ts.map_or(ts, |t| t.max(ts)));
        self.touched = true;
        self.batch.events.push(UsageEvent {
            harness: HarnessId::OH_MY_PI,
            dedup_key: format!("{id}:{}", ts.as_millisecond()),
            session_ext_id,
            ts,
            provider: provider.unwrap_or(UNKNOWN).to_owned(),
            model: model.unwrap_or(UNKNOWN).to_owned(),
            input_tokens: tokens.input,
            output_tokens: tokens.output,
            cache_write_5m_tokens: tokens.cache_write_5m,
            cache_write_1h_tokens: tokens.cache_write_1h,
            cache_read_tokens: tokens.cache_read,
            reasoning_tokens: tokens.reasoning,
            reported_cost: usage
                .cost
                .as_ref()
                .and_then(|c| c.total)
                .and_then(cost_decimal),
            project_path,
            git_branch: None,
            raw: raw.and_then(|r| serde_json::value::to_raw_value(r).ok()),
        });
    }

    fn finish(mut self, file: FileCursor) -> Result<ReadBatch> {
        if self.touched
            && let Some(h) = &self.state.session
        {
            let mut s = SessionUpsert::new(HarnessId::OH_MY_PI, h.id.clone());
            s.project_path = h.cwd.clone();
            s.title = self.state.title.clone();
            s.started_at = h.timestamp;
            s.ended_at = self.state.last_ts.or(h.timestamp);
            match owner_session(&self.src.path) {
                Some(owner) => s.parent_ext_id = Some(owner).filter(|p| *p != h.id),
                None => {
                    s.resumed_from_ext_id = h
                        .parent_session
                        .as_deref()
                        .and_then(parent_ext_id)
                        .filter(|p| *p != h.id)
                }
            }
            self.batch.sessions.push(s);
        }
        self.state.file = file;
        self.batch.next_cursor = Cursor::from_state(&self.state)?;
        Ok(self.batch)
    }
}

fn owner_session(path: &Path) -> Option<String> {
    let dir = path.parent()?;
    if let Some(id) = dir.file_name()?.to_str().and_then(session_file_id) {
        return Some(id.to_owned());
    }
    let mut owner = dir.as_os_str().to_owned();
    owner.push(".jsonl");
    header_id(Path::new(&owner))
}

fn session_file_id(stem: &str) -> Option<&str> {
    let (ts, id) = stem.split_once('_')?;
    let ts_like = ts.len() == 24 && ts.as_bytes()[10] == b'T' && ts.ends_with('Z');
    (ts_like && !id.is_empty()).then_some(id)
}

fn header_id(path: &Path) -> Option<String> {
    let reader = BufReader::new(File::open(path).ok()?);
    for line in reader.lines().take(2) {
        let value: Value = serde_json::from_str(&line.ok()?).ok()?;
        if value.get("type").and_then(Value::as_str) == Some("session") {
            return value
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
        }
    }
    None
}

fn parent_ext_id(parent: &str) -> Option<String> {
    if !parent.ends_with(".jsonl") {
        return (!parent.is_empty()).then(|| parent.to_owned());
    }
    let stem = Path::new(parent).file_stem()?.to_str()?;
    session_file_id(stem).map(str::to_owned)
}

fn cost_decimal(cost: f64) -> Option<Decimal> {
    if !cost.is_finite() || cost <= 0.0 {
        return None;
    }
    cost.to_string().parse().ok()
}

fn warning(src: &SourceRef, message: impl Into<String>) -> ParseWarning {
    ParseWarning::new(HarnessId::OH_MY_PI, src, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_roots_cover_profiles_and_xdg() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let xdg = dir.path().join("xdg");
        std::fs::create_dir_all(home.join(".omp/profiles/work")).unwrap();
        std::fs::create_dir_all(xdg.join("omp/profiles/play")).unwrap();
        assert_eq!(
            default_roots_from(Some(home.clone()), Some(xdg.clone().into())),
            [
                home.join(".omp/agent/sessions"),
                home.join(".omp/profiles/work/agent/sessions"),
                xdg.join("omp/sessions"),
                xdg.join("omp/profiles/play/sessions"),
            ]
        );
        assert!(default_roots_from(None, Some("".into())).is_empty());
    }

    #[test]
    fn parent_id_comes_from_a_file_name_or_an_id() {
        assert_eq!(
            parent_ext_id("/x/-projects-p/2026-11-20T10-00-00-000Z_0b8f.jsonl").as_deref(),
            Some("0b8f")
        );
        assert_eq!(parent_ext_id("0b8f").as_deref(), Some("0b8f"));
        assert_eq!(parent_ext_id("/x/plain.jsonl"), None);
    }
}
