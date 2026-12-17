use gpui::{
    App, Bounds, Hitbox, Hsla, IntoElement, PathBuilder, Pixels, Point, SharedString, Styled,
    Window, canvas, fill, point, px, size,
};

use super::Series;
use super::curve::curve_through;
use super::format::ValueKind;
use super::paint::{
    ChartTheme, Hover, TooltipRow, bounds_size, insert_hitbox, paint_category_axis, paint_rect,
    paint_tooltip, paint_value_axis,
};
use super::scale::{CartesianLayout, Margins, Rect};
use super::stack::{max_value, stack, totals};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineMode {
    Line,
    Area,
    StackedArea,
    Step,
}

#[derive(Clone)]
pub struct ChartMark {
    pub bucket: usize,
    pub offset: f64,
    pub color: Hsla,
    pub dashed: bool,
}

#[derive(Clone)]
pub struct LineChart {
    pub labels: Vec<SharedString>,
    pub titles: Vec<SharedString>,
    pub series: Vec<Series>,
    pub kind: ValueKind,
    pub mode: LineMode,
    pub fixed_max: Option<f64>,
    pub marks: Vec<ChartMark>,
}

pub fn line_chart(chart: LineChart, hover: Hover, theme: ChartTheme) -> impl IntoElement + Styled {
    canvas(
        |bounds, window, _cx| insert_hitbox(bounds, window),
        move |bounds, hitbox, window, cx| {
            paint(&chart, &hover, &theme, bounds, &hitbox, window, cx)
        },
    )
}

pub fn line_bands(chart: &LineChart) -> Vec<Vec<(f64, f64)>> {
    let values: Vec<Vec<f64>> = chart.series.iter().map(|s| s.values.clone()).collect();
    match chart.mode {
        LineMode::StackedArea => stack(&values),
        LineMode::Line | LineMode::Area | LineMode::Step => values
            .iter()
            .map(|v| v.iter().map(|y| (0.0, y.max(0.0))).collect())
            .collect(),
    }
}

fn abs(origin: Point<Pixels>, x: f32, y: f32) -> Point<Pixels> {
    point(origin.x + px(x), origin.y + px(y))
}

