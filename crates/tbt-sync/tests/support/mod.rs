use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use rustls::crypto::aws_lc_rs;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::sign::{CertifiedKey, SingleCertAndKey};
use rustls::{ServerConfig, ServerConnection, StreamOwned, SupportedProtocolVersion};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tbt_core::{
    HarnessId, MessageRecord, MessageRole, Micros, ModelPrice, PriceId, PriceSource, PricedEvent,
    PrivacyLevel, SessionUpsert, Timestamp, UsageEvent,
};
use tbt_store::Store;
use tbt_store::paths::db_path;
use tbt_sync::{SyncOutcome, connect, sync};
use tempfile::TempDir;

const MAX_PAGE_BYTES: usize = 16 << 20;
pub const CC: HarnessId = HarnessId::CLAUDE_CODE;
pub const PASSWORD: &str = "correct horse";
pub const PREVIEW: PrivacyLevel = PrivacyLevel::TruncatedPreview;
pub const METADATA: PrivacyLevel = PrivacyLevel::MetadataOnly;

pub fn ts(s: &str) -> Timestamp {
    s.parse().unwrap()
}

pub struct Request {
    pub path: String,
    pub query: HashMap<String, String>,
    pub token: Option<String>,
    pub body: Value,
}

impl Request {
    pub fn records(&self) -> usize {
        ["sessions", "usage", "events", "messages"]
            .into_iter()
            .filter_map(|list| self.body[list].as_array())
            .map(Vec::len)
            .sum()
    }
}

pub enum Reply {
    Json(u16, Value),
    Raw(u16, &'static str, String),
    Drop,
    HandleThenDrop,
}

pub fn error(status: u16, code: &str) -> Reply {
    let body = json!({"error": {"code": code, "message": format!("{code} happened")}});
    Reply::Json(status, body)
}

type Hook = Box<dyn FnMut(&Request) -> Option<Reply> + Send>;

pub struct Record {
    pub seq: i64,
    pub id: [String; 4],
    pub data: Value,
}

#[derive(Default)]
pub struct State {
    pub server_id: String,
    pub records: Vec<Record>,
    pub seq: i64,
    pub tokens: Vec<String>,
    pub protocol: u32,
    pub setup_required: bool,
    pub log: Vec<Request>,
    hook: Option<Hook>,
    tls: Option<Arc<ServerConfig>>,
}

impl State {
    fn add(&mut self, id: [String; 4], data: Value) {
        self.seq += 1;
        self.records.push(Record {
            seq: self.seq,
            id,
            data,
        });
    }

    pub fn add_raw(&mut self, kind: &str, key: &str, data: Value) {
        self.add([kind.into(), "raw".into(), "".into(), key.into()], data);
    }

    pub fn of(&self, kind: &str) -> Vec<&Value> {
        self.records
            .iter()
            .filter(|r| r.id[0] == kind)
            .map(|r| &r.data)
            .collect()
    }

    fn push_usage(&mut self, usage: Value) -> Option<u64> {
        let valid = |v: &Value| v.as_str().is_some_and(|v| (1..=1024).contains(&v.len()));
        let events = usage["events"].as_array().unwrap();
        let of_record = |e: &Value| {
            e["harness"] == usage["harness"]
                && e["session_ext_id"] == usage["session_ext_id"]
                && valid(&e["dedup_key"])
        };
        if !valid(&usage["harness"])
            || !valid(&usage["session_ext_id"])
            || events.is_empty()
            || !events.iter().all(of_record)
        {
            return None;
        }
        let size = |usage: &Value| {
            let events = usage["events"].as_array().unwrap();
            let tokens = [
                "input_tokens",
                "output_tokens",
                "cache_write_5m_tokens",
                "cache_write_1h_tokens",
                "cache_read_tokens",
            ];
            let total: u64 = events
                .iter()
                .flat_map(|e| tokens.map(|field| e[field].as_u64().unwrap()))
                .sum();
            (total, events.len())
        };
        let id = [
            "usage",
            usage["harness"].as_str().unwrap(),
            "",
            usage["session_ext_id"].as_str().unwrap(),
        ]
        .map(str::to_owned);
        match self.records.iter().position(|r| r.id == id) {
            Some(at) if size(&usage) <= size(&self.records[at].data) => return Some(0),
            Some(at) => drop(self.records.remove(at)),
            None => self.records.retain(|r| {
                r.id[0] != "event"
                    || r.data["harness"] != usage["harness"]
                    || r.data["session_ext_id"] != usage["session_ext_id"]
            }),
        }
        let stored = events.len() as u64;
        self.add(id, usage);
        Some(stored)
    }

