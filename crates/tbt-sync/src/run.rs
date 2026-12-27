use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use tbt_collector::{CollectorLock, LockAttempt};
use tbt_core::{ModelPrice, PrivacyLevel, Timestamp, UsageEvent};
use tbt_pricing::PriceCatalog;
use tbt_store::Store;
use tbt_store::paths::db_path;

use crate::account::{self, Account};
use crate::client::Client;
use crate::error::SyncError;
use crate::wire::{Incoming, Outgoing, Page, Sender};

const PUSH_BATCH: usize = 2000;
const PULL_PAGE: usize = 1000;
const MAX_RESETS: u32 = 2;
const MAX_REFUSED: u32 = 20;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub sessions: u64,
    pub events: u64,
    pub messages: u64,
}

impl Counts {
    fn add(&mut self, sessions: u64, events: u64, messages: u64) {
        self.sessions = self.sessions.saturating_add(sessions);
        self.events = self.events.saturating_add(events);
        self.messages = self.messages.saturating_add(messages);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOutcome {
    pub finished_at: Timestamp,
    pub pushed: Counts,
    pub pulled: Counts,
    pub skipped: u64,
    pub full: bool,
    pub error: Option<SyncError>,
}

pub fn last_sync(data_dir: &Path) -> Option<Timestamp> {
    Store::open_read_only(&db_path(data_dir))
        .and_then(|store| store.sync_state())
        .ok()?
        .last_sync
}

pub fn sync(
    data_dir: &Path,
    privacy: PrivacyLevel,
    full: bool,
    cancel: &AtomicBool,
) -> SyncOutcome {
    let mut out = SyncOutcome {
        finished_at: Timestamp::UNIX_EPOCH,
        pushed: Counts::default(),
        pulled: Counts::default(),
        skipped: 0,
        full,
        error: None,
    };
    out.error = locked_sync(data_dir, privacy, cancel, &mut out)
        .err()
        .map(|e| match e {
            SyncError::UntrustedCertificate { .. } => SyncError::CertificateChanged,
            e => e,
        });
    out.finished_at = Timestamp::now();
    out
}

fn locked_sync(
    data_dir: &Path,
    privacy: PrivacyLevel,
    cancel: &AtomicBool,
    out: &mut SyncOutcome,
) -> Result<(), SyncError> {
    let _lock = match CollectorLock::try_acquire_sync(data_dir) {
        Ok(LockAttempt::Acquired(lock)) => lock,
        Ok(LockAttempt::Busy) => return Err(SyncError::Busy),
        Err(e) => return Err(SyncError::File(format!("{}: {e}", data_dir.display()))),
    };
    let Some(Account {
        url,
        token: Some(token),
        certificate,
        ..
    }) = Account::load(data_dir)?
    else {
        return Err(SyncError::NotConnected);
    };
    let mut store = Store::open(&db_path(data_dir))?;
    let client = Client::new(&url, &token, certificate.as_deref());
    check_cancel(cancel)?;
    client.compatible_info()?;
    if out.full {
        store.reset_sync(None)?;
    }
    let mut run = Run {
        sender: Sender {
            machine_id: store.sync_state()?.machine_id,
            privacy,
        },
        store,
        client,
        catalog: PriceCatalog::load(Vec::new())?,
        cancel,
        refused: 0,
        out,
    };
    let result = run.exchange();
    if result == Err(SyncError::Unauthorized)
        && let Err(e) = account::remove_token(data_dir, &token)
    {
        tracing::warn!("cannot remove the refused sync login: {e}");
    }
    result?;
    run.store.set_last_sync(Timestamp::now())?;
    Ok(())
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), SyncError> {
    match cancel.load(Ordering::Relaxed) {
        true => Err(SyncError::Cancelled),
        false => Ok(()),
    }
}

enum Pull {
    Done,
    StartOver {
        server_id: Option<String>,
        reason: SyncError,
    },
}

struct Run<'a> {
    store: Store,
    client: Client,
    sender: Sender,
    catalog: PriceCatalog,
    cancel: &'a AtomicBool,
    refused: u32,
    out: &'a mut SyncOutcome,
}

impl Run<'_> {
    fn exchange(&mut self) -> Result<(), SyncError> {
        let mut resets = 0;
        loop {
            self.push()?;
            let Pull::StartOver { server_id, reason } = self.pull()? else {
                return Ok(());
            };
            if resets == MAX_RESETS {
                return Err(reason);
            }
            resets += 1;
            self.store.reset_sync(server_id.as_deref())?;
            self.out.full = true;
        }
    }

    fn titles(&self) -> bool {
        self.sender.privacy == PrivacyLevel::TruncatedPreview
    }

