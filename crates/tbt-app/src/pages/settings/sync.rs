use gpui::{
    AnyElement, App, Context, Entity, IntoElement, ParentElement, Styled, Window, div, prelude::*,
    px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input, InputState};
use gpui_component::{ActiveTheme, Disableable, Selectable, Sizable, h_flex, v_flex};
use tbt_collector::{CollectorConfig, ConfigError};
use tbt_sync::{Counts, SyncOutcome};

use super::general::{SYNC_MAX_MINUTES, SYNC_MIN_MINUTES, parse_whole};
use super::view::{field, label};
use super::{SettingsPage, input, set, value};
use crate::app_state::relative_time;
use crate::charts::format::fmt_count;
use crate::data;
use crate::server_sync::{Activity, ServerSync, interval_minutes};
use crate::ui;

const DEFAULT_MINUTES: u32 = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntervalForm {
    pub with_collection: bool,
    pub minutes: String,
}

impl IntervalForm {
    pub fn from_config(cfg: &CollectorConfig) -> IntervalForm {
        let interval = interval_minutes(cfg);
        IntervalForm {
            with_collection: interval.is_none(),
            minutes: interval.unwrap_or(DEFAULT_MINUTES).to_string(),
        }
    }

    pub fn interval(&self) -> Result<Option<u32>, String> {
        if self.with_collection {
            return Ok(None);
        }
        parse_whole(&self.minutes)
            .filter(|n| (SYNC_MIN_MINUTES..=SYNC_MAX_MINUTES).contains(n))
            .map(Some)
            .ok_or_else(|| {
                format!(
                    "Interval: enter whole minutes from {SYNC_MIN_MINUTES} to {SYNC_MAX_MINUTES}"
                )
            })
    }
}

fn save_interval(
    path: &std::path::Path,
    interval: Option<u32>,
) -> Result<CollectorConfig, ConfigError> {
    let mut cfg = CollectorConfig::load(path)?;
    cfg.server_sync_interval_minutes = interval;
    cfg.save(path)?;
    Ok(cfg)
}

pub(super) struct SyncInputs {
    url: Entity<InputState>,
    username: Entity<InputState>,
    password: Entity<InputState>,
    device: Entity<InputState>,
    minutes: Entity<InputState>,
    with_collection: bool,
    interval_error: Option<String>,
}

impl SyncInputs {
    pub(super) fn new(
        server_sync: &Entity<ServerSync>,
        config: &CollectorConfig,
        window: &mut Window,
        cx: &mut App,
    ) -> SyncInputs {
        let form = IntervalForm::from_config(config);
        let inputs = SyncInputs {
            url: input(window, cx, "https://sync.example.com"),
            username: input(window, cx, ""),
            password: cx.new(|cx| InputState::new(window, cx).masked(true)),
            device: input(window, cx, "laptop"),
            minutes: input(window, cx, "60"),
            with_collection: form.with_collection,
            interval_error: None,
        };
        set(&inputs.minutes, &form.minutes, window, cx);
        match server_sync.read(cx).account().cloned() {
            Some(account) => {
                set(&inputs.url, &account.url, window, cx);
                set(&inputs.username, &account.username, window, cx);
                set(&inputs.device, &account.device, window, cx);
            }
            None => set(&inputs.device, &tbt_sync::default_device_name(), window, cx),
        }
        inputs
    }

    pub(super) fn clear_password(&self, window: &mut Window, cx: &mut App) {
        set(&self.password, "", window, cx);
    }
}

fn counts_text(c: Counts) -> String {
    format!(
        "{} sessions, {} events, {} messages",
        fmt_count(c.sessions),
        fmt_count(c.events),
        fmt_count(c.messages)
    )
}

fn outcome_text(o: &SyncOutcome) -> String {
    let mut text = format!(
        "Sent {}. Received {}.",
        counts_text(o.pushed),
        counts_text(o.pulled)
    );
    if o.skipped > 0 {
        text += &format!(" Records skipped: {}.", fmt_count(o.skipped));
    }
    text
}

impl SettingsPage {
    pub(super) fn render_sync(&self, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .gap_4()
            .child(self.render_sync_account(cx))
            .child(self.render_sync_interval(cx))
            .into_any_element()
    }

