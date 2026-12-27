use std::sync::Arc;

use gpui::{
    AnyElement, AnyView, App, ClipboardItem, Context, Decorations, Entity, Hsla, IntoElement,
    MouseButton, MouseMoveEvent, ParentElement, Render, SharedString, Styled, Window,
    WindowControlArea, div, prelude::*, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::calendar::{Calendar, CalendarEvent, CalendarState, Date, Matcher};
use gpui_component::menu::{DropdownMenu, PopupMenuItem};
use gpui_component::popover::Popover;
use gpui_component::tooltip::Tooltip;
use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, InteractiveElementExt, Selectable, Sizable,
    StyledExt, h_flex, v_flex,
};
use jiff::Timestamp;
use jiff::civil::Weekday;
use tbt_core::{HarnessId, SessionId};

use crate::app_state::{AppState, AppStateEvent, DateRange, Resolution};
use crate::collector_bridge::{CollectorBridge, SyncSource};
use crate::data::DataSource;
use crate::pages::Page;
use crate::pages::dashboard::{DashboardPage, Metric};
use crate::pages::models::ModelsPage;
use crate::pages::projects::ProjectsPage;
use crate::pages::session_detail::SessionDetailPage;
use crate::pages::sessions::SessionsPage;
use crate::pages::settings::SettingsPage;
use crate::pages::settings::general::effective_data_dir;
use crate::palette::{harness_color, harness_label};
use crate::price_updates::{Fetch, PriceUpdates};
use crate::server_sync::ServerSync;
use crate::{ui_state, window_state};

const REPO_URL: &str = "https://github.com/VagueMotion/TokenBurnTrack";
const TOP_HARNESSES: usize = 3;
const NARROW_TOP_HARNESSES: usize = 2;
const NARROW_WINDOW: f32 = 1280.;
const SIDEBAR_WIDTH: f32 = 200.;
const TITLE_BAR_HEIGHT: f32 = 34.;
const TOP_BAR_HEIGHT: f32 = 52.;
const UPDATE_FG: u32 = 0xfb923c;
const UPDATE_BG: u32 = 0xea580c26;
const UPDATE_BG_HOVER: u32 = 0xea580c40;

pub struct Workspace {
    app_state: Entity<AppState>,
    data: Arc<dyn DataSource>,
    page: Page,
    views: Vec<(Page, AnyView)>,
    dashboard: Option<Entity<DashboardPage>>,
    projects: Option<Entity<ProjectsPage>>,
    settings: Option<Entity<SettingsPage>>,
    detail: Option<(SessionId, AnyView)>,
    sync: Entity<CollectorBridge>,
    server_sync: Entity<ServerSync>,
    price_updates: Entity<PriceUpdates>,
    calendar: Entity<CalendarState>,
    custom_open: bool,
    title_drag: bool,
    window_save: Option<gpui::Task<()>>,
    metric: Metric,
    ui_state_path: Option<std::path::PathBuf>,
    ui_save: Option<gpui::Task<()>>,
    _midnight: gpui::Task<()>,
}

#[derive(Clone, Copy)]
enum WindowControl {
    Minimize,
    Maximize,
    Close,
}

impl WindowControl {
    const ALL: [WindowControl; 3] = [
        WindowControl::Minimize,
        WindowControl::Maximize,
        WindowControl::Close,
    ];

    fn id(self) -> &'static str {
        match self {
            WindowControl::Minimize => "window-minimize",
            WindowControl::Maximize => "window-maximize",
            WindowControl::Close => "window-close",
        }
    }

    fn glyph(self) -> &'static str {
        match self {
            WindowControl::Minimize => "\u{2014}",
            WindowControl::Maximize => "\u{25C7}",
            WindowControl::Close => "\u{2715}",
        }
    }

    fn area(self) -> WindowControlArea {
        match self {
            WindowControl::Minimize => WindowControlArea::Min,
            WindowControl::Maximize => WindowControlArea::Max,
            WindowControl::Close => WindowControlArea::Close,
        }
    }

    fn run(self, window: &mut Window) {
        match self {
            WindowControl::Minimize => window.minimize_window(),
            WindowControl::Maximize => window.zoom_window(),
            WindowControl::Close => window.remove_window(),
        }
    }
}

#[derive(Clone)]
pub struct Shared {
    app_state: Entity<AppState>,
    sync: Entity<CollectorBridge>,
    server_sync: Entity<ServerSync>,
    price_updates: Entity<PriceUpdates>,
    data: Arc<dyn DataSource>,
}

impl gpui::Global for Shared {}

impl Shared {
    pub fn new(
        data: Arc<dyn DataSource>,
        sync: SyncSource,
        config_path: Option<std::path::PathBuf>,
        cx: &mut App,
    ) -> Shared {
        let fetch = Arc::new(crate::pages::settings::ops::fetch_litellm);
        Self::with_price_fetch(data, sync, config_path, fetch, cx)
    }