    fn push(&mut self) -> Result<(), SyncError> {
        for batch in self
            .store
            .sessions_to_push(self.titles())?
            .chunks(PUSH_BATCH)
        {
            self.push_batch(batch)?;
        }

        let upto = self.store.sync_bounds()?;
        self.push_usage(upto.event)?;
        loop {
            let after = self.store.sync_state()?.pushed_event;
            let batch = self.store.events_to_push(after, upto.event, PUSH_BATCH)?;
            if batch.is_empty() {
                break;
            }
            self.push_batch(&batch)?;
        }
        self.store.mark_events_pushed(upto.event)?;

        if self.sender.privacy == PrivacyLevel::Off {
            return Ok(());
        }
        loop {
            let after = self.store.sync_state()?.pushed_message;
            let batch = self
                .store
                .messages_to_push(after, upto.message, PUSH_BATCH)?;
            if batch.is_empty() {
                break;
            }
            self.push_batch(&batch)?;
        }
        self.store.mark_messages_pushed(upto.message)?;
        Ok(())
    }

    fn push_usage(&mut self, upto: i64) -> Result<(), SyncError> {
        let after = self.store.sync_state()?.pushed_event;
        let pending = self.store.usage_to_push(after, upto)?;
        let mut rest = &pending[..];
        while !rest.is_empty() {
            let mut events = 0;
            let fitting = rest.iter().take_while(|s| {
                events += s.events;
                events <= PUSH_BATCH as u64
            });
            let (batch, later) = rest.split_at(fitting.count().max(1));
            self.push_batch(&self.store.load_usage(batch)?)?;
            rest = later;
        }
        Ok(())
    }

    fn push_batch<T: Outgoing>(&mut self, batch: &[T]) -> Result<(), SyncError> {
        let mut waiting = vec![batch];
        while let Some(part) = waiting.pop() {
            let records: Vec<T::Wire> = part.iter().filter_map(|r| r.wire(&self.sender)).collect();
            let mut skipped = part.len() - records.len();
            if !records.is_empty() {
                check_cancel(self.cancel)?;
                match self.client.push(T::LIST, &records) {
                    Ok(n) => self.out.pushed.add(n.sessions, n.events, n.messages),
                    Err(SyncError::TooLarge | SyncError::Invalid(_)) if part.len() > 1 => {
                        let (first, second) = part.split_at(part.len() / 2);
                        waiting.extend([second, first]);
                        continue;
                    }
                    Err(e @ (SyncError::TooLarge | SyncError::Invalid(_))) => {
                        if self.refused == MAX_REFUSED {
                            return Err(e);
                        }
                        self.refused += 1;
                        tracing::warn!("the sync server refused one of the {}: {e}", T::LIST);
                        skipped = 1;
                    }
                    Err(e) => return Err(e),
                }
            }
            T::mark(&mut self.store, part)?;
            self.out.skipped += skipped as u64;
        }
        Ok(())
    }

    fn pull(&mut self) -> Result<Pull, SyncError> {
        loop {
            let state = self.store.sync_state()?;
            check_cancel(self.cancel)?;
            let page = match self.client.changes(state.cursor, PULL_PAGE) {
                Ok(page) => page,
                Err(SyncError::CursorAhead) => {
                    return Ok(Pull::StartOver {
                        server_id: None,
                        reason: SyncError::CursorAhead,
                    });
                }
                Err(e) => return Err(e),
            };
            if state
                .server_id
                .as_ref()
                .is_some_and(|s| *s != page.server_id)
            {
                return Ok(Pull::StartOver {
                    server_id: Some(page.server_id),
                    reason: SyncError::ServerReplaced,
                });
            }
            let progress = page.next > state.cursor;
            let stays = page.next == state.cursor && page.records.is_empty() && !page.has_more;
            if !progress && !stays {
                return Err(SyncError::UnexpectedAnswer);
            }
            if progress || state.server_id.is_none() {
                self.store_page(&page)?;
            }
            if !page.has_more {
                return Ok(Pull::Done);
            }
        }
    }

    fn store_page(&mut self, page: &Page) -> Result<(), SyncError> {
        let incoming = Incoming::read(page, &self.sender);
        let titles = self.titles();
        let mut tx = self.store.begin_pull_tx(titles)?;
        let (mut sessions, mut messages) = (0, 0);
        for s in &incoming.sessions {
            sessions += u64::from(!tx.session_is_local(&s.harness, &s.ext_id)?);
            tx.upsert_session(s)?;
        }
        if !incoming.events.is_empty() || !incoming.usage.is_empty() {
            refresh(&mut self.catalog, tx.model_prices()?)?;
        }
        let price = |events: Vec<UsageEvent>| -> Vec<_> {
            events.into_iter().map(|e| self.catalog.apply(e)).collect()
        };
        let mut events = tx.insert_events(&price(incoming.events))?;
        for u in incoming.usage {
            events += tx.replace_usage(&u.harness, &u.session_ext_id, &price(u.events))?;
        }
        for (harness, list) in &incoming.messages {
            messages += tx.insert_messages(harness, list)?;
        }
        tx.commit(&page.server_id, page.next)?;
        self.out
            .pulled
            .add(sessions, events as u64, messages as u64);
        self.out.skipped += incoming.skipped;
        Ok(())
    }
}

fn refresh(catalog: &mut PriceCatalog, prices: Vec<ModelPrice>) -> Result<(), SyncError> {
    if catalog.prices() != prices {
        *catalog = PriceCatalog::load(prices)?;
    }
    Ok(())
}
