use std::time::Duration;

use anyhow::Context as _;
use gpui::{App, Entity};
use serde::Deserialize;

use crate::app_state::AppState;
use crate::pages::settings::about::{REPO_URL, VERSION};

const LATEST_URL: &str = "https://api.github.com/repos/VegueMotion/TokenBurnTrack/releases/latest";
const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BYTES: u64 = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    pub version: String,
    pub url: String,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

pub fn enabled() -> bool {
    tbt_collector::CollectorConfig::load_default().map_or(true, |c| c.check_for_updates)
}

pub fn spawn_check(app_state: Entity<AppState>, cx: &mut App) {
    cx.spawn(async move |cx| {
        let found = cx.background_executor().spawn(async { check() }).await;
        if let Ok(Some(update)) = found {
            app_state.update(cx, |s, cx| {
                s.available_update = Some(update);
                cx.notify();
            });
        }
    })
    .detach();
}

fn check() -> anyhow::Result<Option<Update>> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(true)
        .build()
        .into();
    let body = agent
        .get(LATEST_URL)
        .header("Accept", "application/vnd.github+json")
        .call()
        .with_context(|| format!("could not fetch {LATEST_URL}"))?
        .body_mut()
        .with_config()
        .limit(MAX_BYTES)
        .read_to_string()?;
    newer_than(&body, VERSION)
}

fn newer_than(json: &str, running: &str) -> anyhow::Result<Option<Update>> {
    let release: Release = serde_json::from_str(json)?;
    if release.draft || release.prerelease {
        return Ok(None);
    }
    let (Some(latest), Some(running)) = (parse_version(&release.tag_name), parse_version(running))
    else {
        return Ok(None);
    };
    Ok((latest > running).then(|| Update {
        version: format!("{}.{}.{}", latest.0, latest.1, latest.2),
        url: format!("{REPO_URL}/releases/tag/{}", release.tag_name),
    }))
}

fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let text = text.strip_prefix('v').unwrap_or(text);
    let mut parts = text.split('.').map(|p| {
        (!p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
            .then(|| p.parse().ok())
            .flatten()
    });
    let version = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, draft: bool, prerelease: bool) -> String {
        format!(r#"{{"tag_name":"{tag}","draft":{draft},"prerelease":{prerelease},"name":"x"}}"#)
    }

    #[test]
    fn parses_plain_versions_only() {
        assert_eq!(parse_version("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_version("10.0.12"), Some((10, 0, 12)));
        for bad in [
            "v1.2",
            "v1.2.3.4",
            "v1.2.3-rc1",
            "1.2.x",
            "v",
            "",
            "v1..3",
            "v+1.2.3",
        ] {
            assert_eq!(parse_version(bad), None, "{bad}");
        }
    }

    #[test]
    fn reports_only_newer_releases() {
        let up = newer_than(&release("v1.10.0", false, false), "1.9.9").unwrap();
        assert_eq!(
            up,
            Some(Update {
                version: "1.10.0".into(),
                url: format!("{REPO_URL}/releases/tag/v1.10.0"),
            })
        );
        assert_eq!(
            newer_than(&release("v1.0.0", false, false), "1.0.0").unwrap(),
            None
        );
        assert_eq!(
            newer_than(&release("v0.9.0", false, false), "1.0.0").unwrap(),
            None
        );
    }

    #[test]
    fn ignores_drafts_prereleases_and_odd_tags() {
        assert_eq!(
            newer_than(&release("v2.0.0", true, false), "1.0.0").unwrap(),
            None
        );
        assert_eq!(
            newer_than(&release("v2.0.0", false, true), "1.0.0").unwrap(),
            None
        );
        assert_eq!(
            newer_than(&release("v2.0.0-beta", false, false), "1.0.0").unwrap(),
            None
        );
        assert!(newer_than("{\"message\":\"API rate limit exceeded\"}", "1.0.0").is_err());
    }
}