    pub fn with_price_fetch(
        data: Arc<dyn DataSource>,
        sync: SyncSource,
        config_path: Option<std::path::PathBuf>,
        fetch: Fetch,
        cx: &mut App,
    ) -> Shared {
        let app_state = cx.new(|_| AppState::default());
        crate::pages::session_detail::debug_open_from_env(&app_state, cx);
        let sync = {
            let (app_state, data) = (app_state.clone(), data.clone());
            let config_path = config_path.clone();
            cx.new(|cx| CollectorBridge::new(sync, app_state, data, config_path, cx))
        };
        let price_updates = {
            let (state, gate) = (app_state.clone(), sync.read(cx).write_gate());
            let (db, config_path) = (data.db_path(), config_path.clone());
            cx.new(|cx| PriceUpdates::new(state, gate, db, config_path, fetch, cx))
        };
        let server_sync = {
            let data_dir = effective_data_dir(data.db_path().as_deref());
            cx.new(|cx| ServerSync::new(app_state.clone(), &sync, data_dir, config_path, cx))
        };
        Shared {
            app_state,
            sync,
            server_sync,
            price_updates,
            data,
        }
    }

    pub fn app_state(&self) -> &Entity<AppState> {
        &self.app_state
    }

    pub fn collector(&self) -> &Entity<CollectorBridge> {
        &self.sync
    }

    pub fn server_sync(&self) -> &Entity<ServerSync> {
        &self.server_sync
    }

    pub fn price_updates(&self) -> &Entity<PriceUpdates> {
        &self.price_updates
    }
}

impl Workspace {
    pub fn new(
        data: Arc<dyn DataSource>,
        sync: SyncSource,
        start: Page,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let shared = Shared::new(data, sync, None, cx);
        Self::with_shared(shared, start, window, cx)
    }

