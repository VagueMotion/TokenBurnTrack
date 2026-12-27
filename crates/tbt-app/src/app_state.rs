use std::collections::BTreeSet;

use gpui::{Context, EventEmitter};
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, ToSpan};
use serde::{Deserialize, Serialize};
use tbt_core::{HarnessId, SessionId, TimeRange};
use tbt_store::{BucketSize, IngestRunSummary, QueryFilter};

use crate::charts::time::time_zone;
use crate::collector_bridge::SyncResult;

const STATUS_ERROR_CHARS: usize = 60;

pub const SHORT_RANGE_HOURS: i64 = 49;
const MAX_LONG_RANGE_BARS: i64 = 750;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateRange {
    Today,
    Last7Days,
    Last30Days,
    Last90Days,
    Custom(TimeRange),
}

impl DateRange {
    pub const PRESETS: [DateRange; 4] = [
        DateRange::Today,
        DateRange::Last7Days,
        DateRange::Last30Days,
        DateRange::Last90Days,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            DateRange::Today => "Today",
            DateRange::Last7Days => "7d",
            DateRange::Last30Days => "30d",
            DateRange::Last90Days => "90d",
            DateRange::Custom(_) => "Custom",
        }
    }

    pub fn time_range(&self, now: Timestamp, tz: &TimeZone) -> TimeRange {
        let days = match self {
            DateRange::Custom(r) => return *r,
            DateRange::Today => 1,
            DateRange::Last7Days => 7,
            DateRange::Last30Days => 30,
            DateRange::Last90Days => 90,
        };
        let today = now.to_zoned_datetime(tz.clone()).start_of_day();
        let Ok(today) = today else {
            return TimeRange::new(now - SignedDuration::from_hours(24 * days), now);
        };
        let end = today.checked_add(1.day()).unwrap_or_else(|_| today.clone());
        let start = end
            .checked_sub(days.days())
            .unwrap_or_else(|_| today.clone());
        TimeRange::new(start.timestamp(), end.timestamp())
    }

    pub fn from_days(first: Date, last: Date, tz: &TimeZone) -> Option<DateRange> {
        let (first, last) = if first <= last {
            (first, last)
        } else {
            (last, first)
        };
        let start = first.to_zoned_datetime(tz.clone()).ok()?;
        let end = last
            .checked_add(1.day())
            .ok()?
            .to_zoned_datetime(tz.clone())
            .ok()?;
        Some(DateRange::Custom(TimeRange::new(
            start.timestamp(),
            end.timestamp(),
        )))
    }

    pub fn custom_days(&self, tz: &TimeZone) -> Option<(Date, Date)> {
        let DateRange::Custom(r) = self else {
            return None;
        };
        let first = r.start.to_zoned_datetime(tz.clone()).date();
        let last = (r.end - SignedDuration::from_secs(1))
            .to_zoned_datetime(tz.clone())
            .date();
        Some((first, last.max(first)))
    }

    pub fn shift(&self, steps: i64, now: Timestamp, tz: &TimeZone) -> Option<DateRange> {
        let r = self.time_range(now, tz);
        let first = r.start.to_zoned_datetime(tz.clone()).date();
        let last = (r.end - SignedDuration::from_secs(1))
            .to_zoned_datetime(tz.clone())
            .date()
            .max(first);
        let len = first.until(last).ok()?.get_days() as i64;
        let today = now.to_zoned_datetime(tz.clone()).date();
        let mut new_last = last
            .checked_add((len + 1).checked_mul(steps)?.days())
            .ok()?;
        if new_last > today {
            new_last = today;
        }
        let new_first = new_last.checked_sub(len.days()).ok()?;
        if new_first == first {
            return None;
        }
        let shifted = DateRange::from_days(new_first, new_last, tz)?;
        let range = shifted.time_range(now, tz);
        Some(
            DateRange::PRESETS
                .into_iter()
                .find(|p| p.time_range(now, tz) == range)
                .unwrap_or(shifted),
        )
    }

    fn hours(&self) -> i64 {
        match self {
            DateRange::Today => 24,
            DateRange::Last7Days => 7 * 24,
            DateRange::Last30Days => 30 * 24,
            DateRange::Last90Days => 90 * 24,
            DateRange::Custom(r) => (r.duration().as_secs() + 3599) / 3600,
        }
    }

    pub fn is_short(&self) -> bool {
        self.hours() <= SHORT_RANGE_HOURS
    }

    pub fn resolutions(&self) -> &'static [Resolution] {
        if self.is_short() {
            return &Resolution::SHORT;
        }
        let hours = self.hours();
        let first = [1, 3, 6, 12]
            .iter()
            .position(|h| hours <= h * MAX_LONG_RANGE_BARS)
            .unwrap_or(Resolution::LONG.len() - 1);
        &Resolution::LONG[first..]
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Resolution {
    #[serde(rename = "1m")]
    Min1,
    #[serde(rename = "5m")]
    Min5,
    #[serde(rename = "10m")]
    Min10,
    #[serde(rename = "15m")]
    Min15,
    #[serde(rename = "30m")]
    Min30,
    #[default]
    #[serde(rename = "1h")]
    Hour,
    #[serde(rename = "3h")]
    Hour3,
    #[serde(rename = "6h")]
    Hour6,
    #[serde(rename = "12h")]
    Hour12,
    #[serde(rename = "1d")]
    Day,
}

