use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tbt_core::{
    Decimal, EventId, HarnessId, MessageRecord, PrivacyLevel, RawValue, SessionUpsert, Timestamp,
    UsageEvent,
};
use tbt_store::{OutgoingMessage, OutgoingSession, OutgoingUsage, Store, StoreError};

const MAX_ID_BYTES: usize = 1024;
const MAX_TOKENS: u64 = 10_000_000_000;
const MAX_REPORTED_USD: i64 = 1_000_000;
const YEAR_2100: i64 = 4_102_444_800;

pub(crate) struct Sender {
    pub machine_id: String,
    pub privacy: PrivacyLevel,
}

impl Sender {
    fn prefix(&self) -> String {
        format!("{}/", self.machine_id)
    }

    fn id(&self, harness: &HarnessId, id: &str) -> String {
        match *harness == HarnessId::GOOSE {
            true => self.prefix() + id,
            false => id.to_owned(),
        }
    }

    fn event_key(&self, harness: &HarnessId, key: &str) -> String {
        match *harness == HarnessId::HERMES_AGENT {
            true => Sha256::digest(key)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
            false => self.id(harness, key),
        }
    }

    fn link(&self, harness: &HarnessId, id: Option<&str>) -> Option<String> {
        id.map(|id| self.id(harness, id)).filter(|id| valid_id(id))
    }

    fn event(&self, e: &UsageEvent) -> Option<UsageEvent> {
        let wire = UsageEvent {
            dedup_key: self.event_key(&e.harness, &e.dedup_key),
            session_ext_id: self.id(&e.harness, &e.session_ext_id),
            raw: None,
            ..e.clone()
        };
        let named = !e.dedup_key.is_empty() && !e.session_ext_id.is_empty();
        let valid = [e.harness.as_str(), &wire.dedup_key, &wire.session_ext_id]
            .into_iter()
            .all(valid_id);
        (named && valid).then_some(wire)
    }

    fn sent_by_this_pc(&self, harness: &HarnessId, ids: &[&str]) -> bool {
        let prefix = self.prefix();
        *harness == HarnessId::GOOSE && ids.iter().any(|id| id.starts_with(&prefix))
    }
}

fn valid_id(id: &str) -> bool {
    (1..=MAX_ID_BYTES).contains(&id.len())
}

