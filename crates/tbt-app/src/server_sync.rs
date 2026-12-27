use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui::{Context, Entity, EventEmitter, Subscription, Task};
use jiff::{SignedDuration, Timestamp};
use tbt_collector::{CollectorConfig, ConfigError};
use tbt_core::PrivacyLevel;
use tbt_sync::{Account, Counts, SyncError, SyncOutcome};

use crate::app_state::{AppState, AppStateEvent};
use crate::collector_bridge::{Collected, CollectorBridge};
use crate::pages::settings::general::{SYNC_MAX_MINUTES, SYNC_MIN_MINUTES};

pub const CHECK_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Connecting,
    Syncing,
    Disconnecting,
}

pub struct Connected;

pub struct UntrustedServer {
    pub url: String,
    pub fingerprint: String,
    pub changed: bool,
}

pub fn load_config(path: Option<&Path>) -> Result<CollectorConfig, ConfigError> {
    path.map_or_else(|| Ok(CollectorConfig::default()), CollectorConfig::load)
}

pub fn interval_minutes(config: &CollectorConfig) -> Option<u32> {
    config
        .server_sync_interval_minutes
        .map(|n| n.clamp(SYNC_MIN_MINUTES, SYNC_MAX_MINUTES))
}

#[derive(Debug, Default)]
struct Schedule {
    running: bool,
    queued: bool,
    last_attempt: Option<Timestamp>,
}

impl Schedule {
    fn start(&mut self) {
        self.running = true;
        self.queued = false;
    }

    fn finish(&mut self) -> bool {
        self.running = false;
        std::mem::take(&mut self.queued)
    }

    fn collected(&mut self, interval: Option<u32>) -> bool {
        if self.running {
            self.queued = true;
            return false;
        }
        interval.is_none()
    }

    fn due(&self, now: Timestamp, interval: Option<u32>, last_sync: Option<Timestamp>) -> bool {
        let Some(minutes) = interval.filter(|_| !self.running) else {
            return false;
        };
        let Some(last) = self.last_attempt.or(last_sync) else {
            return true;
        };
        now < last || now.duration_since(last) >= SignedDuration::from_mins(minutes.into())
    }
}

pub struct ServerSync {
    app_state: Entity<AppState>,
    data_dir: Option<PathBuf>,
    config_path: Option<PathBuf>,
    account: Option<Account>,
    last_sync: Option<Timestamp>,
    outcome: Option<SyncOutcome>,
    error: Option<String>,
    config_error: Option<String>,
    account_error: Option<String>,
    untrusted: Option<UntrustedServer>,
    activity: Option<Activity>,
    schedule: Schedule,
    cancel: Arc<AtomicBool>,
    disconnect_next: bool,
    privacy: PrivacyLevel,
    restart: bool,
    _job: Task<()>,
    _ticker: Task<()>,
    _subscription: Subscription,
}

impl EventEmitter<Connected> for ServerSync {}

impl ServerSync {
    pub fn new(
        app_state: Entity<AppState>,
        bridge: &Entity<CollectorBridge>,
        data_dir: Option<PathBuf>,
        config_path: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) -> ServerSync {
        let subscription = cx.subscribe(bridge, |this, _, _: &Collected, cx| this.collected(cx));
        let ticker = match data_dir.clone() {
            Some(dir) => Self::spawn_ticker(dir, cx),
            None => Task::ready(()),
        };
        let mut this = ServerSync {
            app_state,
            data_dir,
            config_path,
            account: None,
            last_sync: None,
            outcome: None,
            error: None,
            config_error: None,
            account_error: None,
            untrusted: None,
            activity: None,
            schedule: Schedule::default(),
            cancel: Arc::default(),
            disconnect_next: false,
            privacy: PrivacyLevel::default(),
            restart: false,
            _job: Task::ready(()),
            _ticker: ticker,
            _subscription: subscription,
        };
        this.reload_account();
        this
    }

    pub fn config_path(&self) -> Option<&Path> {
        self.config_path.as_deref()
    }

    pub fn available(&self) -> bool {
        self.data_dir.is_some()
    }

    pub fn account(&self) -> Option<&Account> {
        self.account.as_ref()
    }

    pub fn connected(&self) -> bool {
        self.account.as_ref().is_some_and(Account::connected)
    }

    pub fn activity(&self) -> Option<Activity> {
        self.activity
    }

    pub fn last_sync(&self) -> Option<Timestamp> {
        self.last_sync
    }

    pub fn outcome(&self) -> Option<&SyncOutcome> {
        self.outcome.as_ref()
    }

    pub fn errors(&self) -> impl Iterator<Item = &String> {
        [&self.error, &self.config_error, &self.account_error]
            .into_iter()
            .flatten()
    }

    pub fn untrusted(&self) -> Option<&UntrustedServer> {
        self.untrusted.as_ref()
    }

