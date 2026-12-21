pub mod dashboard;
pub mod harnesses;
pub mod models;
pub mod projects;
pub mod session_detail;
pub mod sessions;
pub mod settings;

use gpui::{AnyElement, App, Context, Entity, InteractiveElement, IntoElement, SharedString, Task};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::menu::{DropdownMenu, PopupMenuItem};
use gpui_component::{Disableable, IconName, Sizable};

use crate::app_state::{AppState, Resolution};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Page {
    Dashboard,
    Sessions,
    Models,
    Projects,
    Settings,
}

impl Page {
    pub const ALL: [Page; 5] = [
        Page::Dashboard,
        Page::Models,
        Page::Projects,
        Page::Sessions,
        Page::Settings,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Page::Dashboard => "Dashboard",
            Page::Sessions => "Sessions",
            Page::Models => "Models",
            Page::Projects => "Projects",
            Page::Settings => "Settings",
        }
    }

    pub fn icon(self) -> IconName {
        match self {
            Page::Dashboard => IconName::LayoutDashboard,
            Page::Sessions => IconName::SquareTerminal,
            Page::Models => IconName::Bot,
            Page::Projects => IconName::Folder,
            Page::Settings => IconName::Settings,
        }
    }

    pub fn parse(s: &str) -> Option<Page> {
        Page::ALL
            .into_iter()
            .find(|p| p.label().eq_ignore_ascii_case(s.trim()))
    }

    pub fn uses_filters(self) -> bool {
        matches!(
            self,
            Page::Dashboard | Page::Sessions | Page::Models | Page::Projects | Page::Settings
        )
    }
}

pub fn resolution_menu(id: &'static str, app_state: &Entity<AppState>, cx: &App) -> AnyElement {
    let state = app_state.read(cx);
    let button = Button::new(id)
        .debug_selector(move || id.into())
        .small()
        .ghost()
        .dropdown_caret(true)
        .tooltip("Chart resolution");
    if !state.uses_resolution() {
        return button.label("1 day").disabled(true).into_any_element();
    }
    let current = state.resolution;
    let app_state = app_state.downgrade();
    button
        .label(SharedString::from(current.label()))
        .dropdown_menu(move |mut menu, _, _| {
            for r in Resolution::ALL {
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

pub enum Loadable<T> {
    Loading,
    Ready(T),
    Failed(String),
}

pub fn spawn_load<P: 'static, T: Send + 'static>(
    cx: &mut Context<P>,
    job: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
    apply: impl FnOnce(&mut P, Loadable<T>, &mut Context<P>) + 'static,
) -> Task<()> {
    cx.spawn(async move |this, cx| {
        let result = cx.background_executor().spawn(async move { job() }).await;
        let state = match result {
            Ok(v) => Loadable::Ready(v),
            Err(e) => Loadable::Failed(format!("{e:#}")),
        };
        this.update(cx, |this, cx| {
            apply(this, state, cx);
            cx.notify();
        })
        .ok();
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_parse() {
        assert_eq!(Page::parse("sessions"), Some(Page::Sessions));
        assert_eq!(Page::parse(" Dashboard "), Some(Page::Dashboard));
        assert_eq!(Page::parse("nope"), None);
    }

    #[test]
    fn sessions_tab_follows_projects() {
        let pos = |p| Page::ALL.iter().position(|&x| x == p).unwrap();
        assert_eq!(pos(Page::Sessions), pos(Page::Projects) + 1);
    }
}