    pub fn push(&mut self, body: &Value) -> Reply {
        let list = |name: &str| body[name].as_array().cloned().unwrap_or_default();
        let text = |v: &Value, field: &str| v[field].as_str().unwrap().to_owned();
        let kinds: [(&str, &str, &str, &str); 3] = [
            ("sessions", "session", "", "ext_id"),
            ("events", "event", "", "dedup_key"),
            ("messages", "message", "session_ext_id", "key"),
        ];
        let mut done = [0; 3];
        for usage in list("usage") {
            match self.push_usage(usage) {
                Some(events) => done[1] += events,
                None => return error(422, "invalid"),
            }
        }
        for (i, (name, kind, parent, key)) in kinds.into_iter().enumerate() {
            for data in list(name) {
                let parent = match parent {
                    "" => String::new(),
                    field => text(&data, field),
                };
                let id = [
                    kind.to_owned(),
                    text(&data, "harness"),
                    parent,
                    text(&data, key),
                ];
                if id[1].is_empty() || id[3].is_empty() || id.iter().any(|v| v.len() > 1024) {
                    return error(422, "invalid");
                }
                let replaced = |r: &Record| {
                    r.id[0] == "usage"
                        && r.id[1] == id[1]
                        && r.id[3] == data["session_ext_id"].as_str().unwrap_or_default()
                };
                if kind == "event" && self.records.iter().any(replaced) {
                    continue;
                }
                let old = self.records.iter().position(|r| r.id == id);
                match old {
                    Some(at) if kind == "session" => {
                        let merged = merge(&self.records[at].data, &data);
                        if merged == self.records[at].data {
                            continue;
                        }
                        self.records.remove(at);
                        self.add(id, merged);
                    }
                    Some(_) => continue,
                    None => self.add(id, data),
                }
                done[i] += 1;
            }
        }
        Reply::Json(
            200,
            json!({"sessions": done[0], "events": done[1], "messages": done[2]}),
        )
    }

    fn handle(&mut self, r: &Request) -> Reply {
        let route = r.path.strip_prefix("/api/v1").unwrap_or("");
        let known = r.token.as_ref().is_some_and(|t| self.tokens.contains(t));
        match route {
            "/info" => Reply::Json(
                200,
                json!({"protocol": self.protocol, "version": "0.1.0",
                       "setup_required": self.setup_required}),
            ),
            "/login" if r.body["password"] != PASSWORD => error(401, "bad_credentials"),
            "/login" => {
                let token = format!("tbts_{}", r.body["device"].as_str().unwrap());
                self.tokens.push(token.clone());
                Reply::Json(200, json!({"token": token}))
            }
            _ if !known => error(401, "unauthorized"),
            "/logout" => {
                self.tokens.retain(|t| Some(t) != r.token.as_ref());
                Reply::Raw(204, "", String::new())
            }
            "/push" => self.push(&r.body),
            "/changes" => {
                let since: i64 = r.query["since"].parse().unwrap();
                let limit: usize = r.query["limit"].parse().unwrap();
                if since > self.seq {
                    return error(409, "cursor_ahead");
                }
                let newer: Vec<&Record> = self.records.iter().filter(|r| r.seq > since).collect();
                let mut bytes = 0;
                let fitting = newer.iter().take(limit).take_while(|r| {
                    bytes += r.data.to_string().len();
                    bytes <= MAX_PAGE_BYTES
                });
                let fitting = fitting.count().max(1).min(newer.len());
                let page = &newer[..fitting];
                let records: Vec<Value> = page
                    .iter()
                    .map(|r| json!({"seq": r.seq, "kind": r.id[0], "device": "d", "data": r.data}))
                    .collect();
                Reply::Json(
                    200,
                    json!({"server_id": self.server_id, "records": records,
                           "next": page.last().map_or(since, |r| r.seq),
                           "has_more": newer.len() > fitting}),
                )
            }
            _ => error(404, "not_found"),
        }
    }
}

fn merge(old: &Value, new: &Value) -> Value {
    let mut out = old.clone();
    for (field, value) in new.as_object().unwrap() {
        let old = &old[field];
        let keep = match field.as_str() {
            _ if value.is_null() => true,
            "started_at" if !old.is_null() => time(old) <= time(value),
            "ended_at" if !old.is_null() => time(old) >= time(value),
            _ => false,
        };
        if !keep {
            out[field] = value.clone();
        }
    }
    out
}

fn time(v: &Value) -> Timestamp {
    ts(v.as_str().unwrap())
}

pub struct Certificate {
    der: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    pub fingerprint: String,
}

impl Certificate {
    pub fn expired() -> Certificate {
        let mut params = rcgen::CertificateParams::new(["other.test".to_owned()]).unwrap();
        params.not_before = rcgen::date_time_ymd(2000, 1, 1);
        params.not_after = rcgen::date_time_ymd(2001, 1, 1);
        let key = rcgen::KeyPair::generate().unwrap();
        let der = params.self_signed(&key).unwrap().der().clone();
        let pairs: Vec<_> = Sha256::digest(&der)
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect();
        Certificate {
            der,
            key: key.serialize_der().try_into().unwrap(),
            fingerprint: pairs.join(":"),
        }
    }

