use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use gpui::{Context, Entity, Task};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use tbt_collector::CollectorConfig;
use tbt_store::{Store, UnpricedModel};

use crate::app_state::{AppState, AppStateEvent};
use crate::pages::settings::ops::{self, WriteError};
use crate::server_sync::load_config;
use crate::window_state;

pub const CHECK_INTERVAL: Duration = Duration::from_secs(30);
pub const RETRY_AFTER: Duration = Duration::from_secs(60 * 60);
pub const STATE_FILE: &str = "price_updates.json";
const PULL_INTERVAL: SignedDuration = SignedDuration::from_hours(24);
const RECENT_USE: SignedDuration = SignedDuration::from_hours(30 * 24);

pub type Fetch = Arc<dyn Fn() -> anyhow::Result<String> + Send + Sync>;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct State {
    last_full_pull: Option<Timestamp>,
    last_model_check: Option<Timestamp>,
    checked_models: Vec<(String, String)>,
}

fn elapsed(last: Option<Timestamp>, now: Timestamp) -> bool {
    last.is_none_or(|last| now < last || now.duration_since(last) >= PULL_INTERVAL)
}

impl State {
    fn load(path: &Path) -> State {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn full_pull_due(&self, config: &CollectorConfig, now: Timestamp) -> bool {
        config.update_prices_daily && elapsed(self.last_full_pull, now)
    }

    fn model_check_due(&self, missing: &[UnpricedModel], now: Timestamp) -> bool {
        let recheck = elapsed(self.last_model_check, now);
        missing.iter().any(|c| {
            let checked = self
                .checked_models
                .iter()
                .any(|(provider, model)| *provider == c.provider && *model == c.model);
            !checked || (recheck && now.duration_since(c.last_seen) < RECENT_USE)
        })
    }
}

#[derive(Clone, Copy)]
struct Cause {
    daily: bool,
    new_models: bool,
}

impl Cause {
    fn still_wanted(self, config: &CollectorConfig) -> bool {
        (self.daily && config.update_prices_daily)
            || (self.new_models && config.update_prices_for_new_models)
    }
}

struct Download {
    text: Arc<String>,
    cause: Cause,
}

fn with_gated_store<T>(
    gate: &Mutex<()>,
    db: &Path,
    job: impl FnOnce(&mut Store) -> anyhow::Result<T>,
) -> Result<T, WriteError> {
    let _gate = match gate.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => return Err(WriteError::Busy),
    };
    ops::with_writable_store(db, job)
}

fn apply(
    store: &mut Store,
    text: Option<&str>,
    config: &CollectorConfig,
    mut state: State,
) -> anyhow::Result<(State, bool)> {
    let now = Timestamp::now();
    let new_models = config.update_prices_for_new_models;
    let mut changed = false;
    if let Some(text) = text {
        if state.full_pull_due(config, now) {
            changed |= ops::apply_import(store, text, now)?.recompute.rows_written > 0;
            state.last_full_pull = Some(now);
        } else if new_models {
            let missing = ops::load_unpriced(store)?.missing;
            let imported = ops::import_models(store, text, now, &missing)?;
            changed |= imported.recompute.rows_written > 0;
        }
    }
    if new_models {
        let priced = ops::price_from_stored_rows(store)?;
        changed |= priced.rows_written > 0 || priced.events_changed > 0;
    }
    if new_models && text.is_some() {
        state.last_model_check = Some(now);
        state.checked_models = ops::load_unpriced(store)?
            .missing
            .into_iter()
            .map(|m| (m.provider, m.model))
            .collect();
    }
    Ok((state, changed))
}

pub struct PriceUpdates {
    app_state: Entity<AppState>,
    gate: Arc<Mutex<()>>,
    db: Option<PathBuf>,
    config_path: Option<PathBuf>,
    fetch: Fetch,
    state: State,
    held: Option<Download>,
    running: bool,
    retry_at: Option<Instant>,
    error: Option<String>,
    _job: Task<()>,
    _ticker: Task<()>,
}

