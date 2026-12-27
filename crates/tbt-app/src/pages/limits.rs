use std::collections::HashMap;
use std::sync::Arc;

use gpui::{
    AnyElement, App, Context, Entity, Hsla, IntoElement, ParentElement, Render, Styled,
    Subscription, Task, Window, div, hsla, prelude::*, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{ActiveTheme, Disableable, Sizable, StyledExt, h_flex, v_flex};
use jiff::{Timestamp, tz::TimeZone};
use tbt_core::{HarnessId, LimitStatus};
use tbt_store::{LimitCurrent, LimitRow, QueryFilter};

use super::{Loadable, spawn_load};
use crate::app_state::{AppState, AppStateEvent};
use crate::charts::format::{fmt_duration, fmt_pct};
use crate::charts::time::{bucket_index, bucket_labels, bucket_starts, bucket_title};
use crate::charts::{
    ChartMark, ChartTheme, Hover, LineChart, LineMode, Series, ValueKind, legend, line_chart,
};
use crate::data::{self, DataSource};
use crate::palette::{categorical, harness_color, harness_label};
use crate::statusline;
use crate::ui::{self, Col};

const HIT_COLOR: Hsla = hsla(0.0, 0.72, 0.55, 1.0);
const MARK_COLOR: Hsla = hsla(0.0, 0.0, 0.55, 1.0);

struct LimitPoint {
    at: Timestamp,
    used: Option<u16>,
    resets_at: Option<Timestamp>,
}

type LimitKey = (HarnessId, String, u32);

struct LimitsData {
    chart: Option<LineChart>,
    colors: HashMap<LimitKey, Hsla>,
    hits: Vec<LimitRow>,
    current: Vec<LimitCurrent>,
    capture_off: bool,
}

impl LimitsData {
    fn load(
        data: &dyn DataSource,
        filter: &QueryFilter,
        tz: &TimeZone,
        now: Timestamp,
    ) -> anyhow::Result<Self> {
        let rows = data.limit_series(filter)?;
        let current = data.limit_current(now)?;
        let hits: Vec<LimitRow> = rows
            .iter()
            .filter(|r| r.status == LimitStatus::Rejected)
            .cloned()
            .collect();
        let capture_off = !current
            .iter()
            .any(|c| c.harness == HarnessId::CLAUDE_CODE && c.status == LimitStatus::Ok);

        let starts = bucket_starts(filter.range, filter.bucket, tz);
        let mut groups: HashMap<LimitKey, Vec<&LimitRow>> = HashMap::new();
        for r in &rows {
            groups
                .entry((r.harness.clone(), r.limit_id.clone(), r.window_minutes))
                .or_default()
                .push(r);
        }
        let mut keys: Vec<_> = groups.keys().cloned().collect();
        keys.sort();

        let mut series = Vec::new();
        let mut colors = HashMap::new();
        let mut marks: Vec<ChartMark> = Vec::new();
        for key in &keys {
            let group = &groups[key];
            let first = group[0];
            let rejected: Vec<Timestamp> = group
                .iter()
                .filter(|r| r.status == LimitStatus::Rejected)
                .map(|r| r.first_seen)
                .collect();
            marks.extend(hit_marks(&starts, &rejected));
            let mut points: Vec<LimitPoint> = group
                .iter()
                .filter(|r| r.status == LimitStatus::Ok)
                .map(|r| LimitPoint {
                    at: r.first_seen,
                    used: r.used_bp,
                    resets_at: r.resets_at,
                })
                .collect();
            if points.is_empty() {
                continue;
            }
            points.sort_by_key(|p| p.at);
            let (values, resets) = series_for_window(&points, &starts, filter.range.end, now);
            let name = format!(
                "{} · {}",
                harness_label(&first.harness),
                window_label(&first.limit_id, first.window_minutes)
            );
            let color = categorical(series.len());
            colors.insert(key.clone(), color);
            series.push(Series {
                name: name.into(),
                color,
                values,
            });
            for (bucket, offset) in resets {
                marks.push(ChartMark {
                    bucket,
                    offset,
                    color: MARK_COLOR,
                    dashed: true,
                });
            }
        }

        let chart = if series.is_empty() || starts.is_empty() {
            None
        } else {
            Some(LineChart {
                labels: bucket_labels(&starts, filter.range, filter.bucket, tz)
                    .into_iter()
                    .map(Into::into)
                    .collect(),
                titles: starts
                    .iter()
                    .map(|t| bucket_title(*t, filter.bucket, tz).into())
                    .collect(),
                series,
                kind: ValueKind::Percent,
                mode: LineMode::Step,
                fixed_max: Some(100.0),
                marks,
            })
        };

        Ok(LimitsData {
            chart,
            colors,
            hits,
            current,
            capture_off,
        })
    }
}

fn series_for_window(
    points: &[LimitPoint],
    starts: &[Timestamp],
    end: Timestamp,
    now: Timestamp,
) -> (Vec<f64>, Vec<(usize, f64)>) {
    let pct = |p: &LimitPoint| f64::from(p.used.unwrap_or(0)) / 100.0;
    let values = starts
        .iter()
        .enumerate()
        .map(|(k, &lo)| {
            let hi = starts.get(k + 1).copied().unwrap_or(end);
            let held = points
                .iter()
                .rfind(|p| p.at <= lo)
                .filter(|p| p.resets_at.is_none_or(|r| r > lo))
                .map_or(0.0, pct);
            points
                .iter()
                .filter(|p| p.at > lo && p.at < hi)
                .map(pct)
                .fold(held, f64::max)
        })
        .collect();
    let mut resets: Vec<(usize, f64)> = Vec::new();
    for (i, p) in points.iter().enumerate() {
        let Some(r) = p.resets_at.filter(|r| *r <= now && *r < end) else {
            continue;
        };
        if points.get(i + 1).is_some_and(|n| n.resets_at == Some(r)) {
            continue;
        }
        if let Some(bucket) = bucket_index(starts, r) {
            let mark = (bucket, offset_in_bucket(starts, bucket, r));
            if !resets.contains(&mark) {
                resets.push(mark);
            }
        }
    }
    (values, resets)
}

fn hit_marks(starts: &[Timestamp], rejected: &[Timestamp]) -> Vec<ChartMark> {
    rejected
        .iter()
        .filter_map(|&ts| {
            let bucket = bucket_index(starts, ts)?;
            Some(ChartMark {
                bucket,
                offset: offset_in_bucket(starts, bucket, ts),
                color: HIT_COLOR,
                dashed: false,
            })
        })
        .collect()
}

fn offset_in_bucket(starts: &[Timestamp], bucket: usize, ts: Timestamp) -> f64 {
    let start = starts[bucket];
    let width = if bucket + 1 < starts.len() {
        starts[bucket + 1].as_second() - start.as_second()
    } else if bucket > 0 {
        start.as_second() - starts[bucket - 1].as_second()
    } else {
        3600
    };
    let width = width.max(1) as f64;
    (((ts.as_second() - start.as_second()) as f64) / width).clamp(0.0, 1.0)
}

fn window_label(limit_id: &str, window_minutes: u32) -> String {
    match window_minutes {
        0 => limit_id
            .split_once(':')
            .map(|(_, rest)| rest.replace('_', " "))
            .unwrap_or_else(|| limit_id.to_owned()),
        10_080 => "weekly".to_owned(),
        m if m % 1440 == 0 => format!("{}-day", m / 1440),
        m if m % 60 == 0 => format!("{}-hour", m / 60),
        m => format!("{m}-min"),
    }
}

fn fmt_local(ts: Timestamp, tz: &TimeZone) -> String {
    ts.to_zoned_datetime(tz.clone())
        .strftime("%b %-d, %H:%M")
        .to_string()
}

pub struct LimitsPage {
    app_state: Entity<AppState>,
    data: Arc<dyn DataSource>,
    state: Loadable<LimitsData>,
    hover: Hover,
    capture_pending: bool,
    capture_error: Option<String>,
    _load: Task<()>,
    _capture: Task<()>,
    _subscription: Subscription,
}

impl LimitsPage {
    pub fn new(
        app_state: Entity<AppState>,
        data: Arc<dyn DataSource>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscription = cx.subscribe(&app_state, |this, _, ev: &AppStateEvent, cx| match ev {
            AppStateEvent::FiltersChanged
            | AppStateEvent::DataChanged
            | AppStateEvent::ResolutionChanged => this.reload(cx),
            _ => {}
        });
        let mut page = LimitsPage {
            app_state,
            data,
            state: Loadable::Loading,
            hover: Hover::default(),
            capture_pending: false,
            capture_error: None,
            _load: Task::ready(()),
            _capture: Task::ready(()),
            _subscription: subscription,
        };
        page.reload(cx);
        page
    }

    fn turn_on_capture(&mut self, cx: &mut Context<Self>) {
        self.capture_pending = true;
        self.capture_error = None;
        cx.notify();
        self._capture = cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { crate::statusline::set_capture(true) })
                .await;
            this.update(cx, |this, cx| {
                this.capture_pending = false;
                this.capture_error = result.err().map(|e| format!("{e:#}"));
                this.reload(cx);
            })
            .ok();
        });
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        let data = Arc::clone(&self.data);
        let now = data::now();
        let filter = self.app_state.read(cx).query_filter(now);
        let tz = self.app_state.read(cx).tz();
        self._load = spawn_load(
            cx,
            move || LimitsData::load(&*data, &filter, &tz, now),
            |this, state, _| this.state = state,
        );
    }
}

