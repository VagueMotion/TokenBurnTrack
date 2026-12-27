use gpui::{App, Task};

use crate::pages::Page;
use crate::workspace::{self, Shared};

#[cfg(target_os = "linux")]
#[derive(Default)]
struct TrayState {
    handle: Option<ksni::Handle<linux::AppTray>>,
    _listener: Option<Task<()>>,
}

#[cfg(target_os = "linux")]
impl gpui::Global for TrayState {}

pub fn available() -> bool {
    cfg!(target_os = "linux")
}

pub fn keeps_running(cx: &App) -> bool {
    #[cfg(target_os = "linux")]
    {
        cx.try_global::<TrayState>()
            .and_then(|s| s.handle.as_ref())
            .is_some_and(|h| !h.is_closed())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = cx;
        false
    }
}

pub fn show_window(cx: &mut App) {
    if let Some(window) = cx.windows().first() {
        window
            .update(cx, |_, window, _| window.activate_window())
            .ok();
        return;
    }
    let shared = cx.global::<Shared>().clone();
    if let Err(err) = workspace::open_main_window(shared, Page::Dashboard, cx) {
        eprintln!("failed to open window: {err:#}");
    }
}

#[cfg(target_os = "linux")]
pub fn set_enabled(enabled: bool, cx: &mut App) -> Task<anyhow::Result<()>> {
    use futures_lite::StreamExt;
    use ksni::TrayMethods;

    let state = cx.default_global::<TrayState>();
    if !enabled {
        if let Some(handle) = state.handle.take() {
            state._listener = None;
            let done = handle.shutdown();
            return cx.background_executor().spawn(async move {
                done.await;
                Ok(())
            });
        }
        return Task::ready(Ok(()));
    }
    if state.handle.as_ref().is_some_and(|h| !h.is_closed()) {
        return Task::ready(Ok(()));
    }
    cx.spawn(async move |cx| {
        let (tx, mut rx) = futures_channel::mpsc::unbounded();
        let handle = linux::AppTray { tx }
            .disable_dbus_name(tbt_core::sandbox::in_flatpak())
            .spawn()
            .await?;
        let listener = cx.spawn(async move |cx| {
            while let Some(command) = rx.next().await {
                cx.update(|cx| match command {
                    linux::Command::Open => show_window(cx),
                    linux::Command::Quit => cx.quit(),
                });
            }
        });
        cx.update(|cx| {
            let state = cx.default_global::<TrayState>();
            state.handle = Some(handle);
            state._listener = Some(listener);
        });
        Ok(())
    })
}

#[cfg(not(target_os = "linux"))]
pub fn set_enabled(_enabled: bool, _cx: &mut App) -> Task<anyhow::Result<()>> {
    Task::ready(Ok(()))
}

#[cfg(target_os = "linux")]
mod linux {
    use futures_channel::mpsc::UnboundedSender;

    pub enum Command {
        Open,
        Quit,
    }

    pub struct AppTray {
        pub tx: UnboundedSender<Command>,
    }

    impl ksni::Tray for AppTray {
        fn id(&self) -> String {
            tbt_core::APP_ID.into()
        }

        fn title(&self) -> String {
            "TokenBurnTrack".into()
        }

        fn icon_name(&self) -> String {
            tbt_core::APP_ID.into()
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            self.tx.unbounded_send(Command::Open).ok();
        }

        fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
            use ksni::menu::StandardItem;
            vec![
                StandardItem {
                    label: "Open TokenBurnTrack".into(),
                    activate: Box::new(|t: &mut Self| {
                        t.tx.unbounded_send(Command::Open).ok();
                    }),
                    ..Default::default()
                }
                .into(),
                ksni::MenuItem::Separator,
                StandardItem {
                    label: "Quit".into(),
                    icon_name: "application-exit".into(),
                    activate: Box::new(|t: &mut Self| {
                        t.tx.unbounded_send(Command::Quit).ok();
                    }),
                    ..Default::default()
                }
                .into(),
            ]
        }
    }
}