    fn render_sync_account(&self, cx: &mut Context<Self>) -> AnyElement {
        let danger = cx.theme().danger;
        let sync = self.server_sync.read(cx);
        let errors: Vec<String> = sync.errors().cloned().collect();
        let (available, connected) = (sync.available(), sync.connected());
        let body = match connected {
            true => self.render_connected(cx),
            false => self.render_connect_form(cx),
        };
        ui::card("Sync server", cx)
            .when(!available, |d| {
                d.child(
                    div()
                        .debug_selector(|| "sync-unavailable".into())
                        .child(ui::muted_text(
                            "Synchronization is off: there is no local database, for example with mock data.",
                            cx,
                        )),
                )
            })
            .child(ui::muted_text(
                "Shares usage data between your PCs through your own TokenBurnTrack server. \
                 Nothing is sent until you connect.",
                cx,
            ))
            .child(body)
            .children(
                errors
                    .into_iter()
                    .map(|e| div().text_sm().text_color(danger).child(e)),
            )
            .into_any_element()
    }

    fn render_connect_form(&self, cx: &mut Context<Self>) -> AnyElement {
        let f = &self.sync;
        let sync = self.server_sync.read(cx);
        let connecting = sync.activity() == Some(Activity::Connecting);
        let disabled = !sync.available() || sync.activity().is_some();
        let wrap =
            |id: &'static str, el: AnyElement| div().debug_selector(move || id.into()).child(el);
        v_flex()
            .gap_3()
            .child(wrap(
                "sync-url",
                field("Server address", &f.url, 420., disabled, cx).into_any_element(),
            ))
            .child(ui::muted_text(
                "Use http:// only in a network you trust. It does not encrypt the password or the data.",
                cx,
            ))
            .child(
                h_flex()
                    .gap_3()
                    .flex_wrap()
                    .child(wrap(
                        "sync-username",
                        field("Username", &f.username, 200., disabled, cx).into_any_element(),
                    ))
                    .child(wrap(
                        "sync-password",
                        field("Password", &f.password, 200., disabled, cx).into_any_element(),
                    )),
            )
            .child(wrap(
                "sync-device",
                field("Device name", &f.device, 200., disabled, cx).into_any_element(),
            ))
            .child(ui::muted_text(
                "Give each PC its own device name. The password is not saved.",
                cx,
            ))
            .child(
                v_flex()
                    .gap_1()
                    .child(label("What is sent", cx))
                    .child(ui::muted_text(
                        "Sessions and calls with agent, version, times, project paths, git branches, model names, token counts and the costs reported by the agents.",
                        cx,
                    ))
                    .child(ui::muted_text(
                        "Role, kind, tool name and time of each message. With message privacy Off, nothing about messages is sent.",
                        cx,
                    ))
                    .child(ui::muted_text(
                        "Session titles and message previews are sent only with message privacy Truncated preview.",
                        cx,
                    )),
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(
                        Button::new("sync-connect")
                            .debug_selector(|| "sync-connect".into())
                            .small()
                            .primary()
                            .loading(connecting)
                            .disabled(disabled)
                            .label(if connecting { "Connecting…" } else { "Connect" })
                            .on_click(cx.listener(|this, _, _, cx| this.connect_server(None, cx))),
                    )
                    .child(label("The first synchronization starts right after connecting.", cx)),
            )
            .children(self.render_untrusted(disabled, cx))
            .into_any_element()
    }

    fn offered_fingerprint(&self, cx: &App) -> Option<String> {
        self.server_sync
            .read(cx)
            .untrusted()
            .filter(|s| s.url == value(&self.sync.url, cx))
            .map(|s| s.fingerprint.clone())
    }

