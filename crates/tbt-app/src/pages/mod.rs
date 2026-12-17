pub mod dashboard;
pub mod harnesses;
pub mod limits;
pub mod models;
pub mod projects;
pub mod session_detail;
pub mod sessions;
pub mod settings;

use gpui::{Context, Task};
use gpui_component::IconName;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Page {
    Dashboard,
    Limits,
    Sessions,
    Models,
    Projects,
    Settings,
}

impl Page {
    pub const ALL: [Page; 6] = [
        Page::Dashboard,
        Page::Limits,
        Page::Models,
        Page::Projects,
        Page::Sessions,
        Page::Settings,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Page::Dashboard => "Dashboard",
            Page::Limits => "Limits",
            Page::Sessions => "Sessions",
            Page::Models => "Models",
            Page::Projects => "Projects",
            Page::Settings => "Settings",
        }
    }

    pub fn icon(self) -> IconName {
        match self {
            Page::Dashboard => IconName::LayoutDashboard,
            Page::Limits => IconName::ChartPie,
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
            Page::Dashboard
                | Page::Limits
                | Page::Sessions
                | Page::Models
                | Page::Projects
                | Page::Settings
        )
    }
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