    pub fn with_key_of(mut self, other: Certificate) -> Certificate {
        self.key = other.key;
        self
    }
}

pub struct Server {
    pub url: String,
    state: Arc<Mutex<State>>,
}

impl Server {
    pub fn start() -> Server {
        Server::listen("http", "127.0.0.1")
    }

    pub fn start_tls(host: &str, certificate: &Certificate) -> Server {
        let server = Server::listen("https", host);
        server.use_certificate(certificate, rustls::ALL_VERSIONS);
        server
    }

    pub fn use_certificate(
        &self,
        certificate: &Certificate,
        versions: &[&'static SupportedProtocolVersion],
    ) {
        let provider = aws_lc_rs::default_provider();
        let key = provider
            .key_provider
            .load_private_key(certificate.key.clone_key())
            .unwrap();
        let certified = CertifiedKey::new(vec![certificate.der.clone()], key);
        let config = ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(versions)
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(SingleCertAndKey::from(certified)));
        self.with(|s| s.tls = Some(Arc::new(config)));
    }

    fn listen(scheme: &str, host: &str) -> Server {
        let listener = TcpListener::bind(format!("{host}:0")).unwrap();
        let url = format!("{scheme}://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State {
            server_id: "one".into(),
            protocol: 2,
            ..State::default()
        }));
        let shared = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                let tls = shared.lock().unwrap().tls.clone();
                let _ = match tls {
                    Some(tls) => {
                        let conn = ServerConnection::new(tls).unwrap();
                        answer(StreamOwned::new(conn, stream), &shared)
                    }
                    None => answer(stream, &shared),
                };
            }
        });
        Server { url, state }
    }

    pub fn with<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        f(&mut self.state.lock().unwrap())
    }

    pub fn hook(&self, f: impl FnMut(&Request) -> Option<Reply> + Send + 'static) {
        self.with(|s| s.hook = Some(Box::new(f)));
    }

    pub fn unhook(&self) {
        self.with(|s| s.hook = None);
    }

    pub fn once(&self, path: &'static str, reply: Reply) {
        let mut reply = Some(reply);
        self.hook(move |r| match r.path.ends_with(path) {
            true => reply.take(),
            false => None,
        });
    }

    pub fn clear_log(&self) {
        self.with(|s| s.log.clear());
    }

    pub fn sent(&self, path: &str) -> usize {
        self.with(|s| s.log.iter().filter(|r| r.path.ends_with(path)).count())
    }

    pub fn pc(&self, name: &str) -> Pc {
        let pc = Pc::new();
        connect(pc.data(), &self.url, "me", PASSWORD, name, None).unwrap();
        pc
    }
}

