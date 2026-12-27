use std::sync::Arc;

use gpui::{AppContext as _, Modifiers, TestAppContext, VisualTestContext};
use tbt_app::collector_bridge::SyncSource;
use tbt_app::data::{self, MockData};
use tbt_app::pages::Page;
use tbt_app::workspace::Workspace;

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} is drawn"));
    cx.simulate_click(bounds.center(), Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear(cx));
}

#[gpui::test]
fn settings_has_harnesses_prices_and_import_export_tabs(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |window, cx| {
            let data = Arc::new(MockData::new(7, data::now()));
            let view =
                cx.new(|cx| Workspace::new(data, SyncSource::Mock, Page::Settings, window, cx));
            cx.new(|cx| gpui_component::Root::new(view, window, cx))
        })
        .unwrap()
    });
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    cx.update(|window, cx| window.draw(cx).clear(cx));

    for tab in [
        "settings-tab-General",
        "settings-tab-Prices",
        "settings-tab-Harnesses",
        "settings-tab-Import & export",
        "settings-tab-Synchronization",
        "settings-tab-About",
    ] {
        assert!(cx.debug_bounds(tab).is_some(), "{tab} is drawn");
    }
    assert!(cx.debug_bounds("settings-tab-LiteLLM import").is_none());
    assert!(cx.debug_bounds("settings-tab-Export").is_none());

    for tab in [
        "settings-tab-Prices",
        "settings-tab-Harnesses",
        "settings-tab-Import & export",
    ] {
        click(&mut cx, tab);
    }
}