    fn render_untrusted(&self, disabled: bool, cx: &mut Context<Self>) -> Option<AnyElement> {
        let fingerprint = self.offered_fingerprint(cx)?;
        let changed = self.server_sync.read(cx).untrusted()?.changed;
        let (first, second) = fingerprint.split_at(fingerprint.len().div_ceil(2));
        let block = v_flex()
            .debug_selector(|| "sync-untrusted".into())
            .gap_2()
            .text_sm()
            .child(div().text_color(cx.theme().danger).child(
                "This PC does not know the server's certificate. Your username and password were not sent.",
            ))
            .children(changed.then(|| {
                div()
                    .debug_selector(|| "sync-untrusted-changed".into())
                    .text_color(cx.theme().danger)
                    .child("The server now shows a different certificate than the one you just trusted. Someone may be intercepting the connection.")
            }))
            .child("Compare this SHA-256 fingerprint with the one in the server's log:")
            .child(
                v_flex()
                    .font_family(cx.theme().mono_font_family.clone())
                    .child(first.to_owned())
                    .child(second.to_owned()),
            )
            .child(ui::muted_text(
                "Trust it only if both are the same. If they differ, someone may be intercepting the connection.",
                cx,
            ))
            .child(
                h_flex().child(
                    Button::new("sync-trust")
                        .debug_selector(|| "sync-trust".into())
                        .small()
                        .outline()
                        .disabled(disabled)
                        .label("Trust and connect")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.offered_fingerprint(cx).as_ref() == Some(&fingerprint) {
                                this.connect_server(Some(fingerprint.clone()), cx);
                            }
                        })),
                ),
            );
        Some(block.into_any_element())
    }

    fn render_connected(&self, cx: &mut Context<Self>) -> AnyElement {
        let sync = self.server_sync.read(cx);
        let activity = sync.activity();
        let syncing = activity == Some(Activity::Syncing);
        let last = sync
            .last_sync()
            .map(|t| relative_time(data::now(), t))
            .unwrap_or_else(|| "never".to_owned());
        let mut rows = Vec::new();
        if let Some(account) = sync.account() {
            rows.push(("Server", account.url.clone()));
            rows.push(("Username", account.username.clone()));
            rows.push(("Device name", account.device.clone()));
        }
        rows.push(("Last complete sync", last));
        match (activity, sync.outcome()) {
            (Some(Activity::Disconnecting), _) => {
                rows.push(("Status", "Disconnecting…".to_owned()));
            }
            (Some(_), _) => rows.push(("Status", "Synchronizing…".to_owned())),
            (None, Some(outcome)) => rows.push(("Last run", outcome_text(outcome))),
            (None, None) => {}
        }
        v_flex()
            .gap_3()
            .child(
                v_flex()
                    .gap_1()
                    .children(rows.into_iter().map(|(name, text)| {
                        h_flex()
                            .gap_3()
                            .text_sm()
                            .child(div().w(px(130.)).child(label(name, cx)))
                            .child(div().flex_1().min_w_0().child(text))
                    })),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("sync-server-now")
                            .debug_selector(|| "sync-server-now".into())
                            .small()
                            .primary()
                            .loading(syncing)
                            .disabled(activity.is_some())
                            .label("Sync with server now")
                            .on_click(cx.listener(|this, _, _, cx| this.sync_server(false, cx))),
                    )
                    .child(
                        Button::new("sync-server-full")
                            .debug_selector(|| "sync-server-full".into())
                            .small()
                            .outline()
                            .disabled(activity.is_some())
                            .label("Full sync")
                            .on_click(cx.listener(|this, _, _, cx| this.sync_server(true, cx))),
                    )
                    .child(
                        Button::new("sync-disconnect")
                            .debug_selector(|| "sync-disconnect".into())
                            .small()
                            .ghost()
                            .disabled(activity.is_some_and(|a| a != Activity::Syncing))
                            .label("Disconnect")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.server_sync.update(cx, |s, cx| s.disconnect(cx))
                            })),
                    ),
            )
            .child(ui::muted_text(
                "Full sync sends and receives everything again. Use it after the server was restored from a backup, \
                 after you turned message privacy up from Off, or when records were skipped.",
                cx,
            ))
            .into_any_element()
    }

    fn render_sync_interval(&self, cx: &mut Context<Self>) -> AnyElement {
        let f = &self.sync;
        let danger = cx.theme().danger;
        let disabled = !self.server_sync.read(cx).available();
        let choice = |id: &'static str, text: &'static str, with_collection: bool| {
            Button::new(id)
                .debug_selector(move || id.into())
                .small()
                .outline()
                .w(px(170.))
                .selected(f.with_collection == with_collection)
                .disabled(disabled)
                .label(text)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.sync.with_collection = with_collection;
                    this.sync.interval_error = None;
                    cx.notify();
                }))
        };
        let every = h_flex()
            .gap_3()
            .items_center()
            .child(choice("sync-every", "Every N minutes", false))
            .when(!f.with_collection, |d| {
                d.child(
                    div()
                        .debug_selector(|| "sync-minutes".into())
                        .w(px(80.))
                        .child(Input::new(&f.minutes).small().disabled(disabled)),
                )
            })
            .child(ui::muted_text(
                format!(
                    "{SYNC_MIN_MINUTES} to {SYNC_MAX_MINUTES} minutes between synchronizations."
                ),
                cx,
            ));
        ui::card("Interval between synchronizations", cx)
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(choice("sync-with-collection", "With each collection", true))
                    .child(ui::muted_text(
                        "Runs each time the app has read the agents' logs.",
                        cx,
                    )),
            )
            .child(every)
            .child(ui::muted_text(
                "Only the app synchronizes. What tbt-daemon collects while the app is closed is sent when the app runs again.",
                cx,
            ))
            .children(
                f.interval_error
                    .iter()
                    .map(|e| div().text_sm().text_color(danger).child(e.clone())),
            )
            .child(
                h_flex().child(
                    Button::new("sync-save-interval")
                        .debug_selector(|| "sync-save-interval".into())
                        .small()
                        .primary()
                        .disabled(disabled || self.config.path.is_none())
                        .label("Save interval")
                        .on_click(cx.listener(|this, _, _, cx| this.save_sync_interval(cx))),
                ),
            )
            .into_any_element()
    }

    fn connect_server(&mut self, trusted: Option<String>, cx: &mut Context<Self>) {
        let f = &self.sync;
        let [url, username, password, device] =
            [&f.url, &f.username, &f.password, &f.device].map(|e| value(e, cx));
        self.server_sync.update(cx, |s, cx| {
            s.connect(url, username, password, device, trusted, cx)
        });
    }

    fn sync_server(&mut self, full: bool, cx: &mut Context<Self>) {
        self.server_sync.update(cx, |s, cx| s.sync_now(full, cx));
    }

    fn save_sync_interval(&mut self, cx: &mut Context<Self>) {
        let form = IntervalForm {
            with_collection: self.sync.with_collection,
            minutes: value(&self.sync.minutes, cx),
        };
        let interval = match form.interval() {
            Ok(interval) => interval,
            Err(e) => {
                self.sync.interval_error = Some(e);
                cx.notify();
                return;
            }
        };
        self.sync.interval_error = None;
        let Some(path) = self.config.path.clone() else {
            self.error("No config file location is known for this platform.", cx);
            return;
        };
        match save_interval(&path, interval) {
            Ok(cfg) => {
                self.config.loaded = Ok(cfg);
                self.info(format!("Saved to {}.", path.display()), cx);
            }
            Err(e) => self.error(format!("Not saved: {e}"), cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::general::GeneralForm;
    use super::*;

    fn every(minutes: &str) -> IntervalForm {
        IntervalForm {
            with_collection: false,
            minutes: minutes.into(),
        }
    }

    #[test]
    fn minutes_are_checked_only_when_used() {
        for (text, minutes) in [("5", 5), ("1440", 1440), (" 60 ", 60)] {
            assert_eq!(every(text).interval(), Ok(Some(minutes)));
        }
        for bad in ["4", "1441", "", "soon", "-5", "7.5"] {
            assert!(every(bad).interval().is_err(), "{bad}");
            let form = IntervalForm {
                with_collection: true,
                ..every(bad)
            };
            assert_eq!(form.interval(), Ok(None));
        }
    }

    #[test]
    fn form_shows_the_interval_in_use() {
        let form = |interval| {
            IntervalForm::from_config(&CollectorConfig {
                server_sync_interval_minutes: interval,
                ..CollectorConfig::default()
            })
        };
        assert!(form(None).with_collection);
        assert_eq!(form(None).minutes, "60");
        assert_eq!(form(Some(15)), every("15"));
        assert_eq!(form(Some(0)), every("5"));
    }

    #[test]
    fn saving_the_interval_and_general_keeps_the_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "privacy = \"off\"\nsync_interval_minutes = 15\nminimize_to_tray = true\n\
             [[generic_jsonl]]\nid = \"mytool\"\n",
        )
        .unwrap();
        let before = CollectorConfig::load(&path).unwrap();
        save_interval(&path, Some(30)).unwrap();
        let mut saved = CollectorConfig::load(&path).unwrap();
        assert_eq!(
            saved,
            CollectorConfig {
                server_sync_interval_minutes: Some(30),
                ..before.clone()
            }
        );
        GeneralForm::from_config(&before).apply(&mut saved).unwrap();
        assert_eq!(saved.server_sync_interval_minutes, Some(30));
        assert_eq!(save_interval(&path, None).unwrap(), before);
    }

    #[test]
    fn an_unreadable_config_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "privacy = 3").unwrap();
        assert!(save_interval(&path, Some(30)).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "privacy = 3");
    }
}