#[derive(Serialize)]
pub(crate) struct WireSession {
    harness: HarnessId,
    ext_id: String,
    project_path: Option<String>,
    title: Option<String>,
    git_branch: Option<String>,
    harness_version: Option<String>,
    started_at: Option<Timestamp>,
    ended_at: Option<Timestamp>,
    parent_ext_id: Option<String>,
    resumed_from_ext_id: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct WireMessage {
    harness: HarnessId,
    #[serde(flatten)]
    message: MessageRecord,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct WireUsage {
    pub harness: HarnessId,
    pub session_ext_id: String,
    pub events: Vec<UsageEvent>,
}

pub(crate) trait Outgoing: Sized {
    const LIST: &'static str;
    type Wire: Serialize;

    fn wire(&self, sender: &Sender) -> Option<Self::Wire>;
    fn mark(store: &mut Store, sent: &[Self]) -> Result<(), StoreError>;
}

impl Outgoing for OutgoingSession {
    const LIST: &'static str = "sessions";
    type Wire = WireSession;

    fn wire(&self, sender: &Sender) -> Option<WireSession> {
        let s = &self.session;
        let ext_id = sender.id(&s.harness, &s.ext_id);
        if s.ext_id.is_empty() || !valid_id(s.harness.as_str()) || !valid_id(&ext_id) {
            return None;
        }
        Some(WireSession {
            ext_id,
            project_path: s.project_path.clone(),
            title: s
                .title
                .clone()
                .filter(|_| sender.privacy == PrivacyLevel::TruncatedPreview),
            git_branch: s.git_branch.clone(),
            harness_version: s.harness_version.clone(),
            started_at: s.started_at,
            ended_at: s.ended_at,
            parent_ext_id: sender.link(&s.harness, s.parent_ext_id.as_deref()),
            resumed_from_ext_id: sender.link(&s.harness, s.resumed_from_ext_id.as_deref()),
            harness: s.harness.clone(),
        })
    }

    fn mark(store: &mut Store, sent: &[Self]) -> Result<(), StoreError> {
        store.mark_sessions_pushed(sent)
    }
}

impl Outgoing for (EventId, UsageEvent) {
    const LIST: &'static str = "events";
    type Wire = UsageEvent;

    fn wire(&self, sender: &Sender) -> Option<UsageEvent> {
        sender.event(&self.1)
    }

    fn mark(store: &mut Store, sent: &[Self]) -> Result<(), StoreError> {
        match sent.last() {
            Some((id, _)) => store.mark_events_pushed(id.0),
            None => Ok(()),
        }
    }
}

impl Outgoing for OutgoingUsage {
    const LIST: &'static str = "usage";
    type Wire = WireUsage;

    fn wire(&self, sender: &Sender) -> Option<WireUsage> {
        Some(WireUsage {
            harness: self.harness.clone(),
            session_ext_id: sender.id(&self.harness, &self.session_ext_id),
            events: self
                .events
                .iter()
                .map(|e| sender.event(e))
                .collect::<Option<_>>()?,
        })
    }

    fn mark(_: &mut Store, _: &[Self]) -> Result<(), StoreError> {
        Ok(())
    }
}

impl Outgoing for OutgoingMessage {
    const LIST: &'static str = "messages";
    type Wire = WireMessage;

    fn wire(&self, sender: &Sender) -> Option<WireMessage> {
        let named = !self.message.session_ext_id.is_empty();
        let mut message = sender.privacy.apply(vec![self.message.clone()]).pop()?;
        message.session_ext_id = sender.id(&self.harness, &message.session_ext_id);
        message.event_dedup_key = message
            .event_dedup_key
            .map(|key| sender.event_key(&self.harness, &key))
            .filter(|key| valid_id(key));
        let valid = [self.harness.as_str(), &message.session_ext_id, &message.key]
            .into_iter()
            .all(valid_id);
        (named && valid).then(|| WireMessage {
            harness: self.harness.clone(),
            message,
        })
    }

    fn mark(store: &mut Store, sent: &[Self]) -> Result<(), StoreError> {
        match sent.last() {
            Some(m) => store.mark_messages_pushed(m.id),
            None => Ok(()),
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct Page {
    pub server_id: String,
    pub records: Vec<Box<RawValue>>,
    pub next: i64,
    pub has_more: bool,
}

#[derive(Deserialize)]
struct Record<'a> {
    kind: String,
    #[serde(borrow)]
    data: &'a RawValue,
}

#[derive(Default)]
pub(crate) struct Incoming {
    pub sessions: Vec<SessionUpsert>,
    pub events: Vec<UsageEvent>,
    pub usage: Vec<WireUsage>,
    pub messages: Vec<(HarnessId, Vec<MessageRecord>)>,
    pub skipped: u64,
}

impl Incoming {
    pub fn read(page: &Page, sender: &Sender) -> Incoming {
        let mut incoming = Incoming::default();
        for (i, record) in page.records.iter().enumerate() {
            if incoming.add(record, sender).is_none() {
                incoming.skipped += 1;
                tracing::warn!(
                    "skipped an unreadable record from the sync server ({i} of the page up to {})",
                    page.next
                );
            }
        }
        incoming
    }

    fn add(&mut self, record: &RawValue, sender: &Sender) -> Option<()> {
        let Record { kind, data } = serde_json::from_str(record.get()).ok()?;
        match kind.as_str() {
            "session" => self.add_session(serde_json::from_str(data.get()).ok()?, sender),
            "event" => self.add_event(serde_json::from_str(data.get()).ok()?, sender),
            "usage" => self.add_usage(serde_json::from_str(data.get()).ok()?, sender),
            "message" => self.add_message(serde_json::from_str(data.get()).ok()?, sender),
            _ => None,
        }
    }

    fn add_session(&mut self, mut s: SessionUpsert, sender: &Sender) -> Option<()> {
        let times = [s.started_at, s.ended_at];
        if ![s.harness.as_str(), &s.ext_id].into_iter().all(valid_id)
            || !times.into_iter().flatten().all(valid_time)
        {
            return None;
        }
        if !sender.sent_by_this_pc(&s.harness, &[&s.ext_id]) {
            s.parent_ext_id = s.parent_ext_id.filter(|id| valid_id(id));
            s.resumed_from_ext_id = s.resumed_from_ext_id.filter(|id| valid_id(id));
            s.baseline_hint = None;
            self.sessions.push(s);
        }
        Some(())
    }

    fn add_event(&mut self, mut e: UsageEvent, sender: &Sender) -> Option<()> {
        if !valid_event(&e) {
            return None;
        }
        if !sender.sent_by_this_pc(&e.harness, &[&e.dedup_key, &e.session_ext_id]) {
            e.raw = None;
            self.events.push(e);
        }
        Some(())
    }

    fn add_usage(&mut self, mut u: WireUsage, sender: &Sender) -> Option<()> {
        let valid = |e: &UsageEvent| {
            e.harness == u.harness && e.session_ext_id == u.session_ext_id && valid_event(e)
        };
        if u.events.is_empty() || !u.events.iter().all(valid) {
            return None;
        }
        if !sender.sent_by_this_pc(&u.harness, &[&u.session_ext_id]) {
            for e in &mut u.events {
                e.raw = None;
            }
            self.usage.push(u);
        }
        Some(())
    }

    fn add_message(&mut self, m: WireMessage, sender: &Sender) -> Option<()> {
        let WireMessage { harness, message } = m;
        let ids = [harness.as_str(), &message.session_ext_id, &message.key];
        if !ids.into_iter().all(valid_id) || !valid_time(message.ts) {
            return None;
        }
        if sender.sent_by_this_pc(&harness, &[&message.session_ext_id]) {
            return Some(());
        }
        let kept = sender.privacy.apply(vec![message]);
        if kept.is_empty() {
            return Some(());
        }
        match self.messages.iter_mut().find(|(h, _)| *h == harness) {
            Some((_, list)) => list.extend(kept),
            None => self.messages.push((harness, kept)),
        }
        Some(())
    }
}

fn valid_event(e: &UsageEvent) -> bool {
    [e.harness.as_str(), &e.dedup_key, &e.session_ext_id]
        .into_iter()
        .all(valid_id)
        && valid_time(e.ts)
        && valid_tokens(e)
        && e.reported_cost.is_none_or(valid_cost)
}

fn valid_time(ts: Timestamp) -> bool {
    (0..YEAR_2100).contains(&ts.as_second())
}

fn valid_tokens(e: &UsageEvent) -> bool {
    [
        e.input_tokens,
        e.output_tokens,
        e.cache_write_5m_tokens,
        e.cache_write_1h_tokens,
        e.cache_read_tokens,
        e.reasoning_tokens,
    ]
    .into_iter()
    .all(|n| n <= MAX_TOKENS)
}

fn valid_cost(usd: Decimal) -> bool {
    usd >= Decimal::ZERO && usd <= Decimal::from(MAX_REPORTED_USD)
}