impl Render for LimitsPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match &self.state {
            Loadable::Loading => ui::status_message("Loading…", cx),
            Loadable::Failed(e) => ui::status_message(format!("Could not load: {e}"), cx),
            Loadable::Ready(d) => self.render_ready(d, cx),
        };
        ui::page_scroll("limits-scroll", body)
    }
}

impl LimitsPage {
    fn render_capture_off_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = statusline::capture_installed();
        let text = if on {
            "Capture is on. Claude Code's 5-hour and weekly limits appear after its next reply and the next sync."
        } else {
            "Claude Code reports its 5-hour and weekly limits only to its status line. Turning capture on adds TokenBurnTrack to that status line in ~/.claude/settings.json; the status line you have now keeps showing."
        };
        ui::card("Claude Code limits are not recorded yet", cx)
            .min_w(px(320.))
            .max_w(px(560.))
            .child(ui::muted_text(text, cx))
            .children(self.capture_error.as_ref().map(|e| {
                div()
                    .text_sm()
                    .text_color(cx.theme().danger)
                    .child(format!("Could not turn capture on: {e}"))
            }))
            .when(!on, |card| {
                card.child(
                    h_flex().child(
                        Button::new("limits-capture-on")
                            .small()
                            .primary()
                            .disabled(self.capture_pending)
                            .label(if self.capture_pending {
                                "Turning on…"
                            } else {
                                "Turn on capture"
                            })
                            .on_click(cx.listener(|this, _, _, cx| this.turn_on_capture(cx))),
                    ),
                )
            })
            .into_any_element()
    }

    fn render_ready(&self, d: &LimitsData, cx: &mut Context<Self>) -> AnyElement {
        let tz = self.app_state.read(cx).tz();
        let now = data::now();
        let theme = ChartTheme::from_cx(cx);

        let mut now_cards: Vec<AnyElement> = Vec::new();
        let mut current = d.current.clone();
        current.sort_by(|a, b| {
            a.harness
                .cmp(&b.harness)
                .then_with(|| a.limit_id.cmp(&b.limit_id))
        });
        for c in &current {
            let color = d
                .colors
                .get(&(c.harness.clone(), c.limit_id.clone(), c.window_minutes))
                .copied()
                .unwrap_or_else(|| harness_color(&c.harness));
            now_cards.push(render_now_card(c, color, &tz, now, cx));
        }
        if d.capture_off {
            now_cards.push(self.render_capture_off_card(cx));
        }

        let mut sections: Vec<AnyElement> = Vec::new();
        if !now_cards.is_empty() {
            sections.push(
                ui::card("Now", cx)
                    .child(h_flex().flex_wrap().gap_3().children(now_cards))
                    .into_any_element(),
            );
        }
        if let Some(chart) = &d.chart {
            let chart = chart.clone();
            sections.push(
                ui::card("% used over time", cx)
                    .child(legend(
                        chart.series.iter().map(|s| (s.name.clone(), s.color)),
                        cx.theme().muted_foreground,
                    ))
                    .child(
                        line_chart(chart, self.hover.clone(), theme)
                            .w_full()
                            .h(px(220.)),
                    )
                    .into_any_element(),
            );
        }
        if !d.hits.is_empty() {
            sections.push(render_hits(&d.hits, &tz, cx));
        }

        if sections.is_empty() {
            return ui::status_message(
                "No usage limits yet. They appear once Claude Code or Codex reports them.",
                cx,
            )
            .into_any_element();
        }
        v_flex().gap_3().children(sections).into_any_element()
    }
}

