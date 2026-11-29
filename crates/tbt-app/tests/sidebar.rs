use std::sync::Arc;

use gpui::{AppContext as _, Modifiers, TestAppContext, VisualTestContext, px};
use tbt_app::collector_bridge::SyncSource;
use tbt_app::data::{self, MockData};
use tbt_app::pages::Page;
use tbt_app::update::Update;
use tbt_app::workspace::Workspace;

#[gpui::test]
fn github_link_sits_bottom_left_and_opens_the_repo(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |window, cx| {
            let data = Arc::new(MockData::new(7, data::now()));
            let view =
                cx.new(|cx| Workspace::new(data, SyncSource::Mock, Page::Dashboard, window, cx));
            cx.new(|cx| gpui_component::Root::new(view, window, cx))
        })
        .unwrap()
    });
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    cx.update(|window, cx| window.draw(cx).clear(cx));

    let link = cx.debug_bounds("github-link").expect("link is drawn");
    let viewport = cx.update(|window, _| window.viewport_size());
    assert!(link.right() < px(200.));
    assert!(link.bottom() > viewport.height - px(40.));

    cx.simulate_click(link.center(), Modifiers::default());
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://github.com/VegueMotion/TokenBurnTrack")
    );
}

#[gpui::test]
fn update_notice_sits_above_sync_opens_release_and_dismisses(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let mut workspace = None;
    let window = cx.update(|cx| {
        cx.open_window(Default::default(), |window, cx| {
            let data = Arc::new(MockData::new(7, data::now()));
            let view =
                cx.new(|cx| Workspace::new(data, SyncSource::Mock, Page::Dashboard, window, cx));
            workspace = Some(view.clone());
            cx.new(|cx| gpui_component::Root::new(view, window, cx))
        })
        .unwrap()
    });
    let workspace = workspace.unwrap();
    let mut cx = VisualTestContext::from_window(window.into(), cx);
    cx.update(|window, cx| window.draw(cx).clear(cx));
    assert!(cx.debug_bounds("update-available").is_none());

    let url = "https://github.com/VegueMotion/TokenBurnTrack/releases/tag/v9.9.9";
    cx.update(|_, cx| {
        let state = workspace.read(cx).app_state().clone();
        state.update(cx, |s, cx| {
            s.available_update = Some(Update {
                version: "9.9.9".into(),
                url: url.into(),
            });
            cx.notify();
        });
    });
    cx.update(|window, cx| window.draw(cx).clear(cx));

    let notice = cx
        .debug_bounds("update-available")
        .expect("notice is drawn");
    let sync = cx.debug_bounds("sync-now").expect("sync button is drawn");
    assert!(notice.right() <= px(200.));
    assert!(notice.bottom() <= sync.top());

    cx.simulate_click(
        notice.left_center() + gpui::point(px(20.), px(0.)),
        Modifiers::default(),
    );
    assert_eq!(cx.opened_url().as_deref(), Some(url));

    let dismiss = cx.debug_bounds("dismiss-update").expect("dismiss is drawn");
    cx.simulate_click(dismiss.center(), Modifiers::default());
    cx.update(|window, cx| window.draw(cx).clear(cx));
    assert!(cx.debug_bounds("update-available").is_none());
}