impl Resolution {
    pub const SHORT: [Resolution; 6] = [
        Resolution::Min1,
        Resolution::Min5,
        Resolution::Min10,
        Resolution::Min15,
        Resolution::Min30,
        Resolution::Hour,
    ];

    pub const LONG: [Resolution; 5] = [
        Resolution::Hour,
        Resolution::Hour3,
        Resolution::Hour6,
        Resolution::Hour12,
        Resolution::Day,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Resolution::Min1 => "1 min",
            Resolution::Min5 => "5 min",
            Resolution::Min10 => "10 min",
            Resolution::Min15 => "15 min",
            Resolution::Min30 => "30 min",
            Resolution::Hour => "1 hour",
            Resolution::Hour3 => "3 hours",
            Resolution::Hour6 => "6 hours",
            Resolution::Hour12 => "12 hours",
            Resolution::Day => "1 day",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Resolution::Min1 => "1m",
            Resolution::Min5 => "5m",
            Resolution::Min10 => "10m",
            Resolution::Min15 => "15m",
            Resolution::Min30 => "30m",
            Resolution::Hour => "1h",
            Resolution::Hour3 => "3h",
            Resolution::Hour6 => "6h",
            Resolution::Hour12 => "12h",
            Resolution::Day => "1d",
        }
    }

    pub fn bucket(self) -> BucketSize {
        match self {
            Resolution::Min1 => BucketSize::Minutes(1),
            Resolution::Min5 => BucketSize::Minutes(5),
            Resolution::Min10 => BucketSize::Minutes(10),
            Resolution::Min15 => BucketSize::Minutes(15),
            Resolution::Min30 => BucketSize::Minutes(30),
            Resolution::Hour => BucketSize::Hour,
            Resolution::Hour3 => BucketSize::Hours(3),
            Resolution::Hour6 => BucketSize::Hours(6),
            Resolution::Hour12 => BucketSize::Hours(12),
            Resolution::Day => BucketSize::Day,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessOption {
    pub id: HarnessId,
    pub name: String,
    pub events: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastSync {
    pub finished_at: Timestamp,
    pub events_new: u64,
    pub error: Option<String>,
}

impl LastSync {
    pub fn from_run(run: &IngestRunSummary) -> Option<LastSync> {
        Some(LastSync {
            finished_at: run.finished_at?,
            events_new: run.stats.events_new,
            error: run.error.clone(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppStateEvent {
    FiltersChanged,
    ResolutionChanged,
    DataChanged,
    OpenSession(SessionId),
    CloseSession,
    OpenSettings,
}

#[derive(Debug, Clone)]
pub struct AppState {
    pub range: DateRange,
    pub short_resolution: Resolution,
    pub long_resolution: Resolution,
    pub selected: BTreeSet<HarnessId>,
    pub harnesses: Vec<HarnessOption>,
    pub time_zone: String,
    pub syncing: bool,
    pub daemon_busy: bool,
    pub sync_available: bool,
    pub sync_error: Option<String>,
    pub last_sync: Option<LastSync>,
    pub available_update: Option<crate::update::Update>,
}

impl EventEmitter<AppStateEvent> for AppState {}

impl Default for AppState {
    fn default() -> Self {
        AppState::new(TimeZone::system().iana_name().unwrap_or("UTC").to_owned())
    }
}

impl AppState {
    pub fn new(time_zone: String) -> Self {
        AppState {
            range: DateRange::Last7Days,
            short_resolution: Resolution::Hour,
            long_resolution: Resolution::Day,
            selected: BTreeSet::new(),
            harnesses: Vec::new(),
            time_zone,
            syncing: false,
            daemon_busy: false,
            sync_available: false,
            sync_error: None,
            last_sync: None,
            available_update: None,
        }
    }

    pub fn tz(&self) -> TimeZone {
        time_zone(&self.time_zone)
    }

    pub fn query_filter(&self, now: Timestamp) -> QueryFilter {
        let bucket = self.resolution().bucket();
        let mut f = QueryFilter::new(self.range.time_range(now, &self.tz()), bucket);
        f.harnesses = self.selected.iter().cloned().collect();
        f.time_zone = self.time_zone.clone();
        f
    }

    pub fn is_all(&self) -> bool {
        self.selected.is_empty()
    }

    pub fn is_selected(&self, id: &HarnessId) -> bool {
        self.selected.contains(id)
    }

    pub fn set_range(&mut self, range: DateRange) -> bool {
        let changed = self.range != range;
        self.range = range;
        changed
    }

    pub fn resolution(&self) -> Resolution {
        let picked = if self.range.is_short() {
            self.short_resolution
        } else {
            self.long_resolution
        };
        let options = self.range.resolutions();
        picked.clamp(options[0], options[options.len() - 1])
    }

    pub fn set_resolution(&mut self, resolution: Resolution) -> bool {
        let picked = if self.range.is_short() {
            &mut self.short_resolution
        } else {
            &mut self.long_resolution
        };
        let changed = *picked != resolution;
        *picked = resolution;
        changed
    }

    pub fn set_harnesses(&mut self, harnesses: Vec<HarnessOption>) -> bool {
        self.harnesses = harnesses;
        let before = self.selected.len();
        let known: BTreeSet<HarnessId> = self.harnesses.iter().map(|h| h.id.clone()).collect();
        self.selected.retain(|id| known.contains(id));
        if !self.selected.is_empty() && self.selected.len() == known.len() {
            self.selected.clear();
        }
        self.selected.len() != before
    }

    pub fn toggle_harness(&mut self, id: &HarnessId) {
        if !self.selected.remove(id) {
            self.selected.insert(id.clone());
        }
        let all = !self.harnesses.is_empty()
            && self.harnesses.iter().all(|h| self.selected.contains(&h.id));
        if all {
            self.selected.clear();
        }
    }

    pub fn apply_sync_result(&mut self, result: &SyncResult) -> bool {
        self.syncing = false;
        match result {
            SyncResult::Finished(run) => {
                self.daemon_busy = false;
                self.sync_error = None;
                self.last_sync = Some(LastSync {
                    finished_at: run.finished_at,
                    events_new: run.events_new,
                    error: run.error.clone(),
                });
                true
            }
            SyncResult::Busy => {
                self.daemon_busy = true;
                false
            }
            SyncResult::Failed(e) => {
                self.sync_error = Some(e.clone());
                false
            }
            SyncResult::Skipped => false,
        }
    }

    fn current_error(&self) -> Option<&str> {
        self.sync_error
            .as_deref()
            .or_else(|| self.last_sync.as_ref()?.error.as_deref())
    }

    pub fn sync_failed(&self) -> bool {
        !self.syncing && !self.daemon_busy && self.current_error().is_some()
    }

    pub fn failed_sync_error(&self) -> Option<&str> {
        self.current_error().filter(|_| self.sync_failed())
    }

    pub fn sync_status(&self, now: Timestamp) -> String {
        if self.syncing {
            return "Syncing…".to_owned();
        }
        if self.daemon_busy {
            return "Daemon is syncing…".to_owned();
        }
        if let Some(e) = self.current_error() {
            return format!("Sync failed: {}", short_error(e));
        }
        match &self.last_sync {
            None => "Never synced".to_owned(),
            Some(s) => relative_time(now, s.finished_at),
        }
    }

    pub fn sync_tooltip(&self, now: Timestamp) -> Option<String> {
        let last = self.last_sync.as_ref().map(|s| {
            format!(
                "Last sync {} · +{}",
                relative_time(now, s.finished_at),
                events_label(s.events_new)
            )
        });
        if self.daemon_busy && !self.syncing {
            return Some(
                "Another collector (tbt-daemon) holds the lock; its results appear when it finishes"
                    .to_owned(),
            );
        }
        let Some(error) = self.current_error() else {
            return last;
        };
        Some(match last {
            Some(last) if self.sync_error.is_some() => format!("{error}\n\n{last}"),
            _ => error.to_owned(),
        })
    }

    pub fn change_range(&mut self, range: DateRange, cx: &mut Context<Self>) {
        if self.set_range(range) {
            cx.emit(AppStateEvent::FiltersChanged);
            cx.notify();
        }
    }

    pub fn change_resolution(&mut self, resolution: Resolution, cx: &mut Context<Self>) {
        if self.set_resolution(resolution) {
            cx.emit(AppStateEvent::ResolutionChanged);
            cx.notify();
        }
    }

    pub fn restore_resolutions(
        &mut self,
        short: Resolution,
        long: Resolution,
        cx: &mut Context<Self>,
    ) {
        if (self.short_resolution, self.long_resolution) != (short, long) {
            self.short_resolution = short;
            self.long_resolution = long;
            cx.emit(AppStateEvent::ResolutionChanged);
            cx.notify();
        }
    }

    pub fn open_session(&mut self, id: SessionId, cx: &mut Context<Self>) {
        cx.emit(AppStateEvent::OpenSession(id));
    }

    pub fn close_session(&mut self, cx: &mut Context<Self>) {
        cx.emit(AppStateEvent::CloseSession);
    }

    pub fn open_settings(&mut self, cx: &mut Context<Self>) {
        cx.emit(AppStateEvent::OpenSettings);
    }

    pub fn change_harness(&mut self, id: Option<&HarnessId>, cx: &mut Context<Self>) {
        match id {
            Some(id) => self.toggle_harness(id),
            None if self.selected.is_empty() => return,
            None => self.selected.clear(),
        }
        cx.emit(AppStateEvent::FiltersChanged);
        cx.notify();
    }
}

fn events_label(n: u64) -> String {
    if n == 1 {
        "1 event".to_owned()
    } else {
        format!("{n} events")
    }
}

pub fn short_error(error: &str) -> String {
    let line = error
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("unknown error");
    if line.chars().count() <= STATUS_ERROR_CHARS {
        return line.to_owned();
    }
    let mut out: String = line.chars().take(STATUS_ERROR_CHARS - 1).collect();
    out.push('…');
    out
}

pub fn relative_time(now: Timestamp, then: Timestamp) -> String {
    let secs = now.as_second() - then.as_second();
    match secs {
        ..60 => "just now".to_owned(),
        60..3600 => format!("{} min ago", secs / 60),
        3600..86_400 => format!("{} h ago", secs / 3600),
        _ => format!("{} d ago", secs / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tbt_core::RunId;
    use tbt_store::{RunStats, RunTrigger};

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    fn state() -> AppState {
        let mut s = AppState::new("Europe/Berlin".to_owned());
        s.harnesses = [
            HarnessId::CLAUDE_CODE,
            HarnessId::CODEX,
            HarnessId::OPENCODE,
        ]
        .into_iter()
        .map(|id| HarnessOption {
            name: id.to_string(),
            id,
            events: 0,
        })
        .collect();
        s
    }

    #[test]
    fn presets_map_to_local_day_ranges() {
        let now = ts("2026-11-23T15:20:00Z");
        let mut s = state();
        s.set_range(DateRange::Today);
        let f = s.query_filter(now);
        assert_eq!(
            f.range,
            TimeRange::new(ts("2026-11-22T23:00:00Z"), ts("2026-11-23T23:00:00Z"))
        );
        assert_eq!(f.bucket, BucketSize::Hour);
        assert_eq!(f.time_zone, "Europe/Berlin");
        assert!(f.harnesses.is_empty());

        s.set_range(DateRange::Last7Days);
        let f = s.query_filter(now);
        assert_eq!(
            f.range,
            TimeRange::new(ts("2026-11-16T23:00:00Z"), ts("2026-11-23T23:00:00Z"))
        );
        assert_eq!(f.bucket, BucketSize::Day);

        s.set_range(DateRange::Last30Days);
        let f = s.query_filter(now);
        assert_eq!(f.range.start, ts("2026-10-24T22:00:00Z"));
        assert_eq!(f.range.end, ts("2026-11-23T23:00:00Z"));

        s.set_range(DateRange::Last90Days);
        let f = s.query_filter(now);
        assert_eq!(f.range.start, ts("2026-08-25T22:00:00Z"));
        assert_eq!(f.range.end, ts("2026-11-23T23:00:00Z"));
        assert_eq!(f.bucket, BucketSize::Day);
    }

    #[test]
    fn custom_days_cover_whole_local_days() {
        let tz = time_zone("Europe/Berlin");
        let (a, b) = (
            jiff::civil::date(2026, 11, 10),
            jiff::civil::date(2026, 11, 3),
        );
        let r = DateRange::from_days(a, b, &tz).unwrap();
        assert_eq!(
            r,
            DateRange::Custom(TimeRange::new(
                ts("2026-11-02T23:00:00Z"),
                ts("2026-11-10T23:00:00Z")
            ))
        );
        assert_eq!(r.custom_days(&tz), Some((b, a)));
        assert!(!r.is_short());
        let one = DateRange::from_days(a, a, &tz).unwrap();
        assert_eq!(one.custom_days(&tz), Some((a, a)));
        assert!(one.is_short());
    }

    #[test]
    fn custom_range_passes_through() {
        let r = TimeRange::new(ts("2026-11-01T00:00:00Z"), ts("2026-11-02T12:00:00Z"));
        let mut s = state();
        assert!(s.set_range(DateRange::Custom(r)));
        assert!(!s.set_range(DateRange::Custom(r)));
        let f = s.query_filter(ts("2026-11-23T15:20:00Z"));
        assert_eq!(f.range, r);
        assert_eq!(f.bucket, BucketSize::Hour);
        let long = TimeRange::new(r.start, ts("2026-11-20T00:00:00Z"));
        assert!(!DateRange::Custom(long).is_short());
    }

    #[test]
    fn shift_keeps_length_and_returns_to_presets() {
        let tz = time_zone("Europe/Berlin");
        let now = ts("2026-11-23T15:20:00Z");
        let d = jiff::civil::date;

        let back = DateRange::Last7Days.shift(-1, now, &tz).unwrap();
        assert_eq!(
            back.custom_days(&tz),
            Some((d(2026, 11, 10), d(2026, 11, 16)))
        );
        assert_eq!(back.shift(1, now, &tz), Some(DateRange::Last7Days));
        assert_eq!(DateRange::Last7Days.shift(1, now, &tz), None);
        assert_eq!(DateRange::Today.shift(1, now, &tz), None);

        let near = DateRange::from_days(d(2026, 11, 20), d(2026, 11, 22), &tz).unwrap();
        assert_eq!(
            near.shift(1, now, &tz).unwrap().custom_days(&tz),
            Some((d(2026, 11, 21), d(2026, 11, 23)))
        );

        let yesterday = DateRange::Today.shift(-1, now, &tz).unwrap();
        assert_eq!(
            yesterday.custom_days(&tz),
            Some((d(2026, 11, 22), d(2026, 11, 22)))
        );
        assert!(yesterday.is_short());

        let custom = DateRange::from_days(d(2026, 3, 1), d(2026, 3, 3), &tz).unwrap();
        assert_eq!(
            custom.shift(1, now, &tz).unwrap().custom_days(&tz),
            Some((d(2026, 3, 4), d(2026, 3, 6)))
        );
    }

    #[test]
    fn short_and_long_ranges_keep_their_own_resolution() {
        let now = ts("2026-11-23T15:20:00Z");
        let mut s = state();
        s.set_range(DateRange::Today);
        assert_eq!(s.resolution(), Resolution::Hour);
        assert!(s.set_resolution(Resolution::Min5));
        assert!(!s.set_resolution(Resolution::Min5));
        assert_eq!(s.query_filter(now).bucket, BucketSize::Minutes(5));
        s.set_range(DateRange::Last7Days);
        assert_eq!(s.query_filter(now).bucket, BucketSize::Day);
        assert!(s.set_resolution(Resolution::Hour12));
        assert_eq!(s.query_filter(now).bucket, BucketSize::Hours(12));
        let r = TimeRange::new(ts("2026-11-01T00:00:00Z"), ts("2026-11-02T12:00:00Z"));
        s.set_range(DateRange::Custom(r));
        assert_eq!(s.query_filter(now).bucket, BucketSize::Minutes(5));
        s.set_resolution(Resolution::Hour);
        assert_eq!(s.query_filter(now).bucket, BucketSize::Hour);
        s.set_range(DateRange::Last30Days);
        assert_eq!(s.query_filter(now).bucket, BucketSize::Hours(12));
    }

    #[test]
    fn long_ranges_drop_resolutions_that_need_too_many_bars() {
        let days = |n: i64| {
            let start = ts("2020-01-01T00:00:00Z");
            DateRange::Custom(TimeRange::new(
                start,
                start + SignedDuration::from_hours(n * 24),
            ))
        };
        let finest = |r: DateRange| r.resolutions()[0];
        assert_eq!(DateRange::Last7Days.resolutions(), Resolution::LONG);
        assert_eq!(finest(DateRange::Last30Days), Resolution::Hour);
        assert_eq!(finest(DateRange::Last90Days), Resolution::Hour3);
        assert_eq!(finest(days(180)), Resolution::Hour6);
        assert_eq!(finest(days(365)), Resolution::Hour12);
        assert_eq!(days(800).resolutions(), [Resolution::Day]);

        let mut s = state();
        s.set_range(DateRange::Last7Days);
        s.set_resolution(Resolution::Hour);
        s.set_range(DateRange::Last90Days);
        assert_eq!(s.resolution(), Resolution::Hour3);
        s.set_range(DateRange::Last7Days);
        assert_eq!(s.resolution(), Resolution::Hour);
    }

    #[test]
    fn resolutions_serialize_as_short_names() {
        let names: Vec<String> = Resolution::SHORT
            .iter()
            .chain(&Resolution::LONG[1..])
            .map(|r| serde_json::to_string(r).unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "\"1m\"", "\"5m\"", "\"10m\"", "\"15m\"", "\"30m\"", "\"1h\"", "\"3h\"", "\"6h\"",
                "\"12h\"", "\"1d\""
            ]
        );
        assert_eq!(Resolution::default(), Resolution::Hour);
    }

    #[test]
    fn harness_selection_maps_to_sorted_filter() {
        let now = ts("2026-11-23T15:20:00Z");
        let mut s = state();
        s.toggle_harness(&HarnessId::OPENCODE);
        s.toggle_harness(&HarnessId::CLAUDE_CODE);
        assert_eq!(
            s.query_filter(now).harnesses,
            vec![HarnessId::CLAUDE_CODE, HarnessId::OPENCODE]
        );
        s.toggle_harness(&HarnessId::OPENCODE);
        assert_eq!(s.query_filter(now).harnesses, vec![HarnessId::CLAUDE_CODE]);
        s.toggle_harness(&HarnessId::CODEX);
        s.toggle_harness(&HarnessId::OPENCODE);
        assert!(s.is_all());
        assert!(s.query_filter(now).harnesses.is_empty());
    }

    #[test]
    fn reloading_harnesses_prunes_the_selection() {
        let mut s = state();
        s.toggle_harness(&HarnessId::CODEX);
        s.toggle_harness(&HarnessId::OPENCODE);
        let mut fewer = s.harnesses.clone();
        fewer.retain(|h| h.id != HarnessId::OPENCODE);
        assert!(s.set_harnesses(fewer.clone()));
        assert_eq!(s.selected, BTreeSet::from([HarnessId::CODEX]));
        assert_eq!(s.harnesses, fewer);
        assert!(!s.set_harnesses(fewer.clone()));
        fewer.retain(|h| h.id != HarnessId::CLAUDE_CODE);
        assert!(s.set_harnesses(fewer));
        assert!(s.is_all());
        assert!(!s.set_harnesses(Vec::new()));
    }

    #[test]
    fn sync_status_text() {
        let now = ts("2026-11-23T15:20:00Z");
        let mut s = state();
        assert_eq!(s.sync_status(now), "Never synced");
        assert_eq!(s.sync_tooltip(now), None);
        let run = IngestRunSummary {
            id: RunId(1),
            trigger: RunTrigger::Hourly,
            started_at: ts("2026-11-23T15:00:00Z"),
            finished_at: Some(ts("2026-11-23T15:00:05Z")),
            stats: RunStats {
                sources_scanned: 3,
                events_new: 42,
            },
            warnings: vec![],
            error: None,
        };
        s.last_sync = LastSync::from_run(&run);
        assert_eq!(s.sync_status(now), "19 min ago");
        assert_eq!(
            s.sync_tooltip(now).as_deref(),
            Some("Last sync 19 min ago · +42 events")
        );
        s.last_sync.as_mut().unwrap().events_new = 1;
        assert_eq!(
            s.sync_tooltip(now).as_deref(),
            Some("Last sync 19 min ago · +1 event")
        );
        s.syncing = true;
        assert_eq!(s.sync_status(now), "Syncing…");
        assert_eq!(relative_time(now, now), "just now");
        assert_eq!(relative_time(now, ts("2026-11-23T12:00:00Z")), "3 h ago");
        assert_eq!(relative_time(now, ts("2026-11-20T12:00:00Z")), "3 d ago");
    }

    fn finished(events_new: u64, error: Option<&str>) -> SyncResult {
        SyncResult::Finished(tbt_collector::IngestFinished {
            run_id: RunId(7),
            trigger: RunTrigger::Manual,
            finished_at: ts("2026-11-23T15:17:00Z"),
            sources_scanned: 4,
            sources_read: 2,
            sources_failed: 0,
            events_new,
            messages_new: 0,
            warnings: 0,
            error: error.map(str::to_owned),
        })
    }

    #[test]
    fn sync_results_update_state() {
        let now = ts("2026-11-23T15:20:00Z");
        let mut s = state();
        s.syncing = true;
        assert!(!s.apply_sync_result(&SyncResult::Busy));
        assert!(!s.syncing && s.daemon_busy);
        assert_eq!(s.sync_status(now), "Daemon is syncing…");
        assert!(s.sync_tooltip(now).unwrap().contains("tbt-daemon"));

        s.syncing = true;
        assert!(s.apply_sync_result(&finished(42, None)));
        assert!(!s.syncing && !s.daemon_busy);
        assert_eq!(s.sync_status(now), "3 min ago");

        assert!(!s.apply_sync_result(&SyncResult::Failed(
            "cannot open database\ncaused by: disk full".into()
        )));
        assert_eq!(s.sync_status(now), "Sync failed: cannot open database");
        assert!(s.sync_failed());
        assert_eq!(
            s.failed_sync_error(),
            Some("cannot open database\ncaused by: disk full")
        );
        let tip = s.sync_tooltip(now).unwrap();
        assert!(tip.starts_with("cannot open database\ncaused by: disk full"));
        assert!(tip.ends_with("Last sync 3 min ago · +42 events"));

        assert!(s.apply_sync_result(&finished(0, Some("[codex] a.jsonl: permission denied"))));
        assert_eq!(s.sync_error, None);
        assert_eq!(
            s.failed_sync_error(),
            Some("[codex] a.jsonl: permission denied")
        );
        assert_eq!(
            s.sync_status(now),
            "Sync failed: [codex] a.jsonl: permission denied"
        );
        assert_eq!(
            s.sync_tooltip(now).as_deref(),
            Some("[codex] a.jsonl: permission denied")
        );

        s.syncing = true;
        assert_eq!(s.failed_sync_error(), None);
        assert!(!s.apply_sync_result(&SyncResult::Skipped));
        assert!(!s.syncing);
    }

    #[test]
    fn long_errors_are_truncated() {
        let long = "x".repeat(200);
        let short = short_error(&long);
        assert_eq!(short.chars().count(), STATUS_ERROR_CHARS);
        assert!(short.ends_with('…'));
        assert_eq!(short_error("\n  \nsecond line\nthird"), "second line");
        assert_eq!(short_error(""), "unknown error");
        let mut s = state();
        s.sync_error = Some(long.clone());
        let status = s.sync_status(ts("2026-11-23T15:20:00Z"));
        assert!(status.len() < 80, "{status}");
        assert_eq!(s.sync_tooltip(ts("2026-11-23T15:20:00Z")), Some(long));
    }
}