    fn persist_window_state(
        &mut self,
        path: std::path::PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let on_close = path.clone();
        window.on_window_should_close(cx, move |window, cx| {
            window_state::save(&on_close, &window_state::capture(window, cx)).ok();
            true
        });
        cx.observe_window_bounds(window, move |this, window, cx| {
            let state = window_state::capture(window, cx);
            let path = path.clone();
            this.window_save = Some(cx.spawn(async move |_, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(500))
                    .await;
                cx.background_spawn(async move { window_state::save(&path, &state).ok() })
                    .await;
            }));
        })
        .detach();
    }

    fn restore_ui_state(&mut self, path: std::path::PathBuf, cx: &mut Context<Self>) {
        let state = ui_state::load(&path);
        self.metric = state.metric;
        let long = state.long_resolution.unwrap_or(Resolution::Day);
        self.app_state.update(cx, |s, cx| {
            s.restore_resolutions(state.resolution, long, cx)
        });
        self.ui_state_path = Some(path);
    }

    fn remember_metric(&mut self, metric: Metric, cx: &mut Context<Self>) {
        self.metric = metric;
        self.save_ui_state(cx);
    }

    fn save_ui_state(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.ui_state_path.clone() else {
            return;
        };
        let app_state = self.app_state.read(cx);
        let state = ui_state::UiState {
            metric: self.metric,
            resolution: app_state.short_resolution,
            long_resolution: Some(app_state.long_resolution),
        };
        self.ui_save = Some(cx.background_spawn(async move {
            ui_state::save(&path, &state).ok();
        }));
    }

    pub fn with_shared(
        shared: Shared,
        start: Page,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let Shared {
            app_state,
            sync,
            server_sync,
            price_updates,
            data,
        } = shared;
        cx.observe(&app_state, |_, _, cx| cx.notify()).detach();
        cx.subscribe_in(
            &app_state,
            window,
            |this, _, ev: &AppStateEvent, window, cx| match *ev {
                AppStateEvent::OpenSession(id) => this.open_session(id, window, cx),
                AppStateEvent::CloseSession => {
                    this.detail = None;
                    cx.notify();
                }
                AppStateEvent::ResolutionChanged => this.save_ui_state(cx),
                _ => {}
            },
        )
        .detach();
        let tz = app_state.read(cx).tz();
        let calendar = cx.new(|cx| {
            let mut c =
                CalendarState::new(window, cx).disabled_matcher(Matcher::custom(move |d| {
                    *d > Timestamp::now().to_zoned_datetime(tz.clone()).date()
                }));
            c.apply_date(Date::Range(None, None));
            c
        });
        cx.subscribe_in(&calendar, window, |this, _, ev: &CalendarEvent, _, cx| {
            let CalendarEvent::Selected(Date::Range(Some(a), Some(b))) = *ev else {
                return;
            };
            this.custom_open = false;
            this.app_state.update(cx, |s, cx| {
                if let Some(r) = DateRange::from_days(a, b, &s.tz()) {
                    s.change_range(r, cx);
                }
            });
            cx.notify();
        })
        .detach();
        let midnight = cx.spawn(async move |this, cx| {
            loop {
                let wait = this
                    .read_with(cx, |w, cx| until_next_day(&w.app_state.read(cx).tz()))
                    .unwrap_or(std::time::Duration::from_secs(3600));
                cx.background_executor().timer(wait).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        Workspace {
            app_state,
            data,
            page: start,
            views: Vec::new(),
            dashboard: None,
            projects: None,
            settings: None,
            detail: None,
            sync,
            server_sync,
            price_updates,
            calendar,
            custom_open: false,
            title_drag: false,
            window_save: None,
            metric: Metric::default(),
            ui_state_path: None,
            ui_save: None,
            _midnight: midnight,
        }
    }

    pub fn app_state(&self) -> &Entity<AppState> {
        &self.app_state
    }

    fn view(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) -> AnyView {
        if let Some((_, v)) = self.views.iter().find(|(p, _)| *p == page) {
            return v.clone();
        }
        let (s, d) = (self.app_state.clone(), self.data.clone());
        let view: AnyView = match page {
            Page::Dashboard => {
                let page = cx.new(|cx| DashboardPage::new(s, d, window, cx));
                page.update(cx, |p, cx| p.set_metric(self.metric, cx));
                self.dashboard = Some(page.clone());
                page.into()
            }
            Page::Sessions => cx.new(|cx| SessionsPage::new(s, d, window, cx)).into(),
            Page::Models => cx.new(|cx| ModelsPage::new(s, d, window, cx)).into(),
            Page::Projects => {
                let page = cx.new(|cx| ProjectsPage::new(s, d, window, cx));
                page.update(cx, |p, cx| p.set_metric(self.metric, cx));
                self.projects = Some(page.clone());
                page.into()
            }
            Page::Settings => {
                let sync = self.server_sync.clone();
                let prices = self.price_updates.clone();
                let page = cx.new(|cx| SettingsPage::new(s, d, sync, prices, window, cx));
                cx.observe(&page, |_, _, cx| cx.notify()).detach();
                self.settings = Some(page.clone());
                page.into()
            }
        };
        self.views.push((page, view.clone()));
        view
    }

    fn open_session(&mut self, id: SessionId, window: &mut Window, cx: &mut Context<Self>) {
        let (s, d) = (self.app_state.clone(), self.data.clone());
        let view: AnyView = cx
            .new(|cx| SessionDetailPage::new(id, s, d, window, cx))
            .into();
        self.detail = Some((id, view));
        cx.notify();
    }

    fn set_custom_open(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if open == self.custom_open {
            return;
        }
        self.custom_open = open;
        if open {
            let state = self.app_state.read(cx);
            let date = match state.range.custom_days(&state.tz()) {
                Some((a, b)) => Date::Range(Some(a), Some(b)),
                None => Date::Range(None, None),
            };
            self.calendar
                .update(cx, |c, cx| c.set_date(date, window, cx));
        }
        cx.notify();
    }

    fn render_custom_range(&self, state: &AppState, cx: &mut Context<Self>) -> impl IntoElement {
        let label = match state.range.custom_days(&state.tz()) {
            Some((a, b)) if a == b => a.strftime("%b %-d").to_string(),
            Some((a, b)) if a.year() == b.year() => {
                format!("{} – {}", a.strftime("%b %-d"), b.strftime("%b %-d"))
            }
            Some((a, b)) => format!(
                "{} – {}",
                a.strftime("%b %-d, %Y"),
                b.strftime("%b %-d, %Y")
            ),
            None => "Custom".to_owned(),
        };
        let this = cx.entity().downgrade();
        Popover::new("range-custom-popover")
            .open(self.custom_open)
            .on_open_change(move |open, window, cx| {
                let open = *open;
                this.update(cx, |w, cx| w.set_custom_open(open, window, cx))
                    .ok();
            })
            .trigger(
                Button::new("range-custom")
                    .small()
                    .ghost()
                    .selected(matches!(state.range, DateRange::Custom(_)))
                    .label(label),
            )
            .p_2()
            .when(self.custom_open, |p| {
                p.child(
                    Calendar::new(&self.calendar)
                        .small()
                        .first_day_of_week(Weekday::Monday),
                )
            })
    }

    fn sync_now(&mut self, cx: &mut Context<Self>) {
        self.sync.update(cx, |b, cx| b.sync_now(cx));
    }

    fn draws_title_bar(window: &Window) -> bool {
        cfg!(target_os = "windows")
            || matches!(window.window_decorations(), Decorations::Client { .. })
    }

    fn draggable(
        &self,
        el: gpui::Stateful<gpui::Div>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        if cfg!(target_os = "windows") {
            return el.window_control_area(WindowControlArea::Drag);
        }
        el.on_double_click(|_, window, _| window.zoom_window())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, _| this.title_drag = !window.default_prevented()),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.title_drag = false),
            )
            .on_mouse_down_out(cx.listener(|this, _, _, _| this.title_drag = false))
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, _| {
                if ev.pressed_button != Some(MouseButton::Left) {
                    this.title_drag = false;
                } else if this.title_drag {
                    this.title_drag = false;
                    window.start_window_move();
                }
            }))
            .on_mouse_down(MouseButton::Right, |ev, window, _| {
                window.show_window_menu(ev.position)
            })
    }

    /// Replaces the system title bar: window controls on the right, the rest of the
    /// strip drags the window. Only drawn on Windows or when the window got client-side
    /// decorations; otherwise the compositor already draws its own bar.
    fn render_title_bar(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        if !Self::draws_title_bar(window) {
            return None;
        }
        let t = cx.theme();
        let (fg, hover, danger, border) = (t.foreground, t.secondary_hover, t.danger, t.border);
        let supported = window.window_controls();
        let controls = WindowControl::ALL.into_iter().filter(move |c| match c {
            WindowControl::Minimize => supported.minimize,
            WindowControl::Maximize => supported.maximize,
            WindowControl::Close => true,
        });
        let bar = h_flex()
            .id("title-bar")
            .debug_selector(|| "title-bar".into())
            .w_full()
            .flex_none()
            .h(px(TITLE_BAR_HEIGHT))
            .items_center()
            .justify_end()
            .border_b_1()
            .border_color(border);
        Some(
            self.draggable(bar, cx)
                .child(h_flex().h_full().pr_1().children(controls.map(|c| {
                    let close = matches!(c, WindowControl::Close);
                    div()
                        .id(c.id())
                        .debug_selector(|| c.id().into())
                        .h_full()
                        .w(px(34.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_sm()
                        .text_color(fg)
                        .hover(move |s| if close { s.bg(danger) } else { s.bg(hover) })
                        .map(|d| {
                            if cfg!(target_os = "windows") {
                                return d.occlude().window_control_area(c.area());
                            }
                            d.on_mouse_down(MouseButton::Left, |_, window, cx| {
                                window.prevent_default();
                                cx.stop_propagation();
                            })
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                c.run(window);
                            })
                        })
                        .child(c.glyph())
                })))
                .into_any_element(),
        )
    }

    fn render_brand(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        let (fg, muted) = (t.sidebar_foreground, t.muted_foreground);
        let height = if Self::draws_title_bar(window) {
            TITLE_BAR_HEIGHT + TOP_BAR_HEIGHT
        } else {
            TOP_BAR_HEIGHT
        };
        let brand = h_flex()
            .id("brand")
            .debug_selector(|| "brand".into())
            .flex_none()
            .h(px(height))
            .px_5()
            .gap_2()
            .items_center();
        let brand = if Self::draws_title_bar(window) {
            self.draggable(brand, cx)
        } else {
            brand
        };
        brand
            .child(gpui::img(crate::assets::APP_ICON).size_8().flex_none())
            .child(
                v_flex()
                    .child(
                        div()
                            .text_base()
                            .font_semibold()
                            .text_color(fg)
                            .child("TokenBurnTrack"),
                    )
                    .child(div().text_xs().text_color(muted).child("AI usage & cost")),
            )
    }

    fn render_sidebar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        let (bg, border, fg, muted, accent) = (
            t.sidebar,
            t.sidebar_border,
            t.sidebar_foreground,
            t.muted_foreground,
            t.sidebar_accent,
        );
        let nav = v_flex()
            .flex_1()
            .min_h_0()
            .p_3()
            .gap_1()
            .children(Page::ALL.into_iter().map(|page| {
                let active = page == self.page;
                h_flex()
                    .id(page.label())
                    .gap_2()
                    .items_center()
                    .px_3()
                    .py_1p5()
                    .rounded_md()
                    .text_sm()
                    .cursor_pointer()
                    .text_color(if active { fg } else { muted })
                    .when(active, |d| d.bg(accent).font_medium())
                    .hover(move |s| s.bg(accent).text_color(fg))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.page = page;
                        this.detail = None;
                        cx.notify();
                    }))
                    .child(Icon::new(page.icon()).size_4())
                    .child(page.label())
            }))
            .child(div().flex_1())
            .children(self.render_update(cx))
            .child(self.render_sync(cx))
            .child(
                h_flex()
                    .id("github-link")
                    .debug_selector(|| "github-link".into())
                    .gap_2()
                    .items_center()
                    .px_3()
                    .py_1p5()
                    .rounded_md()
                    .text_xs()
                    .cursor_pointer()
                    .text_color(muted)
                    .hover(move |s| s.bg(accent).text_color(fg))
                    .on_click(|_, _, cx| cx.open_url(REPO_URL))
                    .child(Icon::empty().path(crate::assets::GITHUB_ICON).size_3p5())
                    .child("GitHub"),
            );
        v_flex()
            .id("sidebar")
            .debug_selector(|| "sidebar".into())
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .flex_none()
            .bg(bg)
            .border_r_1()
            .border_color(border)
            .child(self.render_brand(window, cx))
            .child(nav)
    }

    fn render_update(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let update = self.app_state.read(cx).available_update.clone()?;
        let link = !tbt_core::sandbox::in_flatpak();
        Some(
            h_flex()
                .id("update-available")
                .debug_selector(|| "update-available".into())
                .gap_2()
                .items_center()
                .pl_3()
                .pr_1()
                .py_1()
                .rounded_md()
                .text_xs()
                .bg(gpui::rgba(UPDATE_BG))
                .text_color(gpui::rgb(UPDATE_FG))
                .when(link, |d| {
                    let url = update.url.clone();
                    d.cursor_pointer()
                        .hover(|s| s.bg(gpui::rgba(UPDATE_BG_HOVER)))
                        .on_click(move |_, _, cx| cx.open_url(&url))
                })
                .child(Icon::new(IconName::ArrowUp).size_3p5())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(format!("Update to {}", update.version)),
                )
                .child(
                    Button::new("dismiss-update")
                        .debug_selector(|| "dismiss-update".into())
                        .flex_none()
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.app_state.update(cx, |s, cx| {
                                s.available_update = None;
                                cx.notify();
                            });
                        })),
                ),
        )
    }

    fn render_sync(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.app_state.read(cx);
        let t = cx.theme();
        let now = Timestamp::now();
        let color = if state.sync_failed() {
            t.danger
        } else {
            t.muted_foreground
        };
        let status = div()
            .id("sync-status")
            .debug_selector(|| "sync-status".into())
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .text_xs()
            .text_color(color)
            .child(state.sync_status(now))
            .when_some(state.sync_tooltip(now), |d, tip| {
                d.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
            });
        let sync_now = Button::new("sync-now")
            .debug_selector(|| "sync-now".into())
            .flex_none()
            .small()
            .primary()
            .loading(state.syncing || state.daemon_busy)
            .disabled(!state.sync_available)
            .when(!state.sync_available, |b| {
                b.tooltip("Sync is off: no collector is available")
            })
            .label("Sync now")
            .on_click(cx.listener(|this, _, _, cx| this.sync_now(cx)));
        let Some(error) = state.failed_sync_error().map(str::to_owned) else {
            return h_flex()
                .id("sidebar-sync")
                .gap_2()
                .items_center()
                .px_3()
                .py_1p5()
                .child(status)
                .child(sync_now)
                .into_any_element();
        };
        let copy = Button::new("copy-sync-error")
            .debug_selector(|| "copy-sync-error".into())
            .flex_none()
            .ghost()
            .xsmall()
            .icon(IconName::Copy)
            .tooltip("Copy error")
            .on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(error.clone()));
            });
        v_flex()
            .id("sidebar-sync")
            .gap_1()
            .px_3()
            .py_1p5()
            .child(h_flex().gap_1().items_center().child(status).child(copy))
            .child(h_flex().justify_end().child(sync_now))
            .into_any_element()
    }

    fn render_metric_toggle(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.detail.is_some() {
            return None;
        }
        let current = match self.page {
            Page::Dashboard | Page::Projects => self.metric,
            _ => return None,
        };
        Some(
            h_flex()
                .id("dashboard-metric")
                .debug_selector(|| "dashboard-metric".into())
                .flex_none()
                .gap_1()
                .children(Metric::ALL.into_iter().map(|m| {
                    Button::new(SharedString::from(format!(
                        "dashboard-metric-{}",
                        m.label()
                    )))
                    .small()
                    .ghost()
                    .selected(current == m)
                    .label(m.label())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(d) = &this.dashboard {
                            d.update(cx, |d, cx| d.set_metric(m, cx));
                        }
                        if let Some(p) = &this.projects {
                            p.update(cx, |p, cx| p.set_metric(m, cx));
                        }
                        this.remember_metric(m, cx);
                        cx.notify();
                    }))
                })),
        )
    }

    fn chip(
        &self,
        id: SharedString,
        label: String,
        color: Option<Hsla>,
        selected: bool,
        harness: Option<HarnessId>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = cx.theme();
        let (fg, muted, border, sel) = (
            t.foreground,
            t.muted_foreground,
            t.border,
            t.secondary_active,
        );
        let state = self.app_state.clone();
        let selector = id.to_string();
        h_flex()
            .id(id)
            .debug_selector(move || selector)
            .gap_1p5()
            .items_center()
            .px_2p5()
            .h(px(26.))
            .rounded_md()
            .border_1()
            .border_color(border)
            .text_xs()
            .cursor_pointer()
            .text_color(if selected { fg } else { muted })
            .when(selected, |d| d.bg(sel))
            .hover(move |s| s.text_color(fg))
            .when_some(color, |d, c| {
                d.child(div().size(px(8.)).rounded_full().bg(if selected {
                    c
                } else {
                    c.opacity(0.45)
                }))
            })
            .child(label)
            .on_click(move |_, _, cx| {
                state.update(cx, |s, cx| s.change_harness(harness.as_ref(), cx));
            })
    }

    fn render_harness_menu(
        &self,
        state: &AppState,
        top: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = cx.theme();
        let (fg, muted, hover) = (t.foreground, t.muted_foreground, t.secondary_hover);
        let hidden = state
            .harnesses
            .iter()
            .skip(top)
            .filter(|h| state.is_selected(&h.id))
            .count();
        let label = if hidden > 0 {
            format!("More · {hidden}")
        } else {
            "More".to_owned()
        };
        let rows = state.harnesses.iter().map(|h| {
            let selected = state.is_selected(&h.id);
            let color = harness_color(&h.id);
            let id = h.id.clone();
            let app_state = self.app_state.clone();
            let selector = format!("harness-menu-{}", h.id);
            h_flex()
                .id(SharedString::from(selector.clone()))
                .debug_selector(move || selector)
                .gap_2()
                .items_center()
                .px_2()
                .py_1()
                .rounded_md()
                .text_xs()
                .cursor_pointer()
                .text_color(if selected { fg } else { muted })
                .hover(move |s| s.bg(hover).text_color(fg))
                .child(div().size(px(8.)).rounded_full().bg(if selected {
                    color
                } else {
                    color.opacity(0.45)
                }))
                .child(div().flex_1().child(harness_label(&h.id)))
                .child(
                    div()
                        .w(px(14.))
                        .when(selected, |d| d.child(Icon::new(IconName::Check).size_3p5())),
                )
                .on_click(move |_, _, cx| {
                    app_state.update(cx, |s, cx| s.change_harness(Some(&id), cx));
                })
        });
        Popover::new("harness-menu-popover")
            .trigger(
                Button::new("harness-menu")
                    .debug_selector(|| "harness-menu".into())
                    .small()
                    .outline()
                    .selected(hidden > 0)
                    .dropdown_caret(true)
                    .label(label),
            )
            .p_1()
            .child(v_flex().min_w(px(180.)).gap_0p5().children(rows))
    }

    fn render_resolution_menu(&self, state: &AppState) -> AnyElement {
        let button = Button::new("resolution-menu")
            .debug_selector(|| "resolution-menu".into())
            .small()
            .ghost()
            .dropdown_caret(true)
            .tooltip("Chart resolution");
        let current = state.resolution();
        let options = state.range.resolutions();
        let app_state = self.app_state.downgrade();
        button
            .label(current.short_label())
            .disabled(options.len() < 2)
            .dropdown_menu(move |mut menu, _, _| {
                for &r in options {
                    let app_state = app_state.clone();
                    menu = menu.item(
                        PopupMenuItem::new(r.label())
                            .checked(r == current)
                            .on_click(move |_, _, cx| {
                                app_state
                                    .update(cx, |s, cx| s.change_resolution(r, cx))
                                    .ok();
                            }),
                    );
                }
                menu
            })
            .into_any_element()
    }

    fn render_top_bar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.app_state.read(cx).clone();
        let t = cx.theme();
        let border = t.border;
        let (now, tz) = (Timestamp::now(), state.tz());
        let step = |id: &'static str, icon: IconName, steps: i64, disabled: bool| {
            let app_state = self.app_state.clone();
            Button::new(id)
                .small()
                .ghost()
                .icon(icon)
                .disabled(disabled)
                .on_click(move |_, _, cx| {
                    app_state.update(cx, |s, cx| {
                        if let Some(r) = s.range.shift(steps, Timestamp::now(), &s.tz()) {
                            s.change_range(r, cx);
                        }
                    });
                })
        };
        let ranges = h_flex()
            .id("date-ranges")
            .debug_selector(|| "date-ranges".into())
            .gap_1()
            .child(step("range-prev", IconName::ChevronLeft, -1, false))
            .children(DateRange::PRESETS.into_iter().map(|r| {
                let app_state = self.app_state.clone();
                Button::new(SharedString::from(format!("range-{}", r.label())))
                    .small()
                    .ghost()
                    .selected(state.range == r)
                    .label(r.label())
                    .on_click(move |_, _, cx| {
                        app_state.update(cx, |s, cx| s.change_range(r, cx));
                    })
            }))
            .child(self.render_custom_range(&state, cx))
            .child(step(
                "range-next",
                IconName::ChevronRight,
                1,
                state.range.shift(1, now, &tz).is_none(),
            ))
            .child(self.render_resolution_menu(&state));
        let mut chips = vec![
            self.chip(
                "harness-all".into(),
                "All".into(),
                None,
                state.is_all(),
                None,
                cx,
            )
            .into_any_element(),
        ];
        let top = if window.viewport_size().width < px(NARROW_WINDOW) {
            NARROW_TOP_HARNESSES
        } else {
            TOP_HARNESSES
        };
        for h in state.harnesses.iter().take(top) {
            chips.push(
                self.chip(
                    format!("harness-{}", h.id).into(),
                    harness_label(&h.id),
                    Some(harness_color(&h.id)),
                    state.is_selected(&h.id),
                    Some(h.id.clone()),
                    cx,
                )
                .into_any_element(),
            );
        }
        if state.harnesses.len() > top {
            chips.push(self.render_harness_menu(&state, top, cx).into_any_element());
        }
        let filters_apply = match (self.page, &self.settings) {
            (Page::Settings, Some(settings)) => settings.read(cx).uses_filters(),
            (page, _) => page.uses_filters(),
        };
        h_flex()
            .w_full()
            .flex_none()
            .h(px(TOP_BAR_HEIGHT))
            .px_4()
            .gap_4()
            .items_center()
            .border_b_1()
            .border_color(border)
            .child(
                h_flex()
                    .flex_1()
                    .flex_basis(px(0.))
                    .items_center()
                    .when(!filters_apply, |d| d.opacity(0.4))
                    .child(ranges),
            )
            .child(
                h_flex()
                    .id("harness-chips")
                    .debug_selector(|| "harness-chips".into())
                    .flex_none()
                    .gap_1p5()
                    .items_center()
                    .when(!filters_apply, |d| d.opacity(0.4))
                    .children(chips),
            )
            .child(
                h_flex()
                    .flex_1()
                    .flex_basis(px(0.))
                    .gap_4()
                    .items_center()
                    .justify_end()
                    .children(self.render_metric_toggle(cx)),
            )
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = match &self.detail {
            Some((_, view)) => view.clone(),
            None => self.view(self.page, window, cx),
        };
        let t = cx.theme();
        let (bg, fg) = (t.background, t.foreground);
        h_flex()
            .size_full()
            .bg(bg)
            .text_color(fg)
            .child(self.render_sidebar(window, cx))
            .child(
                v_flex()
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .children(self.render_title_bar(window, cx))
                    .child(self.render_top_bar(window, cx))
                    .child(div().flex_1().min_h_0().child(page)),
            )
    }
}