impl PriceUpdates {
    pub fn new(
        app_state: Entity<AppState>,
        gate: Arc<Mutex<()>>,
        db: Option<PathBuf>,
        config_path: Option<PathBuf>,
        fetch: Fetch,
        cx: &mut Context<Self>,
    ) -> PriceUpdates {
        let state = db
            .as_ref()
            .map(|db| State::load(&db.with_file_name(STATE_FILE)))
            .unwrap_or_default();
        let ticker = match db {
            Some(_) => Self::spawn_ticker(cx),
            None => Task::ready(()),
        };
        PriceUpdates {
            app_state,
            gate,
            db,
            config_path,
            fetch,
            state,
            held: None,
            running: false,
            retry_at: None,
            error: None,
            _job: Task::ready(()),
            _ticker: ticker,
        }
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn check_now(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        self.retry_at = None;
        self.check(cx);
        cx.notify();
    }

    fn spawn_ticker(cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(CHECK_INTERVAL).await;
                if this.update(cx, |s, cx| s.check(cx)).is_err() {
                    return;
                }
            }
        })
    }

    fn check(&mut self, cx: &mut Context<Self>) {
        let Some(db) = self.db.clone().filter(|_| !self.running) else {
            return;
        };
        if self.held.is_some() {
            self.apply_held(cx);
            return;
        }
        let now = cx.background_executor().now();
        if self.retry_at.is_some_and(|at| now < at) {
            return;
        }
        let Ok(config) = load_config(self.config_path.as_deref()) else {
            return;
        };
        if !config.update_prices_for_new_models {
            self.download_if_due(&config, &[], cx);
            return;
        }
        self.running = true;
        self._job = cx.spawn(async move |this, cx| {
            let unpriced = cx
                .background_executor()
                .spawn(async move {
                    if !db.exists() {
                        return Ok(ops::Unpriced::default());
                    }
                    ops::load_unpriced(&Store::open_read_only(&db)?)
                })
                .await;
            this.update(cx, |s, cx| {
                s.running = false;
                let unpriced = match unpriced {
                    Ok(unpriced) => unpriced,
                    Err(_) if s.state.full_pull_due(&config, Timestamp::now()) => {
                        ops::Unpriced::default()
                    }
                    Err(e) => return s.fail(&e, cx),
                };
                if unpriced.has_stored_price() {
                    s.start_apply(None, config, cx);
                } else {
                    s.download_if_due(&config, &unpriced.missing, cx);
                }
            })
            .ok();
        });
    }

    fn download_if_due(
        &mut self,
        config: &CollectorConfig,
        missing: &[UnpricedModel],
        cx: &mut Context<Self>,
    ) {
        let now = Timestamp::now();
        let cause = Cause {
            daily: self.state.full_pull_due(config, now),
            new_models: self.state.model_check_due(missing, now),
        };
        if !cause.daily && !cause.new_models {
            return;
        }
        let fetch = self.fetch.clone();
        self.running = true;
        self._job = cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { fetch() }).await;
            this.update(cx, |s, cx| {
                s.running = false;
                match result {
                    Ok(text) => {
                        s.held = Some(Download {
                            text: Arc::new(text),
                            cause,
                        });
                        s.apply_held(cx);
                    }
                    Err(e) => s.fail(&e, cx),
                }
            })
            .ok();
        });
    }

    fn apply_held(&mut self, cx: &mut Context<Self>) {
        let Ok(config) = load_config(self.config_path.as_deref()) else {
            return;
        };
        let wanted = |d: &Download| d.cause.still_wanted(&config);
        if let Some(download) = self.held.take().filter(wanted) {
            self.start_apply(Some(download), config, cx);
        }
    }

    fn start_apply(
        &mut self,
        download: Option<Download>,
        config: CollectorConfig,
        cx: &mut Context<Self>,
    ) {
        let Some(db) = self.db.clone() else {
            return;
        };
        let (gate, state) = (self.gate.clone(), self.state.clone());
        let text = download.as_ref().map(|d| d.text.clone());
        self.running = true;
        self._job = cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let applied = with_gated_store(&gate, &db, |store| {
                        apply(store, text.as_ref().map(|t| t.as_str()), &config, state)
                    })?;
                    window_state::save(&db.with_file_name(STATE_FILE), &applied.0).ok();
                    Ok::<_, WriteError>(applied)
                })
                .await;
            this.update(cx, |s, cx| {
                s.running = false;
                match result {
                    Ok((state, changed)) => {
                        s.state = state;
                        s.error = None;
                        if changed {
                            s.app_state
                                .update(cx, |_, cx| cx.emit(AppStateEvent::DataChanged));
                        }
                        cx.notify();
                    }
                    Err(WriteError::Busy) => s.held = download,
                    Err(WriteError::Failed(e)) => s.fail(&e, cx),
                }
            })
            .ok();
        });
    }

    fn fail(&mut self, error: &anyhow::Error, cx: &mut Context<Self>) {
        self.error = Some(format!("Automatic price update failed: {error:#}"));
        self.retry_at = Some(cx.background_executor().now() + RETRY_AFTER);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_gate_is_held_during_the_job() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("tbt.sqlite");
        let gate = Mutex::new(());
        let taken = || matches!(gate.try_lock(), Err(TryLockError::WouldBlock));
        assert!(with_gated_store(&gate, &db, |_| Ok(taken())).unwrap());
        assert!(!taken());

        let _held = gate.lock().unwrap();
        let busy = with_gated_store(&gate, &db, |_| Ok(()));
        assert!(matches!(busy, Err(WriteError::Busy)));
    }
}