    fn spawn_ticker(dir: PathBuf, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let last = cx
                .background_executor()
                .spawn(async move { tbt_sync::last_sync(&dir) })
                .await;
            this.update(cx, |s, cx| {
                s.last_sync = s.last_sync.or(last);
                cx.notify();
            })
            .ok();
            loop {
                cx.background_executor().timer(CHECK_INTERVAL).await;
                if this.update(cx, |s, cx| s.tick(cx)).is_err() {
                    return;
                }
            }
        })
    }

    fn reload_account(&mut self) {
        let Some(dir) = &self.data_dir else {
            return;
        };
        match Account::load(dir) {
            Ok(account) => {
                self.account = account;
                self.account_error = None;
            }
            Err(e) => {
                self.account = None;
                self.account_error = Some(e.to_string());
            }
        }
    }

    fn read_config(&mut self) -> Option<CollectorConfig> {
        let loaded = load_config(self.config_path.as_deref());
        self.config_error = loaded
            .as_ref()
            .err()
            .map(|e| format!("Not synchronized: {e}"));
        loaded.ok()
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        if self.schedule.running {
            if let Ok(config) = load_config(self.config_path.as_deref()) {
                self.privacy_saved(config.privacy);
            }
            return;
        }
        self.reload_account();
        if self.connected()
            && let Some(config) = self.read_config()
            && self
                .schedule
                .due(Timestamp::now(), interval_minutes(&config), self.last_sync)
        {
            self.start_sync(config.privacy, false, cx);
        }
        cx.notify();
    }

    pub fn privacy_saved(&mut self, privacy: PrivacyLevel) {
        if self.activity == Some(Activity::Syncing) && self.privacy != privacy {
            self.cancel.store(true, Ordering::Relaxed);
            self.restart = true;
        }
    }

    fn collected(&mut self, cx: &mut Context<Self>) {
        if self.schedule.running {
            self.schedule.collected(None);
            return;
        }
        self.reload_account();
        if self.connected()
            && let Some(config) = self.read_config()
            && self.schedule.collected(interval_minutes(&config))
        {
            self.start_sync(config.privacy, false, cx);
        }
        cx.notify();
    }

    pub fn sync_now(&mut self, full: bool, cx: &mut Context<Self>) {
        if self.schedule.running {
            return;
        }
        self.reload_account();
        if self.connected()
            && let Some(config) = self.read_config()
        {
            self.start_sync(config.privacy, full, cx);
        }
        cx.notify();
    }

    fn start_sync(&mut self, privacy: PrivacyLevel, full: bool, cx: &mut Context<Self>) {
        let Some(dir) = self.data_dir.clone() else {
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = cancel.clone();
        self.privacy = privacy;
        self.restart = false;
        self.begin(Activity::Syncing, cx);
        self._job = cx.spawn(async move |this, cx| {
            let (outcome, last_sync) = cx
                .background_executor()
                .spawn(async move {
                    let outcome = tbt_sync::sync(&dir, privacy, full, &cancel);
                    (outcome, tbt_sync::last_sync(&dir))
                })
                .await;
            this.update(cx, |s, cx| s.finish_sync(outcome, last_sync, cx))
                .ok();
        });
    }

    fn begin(&mut self, activity: Activity, cx: &mut Context<Self>) {
        self.schedule.start();
        self.activity = Some(activity);
        cx.notify();
    }

    fn finish(&mut self, cx: &mut Context<Self>) -> bool {
        self.activity = None;
        self.reload_account();
        cx.notify();
        self.schedule.finish()
    }

    fn finish_sync(
        &mut self,
        outcome: SyncOutcome,
        last_sync: Option<Timestamp>,
        cx: &mut Context<Self>,
    ) {
        self.schedule.last_attempt = Some(outcome.finished_at);
        self.last_sync = last_sync;
        let again = self.finish(cx);
        if outcome.pulled != Counts::default() {
            self.app_state
                .update(cx, |_, cx| cx.emit(AppStateEvent::DataChanged));
        }
        self.error = outcome.error.as_ref().map(ToString::to_string);
        self.outcome = Some(outcome);
        if std::mem::take(&mut self.disconnect_next) {
            self.start_disconnect(cx);
        } else if std::mem::take(&mut self.restart) {
            self.sync_now(false, cx);
        } else if again {
            self.collected(cx);
        }
    }

    pub fn connect(
        &mut self,
        url: String,
        username: String,
        password: String,
        device: String,
        trusted: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(dir) = self.data_dir.clone().filter(|_| !self.schedule.running) else {
            return;
        };
        self.untrusted = None;
        if username.trim().is_empty() || password.is_empty() {
            self.error = Some("Enter the username and the password.".to_owned());
            cx.notify();
            return;
        }
        self.error = None;
        self.outcome = None;
        self.begin(Activity::Connecting, cx);
        let changed = trusted.is_some();
        self._job = cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let trusted = trusted.as_deref();
                    tbt_sync::connect(&dir, &url, &username, &password, &device, trusted)
                        .map_err(|e| (e, url))
                })
                .await;
            this.update(cx, |s, cx| {
                s.finish(cx);
                match result {
                    Ok(_) => {
                        cx.emit(Connected);
                        s.sync_now(false, cx);
                    }
                    Err((SyncError::UntrustedCertificate { fingerprint }, url)) => {
                        s.untrusted = Some(UntrustedServer {
                            url,
                            fingerprint,
                            changed,
                        });
                    }
                    Err((e, _)) => s.error = Some(e.to_string()),
                }
            })
            .ok();
        });
    }

    pub fn disconnect(&mut self, cx: &mut Context<Self>) {
        match self.activity {
            None => self.start_disconnect(cx),
            Some(Activity::Syncing) => {
                self.cancel.store(true, Ordering::Relaxed);
                self.disconnect_next = true;
                self.activity = Some(Activity::Disconnecting);
                cx.notify();
            }
            Some(Activity::Connecting | Activity::Disconnecting) => {}
        }
    }

    fn start_disconnect(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.data_dir.clone() else {
            return;
        };
        self.error = None;
        self.config_error = None;
        self.begin(Activity::Disconnecting, cx);
        self._job = cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { tbt_sync::disconnect(&dir) })
                .await;
            this.update(cx, |s, cx| {
                s.finish(cx);
                s.outcome = None;
                s.error = match result {
                    Ok(true) => None,
                    Ok(false) => Some(
                        "This PC is disconnected, but the server did not confirm it. Log this device out on the server's web page."
                            .to_owned(),
                    ),
                    Err(e) => Some(e.to_string()),
                };
            })
            .ok();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(minute: i64, second: i64) -> Timestamp {
        Timestamp::from_second(1_800_000_000 + minute * 60 + second).unwrap()
    }

    #[test]
    fn interval_mode_waits_for_the_interval() {
        let mut s = Schedule::default();
        assert!(s.due(at(0, 0), Some(10), None));
        assert!(!s.due(at(9, 59), Some(10), Some(at(0, 0))));
        assert!(s.due(at(10, 0), Some(10), Some(at(0, 0))));
        assert!(!s.collected(Some(10)));
        s.start();
        assert!(!s.due(at(60, 0), Some(10), None));
    }

    #[test]
    fn with_each_collection_ignores_the_clock() {
        let mut s = Schedule::default();
        assert!(!s.due(at(10_000, 0), None, None));
        assert!(!s.due(at(10_000, 0), None, Some(at(0, 0))));
        assert!(s.collected(None));
    }

    #[test]
    fn collections_during_a_run_queue_one_more() {
        let mut s = Schedule::default();
        s.start();
        for _ in 0..3 {
            assert!(!s.collected(None));
        }
        assert!(s.finish());
        s.start();
        assert!(!s.finish());
    }

    #[test]
    fn a_failed_run_waits_for_the_next_interval() {
        let mut s = Schedule::default();
        let last_sync = Some(at(0, 0));
        assert!(s.due(at(10, 0), Some(10), last_sync));
        s.start();
        s.last_attempt = Some(at(10, 5));
        s.finish();
        assert!(!s.due(at(10, 35), Some(10), last_sync));
        assert!(!s.due(at(20, 4), Some(10), last_sync));
        assert!(s.due(at(20, 5), Some(10), last_sync));
    }

    #[test]
    fn a_changed_interval_applies_while_waiting() {
        let s = Schedule {
            last_attempt: Some(at(0, 0)),
            ..Schedule::default()
        };
        assert!(!s.due(at(20, 0), Some(60), None));
        assert!(s.due(at(20, 0), Some(15), None));
        assert!(!s.due(at(20, 0), Some(30), None));
        assert!(!s.due(at(20, 0), None, None));
    }

    #[test]
    fn a_clock_that_was_set_back_does_not_stop_syncing() {
        let mut s = Schedule::default();
        let future = Some(at(5000, 0));
        assert!(s.due(at(0, 0), Some(10), future));
        s.last_attempt = Some(at(0, 1));
        assert!(!s.due(at(0, 30), Some(10), future));
        assert!(s.due(at(-60, 0), Some(10), future));
    }

    #[test]
    fn hand_edited_intervals_stay_in_range() {
        for (written, used) in [
            (None, None),
            (Some(0), Some(5)),
            (Some(30), Some(30)),
            (Some(u32::MAX), Some(1440)),
        ] {
            let config = CollectorConfig {
                server_sync_interval_minutes: written,
                ..CollectorConfig::default()
            };
            assert_eq!(interval_minutes(&config), used);
        }
    }
}