pub fn open_main_window(shared: Shared, start: Page, cx: &mut App) -> anyhow::Result<()> {
    use gpui::{Bounds, WindowBounds, WindowOptions};
    let db_path = shared.data.db_path();
    let state_path = db_path.as_deref().and_then(window_state::path_for_db);
    let ui_state_path = db_path.as_deref().and_then(ui_state::path_for_db);
    let restored = state_path
        .as_deref()
        .and_then(window_state::load)
        .and_then(|s| window_state::resolve(&s, &window_state::displays(cx)));
    let (window_bounds, display_id) = match restored {
        Some((bounds, display)) => (bounds, Some(display)),
        None => (
            WindowBounds::Windowed(Bounds::centered(None, initial_window_size(cx), cx)),
            None,
        ),
    };
    cx.open_window(
        WindowOptions {
            window_bounds: Some(window_bounds),
            display_id,
            app_id: Some(tbt_core::APP_ID.into()),
            titlebar: Some(gpui::TitlebarOptions {
                title: Some("TokenBurnTrack".into()),
                appears_transparent: true,
                ..Default::default()
            }),
            window_decorations: Some(gpui::WindowDecorations::Client),
            ..Default::default()
        },
        |window, cx| {
            let view = cx.new(|cx| Workspace::with_shared(shared, start, window, cx));
            if let Some(path) = state_path {
                view.update(cx, |this, cx| this.persist_window_state(path, window, cx));
            }
            if let Some(path) = ui_state_path {
                view.update(cx, |this, cx| this.restore_ui_state(path, cx));
            }
            cx.new(|cx| gpui_component::Root::new(view, window, cx))
        },
    )?;
    cx.activate(true);
    Ok(())
}

