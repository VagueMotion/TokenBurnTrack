use std::path::{Path, PathBuf};

use gpui::{App, Bounds, DisplayId, Pixels, Window, WindowBounds, point, px, size};
use serde::{Deserialize, Serialize};

const FILE: &str = "window_state.json";
const MIN_WIDTH: f32 = 800.;
const MIN_HEIGHT: f32 = 500.;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Windowed,
    Maximized,
    Fullscreen,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowState {
    pub mode: Mode,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    #[serde(default)]
    pub display: Option<String>,
}

#[derive(Clone, Debug)]
pub struct DisplayInfo {
    pub id: DisplayId,
    pub uuid: Option<String>,
    pub bounds: Bounds<Pixels>,
}

impl WindowState {
    pub fn new(bounds: WindowBounds, display: Option<String>) -> Self {
        let (mode, b) = match bounds {
            WindowBounds::Windowed(b) => (Mode::Windowed, b),
            WindowBounds::Maximized(b) => (Mode::Maximized, b),
            WindowBounds::Fullscreen(b) => (Mode::Fullscreen, b),
        };
        WindowState {
            mode,
            x: b.origin.x.as_f32(),
            y: b.origin.y.as_f32(),
            width: b.size.width.as_f32(),
            height: b.size.height.as_f32(),
            display,
        }
    }

    fn is_sane(&self) -> bool {
        [self.x, self.y, self.width, self.height]
            .iter()
            .all(|v| v.is_finite())
            && self.width > 0.
            && self.height > 0.
    }
}

pub fn path_for_db(db: &Path) -> Option<PathBuf> {
    db.parent().map(|d| d.join(FILE))
}

pub fn load(path: &Path) -> Option<WindowState> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn save<T: Serialize>(path: &Path, state: &T) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = path.with_extension(format!(
        "json.{}.{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let write = || {
        use std::io::Write;
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(state)?)?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    };
    write().inspect_err(|_| {
        std::fs::remove_file(&tmp).ok();
    })
}

pub fn capture(window: &Window, cx: &App) -> WindowState {
    let display = window
        .display(cx)
        .and_then(|d| d.uuid().ok())
        .map(|u| u.to_string());
    WindowState::new(window.window_bounds(), display)
}

pub fn displays(cx: &App) -> Vec<DisplayInfo> {
    cx.displays()
        .iter()
        .map(|d| DisplayInfo {
            id: d.id(),
            uuid: d.uuid().ok().map(|u| u.to_string()),
            bounds: d.bounds(),
        })
        .collect()
}

pub fn resolve(state: &WindowState, displays: &[DisplayInfo]) -> Option<(WindowBounds, DisplayId)> {
    if !state.is_sane() {
        return None;
    }
    let saved = state
        .display
        .as_ref()
        .and_then(|uuid| displays.iter().find(|d| d.uuid.as_ref() == Some(uuid)));
    let display = saved.or_else(|| {
        displays
            .iter()
            .map(|d| (overlap_area(state, &d.bounds), d))
            .filter(|(area, _)| *area > 0.)
            .max_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, d)| d)
    })?;

    let (dx, dy) = (
        display.bounds.origin.x.as_f32(),
        display.bounds.origin.y.as_f32(),
    );
    let (dw, dh) = (
        display.bounds.size.width.as_f32(),
        display.bounds.size.height.as_f32(),
    );
    let (width, height) = if saved.is_some() {
        (state.width.max(MIN_WIDTH), state.height.max(MIN_HEIGHT))
    } else {
        (
            state.width.clamp(MIN_WIDTH.min(dw), dw),
            state.height.clamp(MIN_HEIGHT.min(dh), dh),
        )
    };
    let x = state.x.min(dx + dw - width).max(dx);
    let y = state.y.min(dy + dh - height).max(dy);
    let bounds = Bounds::new(point(px(x), px(y)), size(px(width), px(height)));
    let bounds = match state.mode {
        Mode::Windowed => WindowBounds::Windowed(bounds),
        Mode::Maximized => WindowBounds::Maximized(bounds),
        Mode::Fullscreen => WindowBounds::Fullscreen(bounds),
    };
    Some((bounds, display.id))
}

