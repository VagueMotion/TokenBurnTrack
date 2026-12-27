use std::sync::Arc;

use gpui::{AppContext as _, Modifiers, TestAppContext, VisualTestContext, size};
use tbt_app::collector_bridge::SyncSource;
use tbt_app::data::{self, DataSource, MockData};
use tbt_app::pages::Page;
use tbt_app::pages::models::ModelsData;
use tbt_app::workspace::Workspace;

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} is drawn"));
    cx.simulate_click(bounds.center(), Modifiers::default());
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));
}

fn drawn_order(cx: &mut VisualTestContext, names: &[String]) -> Vec<String> {
    let mut rows: Vec<(f32, String)> = names
        .iter()
        .map(|n| {
            let b = cx
                .debug_bounds(format!("model-row-{n}").leak())
                .unwrap_or_else(|| panic!("row {n} is drawn"));
            (f32::from(b.origin.y), n.clone())
        })
        .collect();
    rows.sort_by(|a, b| a.0.total_cmp(&b.0));
    rows.into_iter().map(|r| r.1).collect()
}

#[gpui::test]
fn clicking_headers_sorts_models_in_range(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let data = Arc::new(MockData::new(7, data::now()));
    let source: Arc<dyn DataSource> = data.clone();
    let mut workspace = None;
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |window, cx| {
            let view =
                cx.new(|cx| Workspace::new(source, SyncSource::Mock, Page::Models, window, cx));
            workspace = Some(view.clone());
            cx.new(|cx| gpui_component::Root::new(view, window, cx))
        })
        .unwrap()
    });
    cx.simulate_window_resize(window.into(), size(1600.0.into(), 3000.0.into()));
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));

    let filter = cx.update(|_, cx| {
        workspace
            .unwrap()
            .read(cx)
            .app_state()
            .read(cx)
            .query_filter(data::now())
    });
    let ranked: Vec<String> = ModelsData::load(&*data, &filter)
        .unwrap()
        .rows
        .into_iter()
        .map(|r| r.stats.model)
        .collect();
    assert!(ranked.len() > 2);
    assert_eq!(drawn_order(&mut cx, &ranked), ranked);

    click(&mut cx, "model-sort-Model");
    let mut by_name = ranked.clone();
    by_name.sort_by_key(|n| n.to_lowercase());
    assert_eq!(drawn_order(&mut cx, &ranked), by_name);

    click(&mut cx, "model-sort-Model");
    by_name.reverse();
    assert_eq!(drawn_order(&mut cx, &ranked), by_name);

    click(&mut cx, "model-sort-Cost");
    assert_eq!(drawn_order(&mut cx, &ranked), ranked);
    assert!(cx.debug_bounds("model-sort-Calls").is_some());
}