fn answer(stream: impl Read + Write, state: &Mutex<State>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let target = line.split(' ').nth(1).unwrap_or("/").to_owned();
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let Some((name, value)) = line.trim().split_once(": ") else {
            break;
        };
        headers.insert(name.to_lowercase(), value.to_owned());
    }
    let length = headers
        .get("content-length")
        .map_or(0, |v| v.parse().unwrap());
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    if headers.get("content-encoding").is_some_and(|v| v == "gzip") {
        let mut plain = Vec::new();
        flate2::read::GzDecoder::new(&body[..]).read_to_end(&mut plain)?;
        body = plain;
    }
    if !body.is_empty() {
        assert_eq!(headers["content-type"], "application/json");
    }
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let request = Request {
        path: path.to_owned(),
        query: query
            .split('&')
            .filter_map(|p| p.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect(),
        token: headers
            .get("authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::to_owned),
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
    };
    let reply = {
        let mut state = state.lock().unwrap();
        let hooked = state.hook.as_mut().and_then(|hook| hook(&request));
        let reply = match hooked {
            Some(Reply::HandleThenDrop) => {
                state.handle(&request);
                Reply::Drop
            }
            Some(reply) => reply,
            None => state.handle(&request),
        };
        state.log.push(request);
        reply
    };
    let (status, header, body) = match reply {
        Reply::Json(status, body) => (status, "Content-Type: application/json", body.to_string()),
        Reply::Raw(status, header, body) => (status, header, body),
        Reply::Drop | Reply::HandleThenDrop => return Ok(()),
    };
    let header = match header {
        "" => String::new(),
        header => format!("{header}\r\n"),
    };
    write!(
        reader.get_mut(),
        "HTTP/1.1 {status} X\r\n{header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

pub struct Pc {
    dir: TempDir,
}

impl Pc {
    pub fn new() -> Pc {
        let pc = Pc {
            dir: tempfile::tempdir().unwrap(),
        };
        pc.store().insert_price(&price()).unwrap();
        pc
    }

    pub fn data(&self) -> &Path {
        self.dir.path()
    }

    pub fn store(&self) -> Store {
        Store::open(&db_path(self.data())).unwrap()
    }

    pub fn delete_database(&self) {
        for suffix in ["", "-wal", "-shm"] {
            let mut path = db_path(self.data()).into_os_string();
            path.push(suffix);
            match std::fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => panic!("{e}"),
                _ => {}
            }
        }
        self.store().insert_price(&price()).unwrap();
    }

    pub fn sync(&self, privacy: PrivacyLevel) -> SyncOutcome {
        sync(self.data(), privacy, false, &AtomicBool::new(false))
    }

    pub fn sync_full(&self, privacy: PrivacyLevel) -> SyncOutcome {
        sync(self.data(), privacy, true, &AtomicBool::new(false))
    }

    pub fn sync_ok(&self, privacy: PrivacyLevel) -> SyncOutcome {
        let out = self.sync(privacy);
        assert_eq!(out.error, None);
        out
    }

    pub fn read(
        &self,
        harness: &HarnessId,
        sessions: &[SessionUpsert],
        events: &[UsageEvent],
        messages: &[MessageRecord],
    ) {
        let mut store = self.store();
        let mut tx = store
            .begin_source_tx(harness, &PathBuf::from("/log"))
            .unwrap();
        for s in sessions {
            let project = tx.upsert_project(s.project_path.as_deref()).unwrap();
            let id = tx.upsert_session(s, project).unwrap();
            if let Some(parent) = &s.parent_ext_id {
                let parent = SessionUpsert::new(harness.clone(), parent.as_str());
                let parent = tx.upsert_session(&parent, project).unwrap();
                tx.set_parent_session(id, parent).unwrap();
            }
        }
        let priced: Vec<_> = events
            .iter()
            .map(|e| PricedEvent {
                event: e.clone(),
                cost: Micros(1),
                price_id: Some(PriceId(1)),
            })
            .collect();
        tx.insert_events(&priced).unwrap();
        tx.insert_messages(messages).unwrap();
        tx.commit().unwrap();
    }

    pub fn column(&self, sql: &str) -> Vec<String> {
        let conn = rusqlite::Connection::open(db_path(self.data())).unwrap();
        let mut stmt = conn.prepare(sql).unwrap();
        stmt.query_map([], |r| {
            Ok(match r.get(0)? {
                rusqlite::types::Value::Null => "NULL".to_owned(),
                rusqlite::types::Value::Integer(i) => i.to_string(),
                rusqlite::types::Value::Text(t) => t,
                other => format!("{other:?}"),
            })
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    pub fn events(&self) -> Vec<String> {
        self.column("SELECT dedup_key FROM usage_event ORDER BY dedup_key")
    }

    pub fn messages(&self) -> Vec<String> {
        self.column("SELECT key FROM message ORDER BY key")
    }

    pub fn title(&self, ext_id: &str) -> String {
        self.column(&format!(
            "SELECT title FROM session WHERE ext_id = '{ext_id}'"
        ))
        .remove(0)
    }
}

fn price() -> ModelPrice {
    ModelPrice {
        id: None,
        provider: "anthropic".into(),
        model_pattern: "claude-sonnet-4-5".into(),
        effective_from: ts("2025-01-01T00:00:00Z"),
        effective_to: None,
        input_per_mtok: "3".parse().unwrap(),
        output_per_mtok: "15".parse().unwrap(),
        cache_write_5m_per_mtok: None,
        cache_write_1h_per_mtok: None,
        cache_read_per_mtok: None,
        long_context: None,
        source: PriceSource::Bundled,
    }
}

pub fn event(harness: &HarnessId, key: &str, session: &str) -> UsageEvent {
    UsageEvent {
        harness: harness.clone(),
        dedup_key: key.into(),
        session_ext_id: session.into(),
        ts: ts("2026-01-01T10:00:00Z"),
        provider: "anthropic".into(),
        model: "claude-sonnet-4-5".into(),
        input_tokens: 100,
        output_tokens: 50,
        cache_write_5m_tokens: 0,
        cache_write_1h_tokens: 0,
        cache_read_tokens: 0,
        reasoning_tokens: 0,
        reported_cost: Some("0.0123".parse().unwrap()),
        project_path: Some("/nonexistent/p".into()),
        git_branch: None,
        raw: Some(tbt_core::RawValue::from_string("{\"private\":1}".into()).unwrap()),
    }
}

pub fn turn(harness: &HarnessId, session: &str, at: &str, tokens: u64) -> UsageEvent {
    UsageEvent {
        ts: ts(&format!("2026-01-01T{at}:00Z")),
        model: session.into(),
        input_tokens: tokens,
        output_tokens: 0,
        ..event(harness, &format!("{session}:{at}:{tokens}"), session)
    }
}

pub fn events(prefix: &str, n: usize, session: &str) -> Vec<UsageEvent> {
    (0..n)
        .map(|i| event(&CC, &format!("{prefix}{i:05}"), session))
        .collect()
}

pub fn message(key: &str, session: &str, event: &str) -> MessageRecord {
    MessageRecord {
        session_ext_id: session.into(),
        key: key.into(),
        ts: ts("2026-01-01T10:00:00Z"),
        role: MessageRole::User,
        kind: None,
        tool_name: None,
        preview: Some("private text".into()),
        event_dedup_key: Some(event.into()),
    }
}

pub fn session(harness: &HarnessId, ext_id: &str, title: &str) -> SessionUpsert {
    SessionUpsert {
        title: Some(title.into()),
        project_path: Some("/nonexistent/p".into()),
        started_at: Some(ts("2026-01-01T09:00:00Z")),
        ended_at: Some(ts("2026-01-01T11:00:00Z")),
        ..SessionUpsert::new(harness.clone(), ext_id)
    }
}

pub fn wire(record: &impl serde::Serialize, changes: &[(&str, Value)]) -> Value {
    let mut value = serde_json::to_value(record).unwrap();
    let changes: BTreeMap<_, _> = changes.iter().cloned().collect();
    for (field, change) in changes {
        value[field] = change;
    }
    value
}