fn overlap_area(state: &WindowState, display: &Bounds<Pixels>) -> f32 {
    let (dx, dy) = (display.origin.x.as_f32(), display.origin.y.as_f32());
    let (dw, dh) = (display.size.width.as_f32(), display.size.height.as_f32());
    let w = (state.x + state.width).min(dx + dw) - state.x.max(dx);
    let h = (state.y + state.height).min(dy + dh) - state.y.max(dy);
    if w > 0. && h > 0. { w * h } else { 0. }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(id: u64, uuid: Option<&str>, x: f32, y: f32, w: f32, h: f32) -> DisplayInfo {
        DisplayInfo {
            id: DisplayId::new(id),
            uuid: uuid.map(str::to_owned),
            bounds: Bounds::new(point(px(x), px(y)), size(px(w), px(h))),
        }
    }

    fn state(mode: Mode, x: f32, y: f32, w: f32, h: f32, uuid: Option<&str>) -> WindowState {
        WindowState {
            mode,
            x,
            y,
            width: w,
            height: h,
            display: uuid.map(str::to_owned),
        }
    }

    fn rect(b: WindowBounds) -> (f32, f32, f32, f32) {
        let (WindowBounds::Windowed(b) | WindowBounds::Maximized(b) | WindowBounds::Fullscreen(b)) =
            b;
        (
            b.origin.x.as_f32(),
            b.origin.y.as_f32(),
            b.size.width.as_f32(),
            b.size.height.as_f32(),
        )
    }

    #[test]
    fn round_trips_through_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join(FILE);
        let s = state(Mode::Fullscreen, 10., 20., 1200., 800., Some("abc"));
        save(&path, &s).unwrap();
        assert_eq!(load(&path), Some(s));
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[test]
    fn missing_or_corrupt_file_loads_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        assert_eq!(load(&path), None);
        std::fs::write(&path, "{ not json").unwrap();
        assert_eq!(load(&path), None);
    }

    #[test]
    fn captures_the_window_mode() {
        let b = Bounds::new(point(px(5.), px(6.)), size(px(900.), px(700.)));
        for (bounds, mode) in [
            (WindowBounds::Windowed(b), Mode::Windowed),
            (WindowBounds::Maximized(b), Mode::Maximized),
            (WindowBounds::Fullscreen(b), Mode::Fullscreen),
        ] {
            let s = WindowState::new(bounds, None);
            assert_eq!((s.mode, s.x, s.width), (mode, 5., 900.));
        }
    }

    #[test]
    fn restores_a_visible_window_unchanged() {
        let displays = [display(1, Some("a"), 0., 0., 1920., 1080.)];
        let s = state(Mode::Windowed, 100., 50., 1000., 700., Some("a"));
        let (b, id) = resolve(&s, &displays).unwrap();
        assert_eq!(rect(b), (100., 50., 1000., 700.));
        assert!(matches!(b, WindowBounds::Windowed(_)));
        assert_eq!(id, DisplayId::new(1));
    }

    #[test]
    fn keeps_the_mode() {
        let displays = [display(1, Some("a"), 0., 0., 1920., 1080.)];
        for mode in [Mode::Maximized, Mode::Fullscreen] {
            let s = state(mode, 100., 50., 1000., 700., Some("a"));
            let (b, _) = resolve(&s, &displays).unwrap();
            match (mode, b) {
                (Mode::Maximized, WindowBounds::Maximized(_))
                | (Mode::Fullscreen, WindowBounds::Fullscreen(_)) => {}
                other => panic!("wrong mode: {other:?}"),
            }
        }
    }

    #[test]
    fn picks_the_saved_display_by_uuid() {
        let displays = [
            display(1, Some("a"), 0., 0., 1920., 1080.),
            display(2, Some("b"), 1920., 0., 2560., 1440.),
        ];
        let s = state(Mode::Windowed, 2000., 100., 1000., 700., Some("b"));
        let (b, id) = resolve(&s, &displays).unwrap();
        assert_eq!(id, DisplayId::new(2));
        assert_eq!(rect(b), (2000., 100., 1000., 700.));
    }

    #[test]
    fn falls_back_to_the_display_it_overlaps_most() {
        let displays = [
            display(1, Some("a"), 0., 0., 1920., 1080.),
            display(2, Some("b"), 1920., 0., 1920., 1080.),
        ];
        let s = state(Mode::Windowed, 1800., 0., 1000., 700., Some("gone"));
        let (_, id) = resolve(&s, &displays).unwrap();
        assert_eq!(id, DisplayId::new(2));
    }

    #[test]
    fn discards_a_window_that_is_on_no_display() {
        let displays = [display(1, Some("a"), 0., 0., 1920., 1080.)];
        let s = state(Mode::Windowed, 5000., 0., 1000., 700., Some("gone"));
        assert!(resolve(&s, &displays).is_none());
        assert!(resolve(&s, &[]).is_none());
    }

    #[test]
    fn pulls_a_window_back_onto_the_saved_display() {
        let displays = [display(1, Some("a"), 0., 0., 1920., 1080.)];
        let s = state(Mode::Windowed, 1800., 1000., 1000., 700., Some("a"));
        let (b, _) = resolve(&s, &displays).unwrap();
        assert_eq!(rect(b), (920., 380., 1000., 700.));
    }

    #[test]
    fn clamps_the_size_to_an_unknown_display_and_enforces_the_minimum() {
        let displays = [display(1, Some("a"), 0., 0., 1366., 768.)];
        let s = state(Mode::Windowed, 0., 0., 4000., 3000., Some("gone"));
        let (b, _) = resolve(&s, &displays).unwrap();
        assert_eq!(rect(b), (0., 0., 1366., 768.));

        let s = state(Mode::Windowed, 0., 0., 100., 100., Some("a"));
        let (b, _) = resolve(&s, &displays).unwrap();
        assert_eq!(rect(b), (0., 0., MIN_WIDTH, MIN_HEIGHT));
    }

    #[test]
    fn full_width_windows_on_fractional_displays_do_not_panic() {
        let displays = [display(1, Some("a"), 1706.6666, 0.3333, 1536., 864.)];
        let s = state(Mode::Maximized, 1706.6666, 0.3333, 1536., 864., Some("a"));
        assert!(resolve(&s, &displays).is_some());
        let s = state(Mode::Maximized, 1706.6666, 0.3333, 1536., 864., None);
        assert!(resolve(&s, &displays).is_some());
    }

    #[test]
    fn keeps_a_saved_size_larger_than_the_reported_display() {
        let displays = [display(1, Some("a"), 0., 0., 1280., 720.)];
        let s = state(Mode::Windowed, 0., 0., 1600., 900., Some("a"));
        let (b, _) = resolve(&s, &displays).unwrap();
        assert_eq!(rect(b), (0., 0., 1600., 900.));
    }

    #[test]
    fn rejects_nonsense_values() {
        let displays = [display(1, None, 0., 0., 1920., 1080.)];
        for (w, h, x) in [(0., 700., 0.), (1000., -5., 0.), (1000., 700., f32::NAN)] {
            let s = state(Mode::Windowed, x, 0., w, h, None);
            assert!(resolve(&s, &displays).is_none());
        }
    }
}