fn initial_window_size(cx: &App) -> gpui::Size<gpui::Pixels> {
    let screen = cx.primary_display().map(|d| d.bounds().size).or_else(|| {
        cx.displays()
            .iter()
            .map(|d| d.bounds().size)
            .max_by(|a, b| area(a).total_cmp(&area(b)))
    });
    window_size_for(screen)
}

pub fn window_size_for(screen: Option<gpui::Size<gpui::Pixels>>) -> gpui::Size<gpui::Pixels> {
    let (w, h) = (px(1600.), px(1040.));
    match screen {
        Some(s) => gpui::size(w.min(s.width * 0.9), h.min(s.height * 0.9)),
        None => gpui::size(w, h),
    }
}

fn area(s: &gpui::Size<gpui::Pixels>) -> f32 {
    s.width.as_f32() * s.height.as_f32()
}

fn until_next_day(tz: &jiff::tz::TimeZone) -> std::time::Duration {
    let now = Timestamp::now();
    let next = DateRange::Today.time_range(now, tz).end;
    let secs = next.duration_since(now).as_secs().max(0) as u64;
    std::time::Duration::from_secs(secs + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::{self, MockData};
    use gpui::{Modifiers, TestAppContext, VisualTestContext, point};

    #[gpui::test]
    fn top_bar_metric_toggle_switches_the_dashboard(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let mut workspace = None;
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                let data = Arc::new(MockData::new(7, data::now()));
                let view = cx
                    .new(|cx| Workspace::new(data, SyncSource::Mock, Page::Dashboard, window, cx));
                workspace = Some(view.clone());
                cx.new(|cx| gpui_component::Root::new(view, window, cx))
            })
            .unwrap()
        });
        let workspace = workspace.unwrap();
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let metric = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                workspace
                    .read(cx)
                    .dashboard
                    .as_ref()
                    .map(|d| d.read(cx).metric())
            })
        };
        assert_eq!(metric(&mut cx), Some(Metric::Cost));

        let toggle = cx.debug_bounds("dashboard-metric").unwrap();
        let tokens = point(toggle.right() - px(12.), toggle.center().y);
        cx.simulate_click(tokens, Modifiers::default());
        assert_eq!(metric(&mut cx), Some(Metric::Tokens));
    }

    #[gpui::test]
    fn top_bar_metric_toggle_switches_projects(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let mut workspace = None;
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                let data = Arc::new(MockData::new(7, data::now()));
                let view =
                    cx.new(|cx| Workspace::new(data, SyncSource::Mock, Page::Projects, window, cx));
                workspace = Some(view.clone());
                cx.new(|cx| gpui_component::Root::new(view, window, cx))
            })
            .unwrap()
        });
        let workspace = workspace.unwrap();
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let metric = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                workspace
                    .read(cx)
                    .projects
                    .as_ref()
                    .map(|p| p.read(cx).metric())
            })
        };
        assert_eq!(metric(&mut cx), Some(Metric::Cost));

        let toggle = cx.debug_bounds("dashboard-metric").unwrap();
        let tokens = point(toggle.right() - px(12.), toggle.center().y);
        cx.simulate_click(tokens, Modifiers::default());
        assert_eq!(metric(&mut cx), Some(Metric::Tokens));
    }

    #[gpui::test]
    async fn remembers_the_last_metric(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ui_state.json");
        ui_state::save(
            &path,
            &ui_state::UiState {
                metric: Metric::Tokens,
                resolution: Resolution::Min10,
                long_resolution: Some(Resolution::Hour12),
            },
        )
        .unwrap();
        let mut workspace = None;
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                let data = Arc::new(MockData::new(7, data::now()));
                let view = cx
                    .new(|cx| Workspace::new(data, SyncSource::Mock, Page::Dashboard, window, cx));
                view.update(cx, |this, cx| this.restore_ui_state(path.clone(), cx));
                workspace = Some(view.clone());
                cx.new(|cx| gpui_component::Root::new(view, window, cx))
            })
            .unwrap()
        });
        let workspace = workspace.unwrap();
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let dashboard = cx.update(|_, cx| {
            workspace
                .read(cx)
                .dashboard
                .as_ref()
                .map(|d| d.read(cx).metric())
        });
        assert_eq!(dashboard, Some(Metric::Tokens));

        let toggle = cx.debug_bounds("dashboard-metric").unwrap();
        let cost = point(toggle.left() + px(12.), toggle.center().y);
        cx.simulate_click(cost, Modifiers::default());
        let task = cx.update(|_, cx| workspace.update(cx, |w, _| w.ui_save.take()));
        task.unwrap().await;
        assert_eq!(
            ui_state::load(&path),
            ui_state::UiState {
                metric: Metric::Cost,
                resolution: Resolution::Min10,
                long_resolution: Some(Resolution::Hour12),
            }
        );

        let resolution = cx.update(|_, cx| workspace.read(cx).app_state.read(cx).resolution());
        assert_eq!(resolution, Resolution::Hour12);
        assert!(cx.debug_bounds("resolution-menu").is_some());
        cx.update(|_, cx| {
            let app_state = workspace.read(cx).app_state.clone();
            app_state.update(cx, |s, cx| s.change_resolution(Resolution::Hour3, cx));
        });
        let task = cx.update(|_, cx| workspace.update(cx, |w, _| w.ui_save.take()));
        task.unwrap().await;
        let saved = ui_state::load(&path);
        assert_eq!(saved.resolution, Resolution::Min10);
        assert_eq!(saved.long_resolution, Some(Resolution::Hour3));

        cx.update(|window, cx| {
            workspace.update(cx, |w, cx| {
                w.page = Page::Projects;
                cx.notify();
            });
            window.draw(cx).clear(cx);
        });
        let projects = cx.update(|_, cx| {
            workspace
                .read(cx)
                .projects
                .as_ref()
                .map(|p| p.read(cx).metric())
        });
        assert_eq!(projects, Some(Metric::Cost));
    }

    #[gpui::test]
    fn metric_toggle_is_shared_by_dashboard_and_projects(cx: &mut TestAppContext) {
        cx.update(gpui_component::init);
        let mut workspace = None;
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                let data = Arc::new(MockData::new(7, data::now()));
                let view = cx
                    .new(|cx| Workspace::new(data, SyncSource::Mock, Page::Dashboard, window, cx));
                workspace = Some(view.clone());
                cx.new(|cx| gpui_component::Root::new(view, window, cx))
            })
            .unwrap()
        });
        let workspace = workspace.unwrap();
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let show = |page: Page, cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                workspace.update(cx, |w, cx| {
                    w.page = page;
                    cx.notify();
                });
                window.draw(cx).clear(cx);
            });
        };
        let metrics = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                let w = workspace.read(cx);
                (
                    w.dashboard.as_ref().map(|d| d.read(cx).metric()),
                    w.projects.as_ref().map(|p| p.read(cx).metric()),
                )
            })
        };
        show(Page::Dashboard, &mut cx);
        show(Page::Projects, &mut cx);

        let toggle = cx.debug_bounds("dashboard-metric").unwrap();
        let tokens = point(toggle.right() - px(12.), toggle.center().y);
        cx.simulate_click(tokens, Modifiers::default());
        assert_eq!(
            metrics(&mut cx),
            (Some(Metric::Tokens), Some(Metric::Tokens))
        );

        show(Page::Dashboard, &mut cx);
        let toggle = cx.debug_bounds("dashboard-metric").unwrap();
        let cost = point(toggle.left() + px(12.), toggle.center().y);
        cx.simulate_click(cost, Modifiers::default());
        assert_eq!(metrics(&mut cx), (Some(Metric::Cost), Some(Metric::Cost)));
    }
}