fn shown_used_bp(used_bp: Option<u16>, status: LimitStatus) -> Option<u16> {
    match status {
        LimitStatus::Rejected => Some(10_000),
        LimitStatus::Ok => used_bp,
    }
}

fn render_now_card(
    c: &LimitCurrent,
    color: Hsla,
    tz: &TimeZone,
    now: Timestamp,
    cx: &App,
) -> AnyElement {
    let t = cx.theme();
    let title = format!(
        "{} · {}",
        harness_label(&c.harness),
        window_label(&c.limit_id, c.window_minutes)
    );
    let used_bp = shown_used_bp(c.used_bp, c.status);
    let percent = used_bp
        .map(|u| fmt_pct(u as f64 / 10_000.0))
        .unwrap_or_else(|| "–".into());
    let reset = match (c.resets_at, c.stale) {
        (Some(r), true) => format!("reset at {} · no data since", fmt_local(r, tz)),
        (Some(r), false) => {
            let secs = (r.as_second() - now.as_second()).max(0) as u64;
            if secs < 86_400 {
                format!("resets in {}", fmt_duration(secs))
            } else {
                format!("resets {}", fmt_local(r, tz))
            }
        }
        (None, _) => "reset time unknown".to_owned(),
    };
    ui::card(title, cx)
        .min_w(px(230.))
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(div().flex_1().text_sm().font_semibold().child(percent))
                .child(div().text_xs().text_color(t.muted_foreground).child(reset)),
        )
        .child(
            v_flex()
                .gap_1()
                .child(ui::bar_cell(
                    used_bp.unwrap_or(0) as f64 / 10_000.0,
                    color,
                    t.border.opacity(0.4),
                ))
                .when(c.status == LimitStatus::Rejected, |d| {
                    d.child(
                        div()
                            .text_xs()
                            .text_color(t.danger)
                            .child("last request rejected"),
                    )
                }),
        )
        .into_any_element()
}