#[allow(clippy::too_many_arguments)]
fn paint(
    chart: &LineChart,
    hover: &Hover,
    theme: &ChartTheme,
    bounds: Bounds<Pixels>,
    hitbox: &Hitbox,
    window: &mut Window,
    cx: &mut App,
) {
    let origin = bounds.origin;
    let (w, h) = bounds_size(bounds);
    let n = chart.labels.len();
    let bands = line_bands(chart);
    let data_max = bands
        .iter()
        .map(|b| max_value(&b.iter().map(|(_, y1)| *y1).collect::<Vec<_>>()))
        .fold(0.0, f64::max);
    let max = chart.fixed_max.unwrap_or(data_max);
    let layout = CartesianLayout::new(w, h, n, max, Margins::AXES, 0.0);
    let hovered = hover.get().map(|(_, i)| i).filter(|i| *i < n);

    paint_value_axis(origin, &layout, chart.kind, theme, window, cx);

    let mut lines = Vec::new();
    for (si, band) in bands.iter().enumerate() {
        let color = chart.series[si].color;
        let len = band.len().min(n);
        if len < 2 {
            continue;
        }
        let x_of = |i: usize| layout.x.center(i);
        let top: Vec<(f32, f32)> = (0..len)
            .map(|i| (x_of(i), layout.y.map(band[i].1)))
            .collect();
        if chart.mode == LineMode::Step {
            let mut step = PathBuilder::stroke(px(2.));
            step.move_to(abs(origin, top[0].0, top[0].1));
            for i in 1..len {
                step.line_to(abs(origin, top[i].0, top[i - 1].1));
                step.line_to(abs(origin, top[i].0, top[i].1));
            }
            lines.push((step, color));
            continue;
        }
        if chart.mode != LineMode::Line {
            let lower: Vec<(f32, f32)> = (0..len)
                .rev()
                .map(|i| (x_of(i), layout.y.map(band[i].0)))
                .collect();
            let mut area = PathBuilder::fill();
            area.move_to(abs(origin, top[0].0, top[0].1));
            curve_through(&mut area, origin, &top);
            area.line_to(abs(origin, lower[0].0, lower[0].1));
            curve_through(&mut area, origin, &lower);
            area.close();
            let alpha = if chart.mode == LineMode::StackedArea {
                0.2
            } else {
                0.14
            };
            if let Ok(path) = area.build() {
                window.paint_path(path, color.opacity(alpha));
            }
        }
        let mut line = PathBuilder::stroke(px(2.));
        line.move_to(abs(origin, top[0].0, top[0].1));
        curve_through(&mut line, origin, &top);
        lines.push((line, color));
    }
    for (line, color) in lines {
        if let Ok(path) = line.build() {
            window.paint_path(path, color);
        }
    }

    for mark in &chart.marks {
        if mark.bucket >= n {
            continue;
        }
        let (bx, bw) = layout.x.band(mark.bucket);
        let x = bx + (mark.offset.clamp(0.0, 1.0) as f32 * bw);
        if mark.dashed {
            let mut dash = PathBuilder::stroke(px(1.));
            let mut y = layout.plot.y;
            let mut on = true;
            while y < layout.plot.bottom() {
                if on {
                    let y_end = (y + 4.0).min(layout.plot.bottom());
                    dash.move_to(abs(origin, x, y));
                    dash.line_to(abs(origin, x, y_end));
                }
                y += 7.0;
                on = !on;
            }
            if let Ok(path) = dash.build() {
                window.paint_path(path, mark.color.opacity(0.65));
            }
        } else {
            let r = 3.5;
            window.paint_quad(
                fill(
                    Bounds::new(
                        abs(origin, x - r, layout.plot.y + r),
                        size(px(r * 2.0), px(r * 2.0)),
                    ),
                    mark.color,
                )
                .corner_radii(px(r)),
            );
        }
    }

    paint_category_axis(origin, &layout, &chart.labels, theme, window, cx);

    if let Some(i) = hovered {
        let cx_ = layout.x.center(i);
        paint_rect(
            origin,
            Rect {
                x: cx_.round(),
                y: layout.plot.y,
                w: 1.0,
                h: layout.plot.h,
            },
            theme.muted.opacity(0.6),
            window,
        );
        for (si, band) in bands.iter().enumerate() {
            if let Some((_, y1)) = band.get(i) {
                let y = layout.y.map(*y1);
                let r = 4.0;
                window.paint_quad(
                    fill(
                        gpui::Bounds::new(
                            abs(origin, cx_ - r, y - r),
                            size(px(r * 2.0), px(r * 2.0)),
                        ),
                        chart.series[si].color,
                    )
                    .corner_radii(px(r))
                    .border_widths(px(2.))
                    .border_color(theme.surface),
                );
            }
        }
        let mut rows: Vec<TooltipRow> = chart
            .series
            .iter()
            .rev()
            .map(|s| TooltipRow {
                swatch: (chart.series.len() > 1).then_some(s.color),
                label: s.name.clone(),
                value: chart
                    .kind
                    .fmt(s.values.get(i).copied().unwrap_or(0.0))
                    .into(),
            })
            .collect();
        if chart.mode == LineMode::StackedArea && chart.series.len() > 1 {
            let values: Vec<Vec<f64>> = chart.series.iter().map(|s| s.values.clone()).collect();
            rows.push(TooltipRow {
                swatch: None,
                label: "Total".into(),
                value: chart
                    .kind
                    .fmt(totals(&values).get(i).copied().unwrap_or(0.0))
                    .into(),
            });
        }
        let title = chart.titles.get(i).or(chart.labels.get(i));
        paint_tooltip(
            origin,
            (w, h),
            (cx_, layout.plot.y + layout.plot.h / 2.0),
            title.map(|t| t.as_ref()).unwrap_or(""),
            &rows,
            theme,
            window,
            cx,
        );
    }

    let hit_layout = layout.clone();
    hover.track(hitbox, origin, window, move |x, y| {
        hit_layout.index_at(x, y).map(|i| (0, i))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chart(mode: LineMode) -> LineChart {
        let s = |v: Vec<f64>| Series {
            name: "s".into(),
            color: gpui::black(),
            values: v,
        };
        LineChart {
            labels: vec!["a".into(), "b".into()],
            titles: vec![],
            series: vec![s(vec![1.0, 2.0]), s(vec![3.0, -1.0])],
            kind: ValueKind::Tokens,
            mode,
            fixed_max: None,
            marks: Vec::new(),
        }
    }

    #[test]
    fn stacked_area_bands_accumulate() {
        let b = line_bands(&chart(LineMode::StackedArea));
        assert_eq!(b[1], vec![(1.0, 4.0), (2.0, 2.0)]);
        let b = line_bands(&chart(LineMode::Line));
        assert_eq!(b[1], vec![(0.0, 3.0), (0.0, 0.0)]);
        let b = line_bands(&chart(LineMode::Step));
        assert_eq!(b[0], vec![(0.0, 1.0), (0.0, 2.0)]);
    }
}