fn render_hits(hits: &[LimitRow], tz: &TimeZone, cx: &App) -> AnyElement {
    let cols = [
        Col::fixed("When", 150.),
        Col::flex("Harness"),
        Col::flex("Window"),
        Col::flex("Reset at"),
    ];
    let rows: Vec<Vec<AnyElement>> = hits
        .iter()
        .map(|h| {
            vec![
                fmt_local(h.first_seen, tz).into_any_element(),
                harness_label(&h.harness).into_any_element(),
                window_label(&h.limit_id, h.window_minutes).into_any_element(),
                h.resets_at
                    .map(|r| fmt_local(r, tz))
                    .unwrap_or_else(|| "–".into())
                    .into_any_element(),
            ]
        })
        .collect();
    ui::card("Limit hits", cx)
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child("Requests Claude Code rejected as over the limit."),
        )
        .child(ui::table(&cols, rows, cx))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    fn point(at: &str, used: Option<u16>, resets_at: Option<&str>) -> LimitPoint {
        LimitPoint {
            at: ts(at),
            used,
            resets_at: resets_at.map(ts),
        }
    }

    #[test]
    fn a_rejected_limit_shows_as_full() {
        assert_eq!(shown_used_bp(None, LimitStatus::Rejected), Some(10_000));
        assert_eq!(shown_used_bp(Some(2300), LimitStatus::Ok), Some(2300));
        assert_eq!(shown_used_bp(None, LimitStatus::Ok), None);
    }

    #[test]
    fn window_labels() {
        assert_eq!(window_label("claude:five_hour", 300), "5-hour");
        assert_eq!(window_label("claude:seven_day", 10_080), "weekly");
        assert_eq!(window_label("claude:spend_weekly", 0), "spend weekly");
        assert_eq!(window_label("x:y", 45), "45-min");
        assert_eq!(window_label("codex:primary", 43_200), "30-day");
        assert_eq!(window_label("codex:primary", 120), "2-hour");
        assert_eq!(window_label("nocolon", 0), "nocolon");
    }

    fn hours(n: usize) -> Vec<Timestamp> {
        (0..n)
            .map(|h| ts(&format!("2026-01-01T{h:02}:00:00Z")))
            .collect()
    }

    #[test]
    fn buckets_show_the_highest_value_and_drop_after_reset() {
        let starts = hours(4);
        let points = vec![
            point(
                "2026-01-01T00:30:00Z",
                Some(5000),
                Some("2026-01-01T02:30:00Z"),
            ),
            point(
                "2026-01-01T03:15:00Z",
                Some(1000),
                Some("2026-01-01T05:15:00Z"),
            ),
        ];
        let (values, resets) = series_for_window(
            &points,
            &starts,
            ts("2026-01-01T04:00:00Z"),
            ts("2026-01-01T04:00:00Z"),
        );
        assert_eq!(values, vec![50.0, 50.0, 50.0, 10.0]);
        assert_eq!(resets, vec![(2, 0.5)]);
    }

    #[test]
    fn reset_inside_a_bucket_is_marked_once_and_future_resets_are_not() {
        let starts = hours(3);
        let points = vec![
            point(
                "2026-01-01T00:10:00Z",
                Some(2000),
                Some("2026-01-01T00:45:00Z"),
            ),
            point(
                "2026-01-01T00:30:00Z",
                Some(5000),
                Some("2026-01-01T00:45:00Z"),
            ),
            point(
                "2026-01-01T01:15:00Z",
                Some(1000),
                Some("2026-01-01T09:00:00Z"),
            ),
        ];
        let (values, resets) = series_for_window(
            &points,
            &starts,
            ts("2026-01-01T03:00:00Z"),
            ts("2026-01-01T03:00:00Z"),
        );
        assert_eq!(values, vec![50.0, 10.0, 10.0]);
        assert_eq!(resets, vec![(0, 0.75)]);
    }

    #[test]
    fn hit_marks_land_in_their_bucket() {
        let starts = vec![
            ts("2026-01-01T00:00:00Z"),
            ts("2026-01-01T01:00:00Z"),
            ts("2026-01-01T02:00:00Z"),
        ];
        let marks = hit_marks(
            &starts,
            &[ts("2026-01-01T01:20:00Z"), ts("2025-12-31T23:00:00Z")],
        );
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].bucket, 1);
        assert!(!marks[0].dashed);
        assert_eq!(marks[0].color, HIT_COLOR);
    }

    #[test]
    fn offset_clamps_to_the_bucket() {
        let starts = vec![ts("2026-01-01T00:00:00Z"), ts("2026-01-01T01:00:00Z")];
        assert_eq!(
            offset_in_bucket(&starts, 0, ts("2026-01-01T00:30:00Z")),
            0.5
        );
        assert_eq!(
            offset_in_bucket(&starts, 0, ts("2026-01-01T02:00:00Z")),
            1.0
        );
        assert_eq!(
            offset_in_bucket(&starts, 0, ts("2025-12-31T23:00:00Z")),
            0.0
        );
    }
}
