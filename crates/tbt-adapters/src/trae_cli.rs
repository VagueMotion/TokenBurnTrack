use std::path::PathBuf;

use tbt_core::{
    Cursor, HarnessAdapter, HarnessId, LimitSample, ReadBatch, Result, SourceKind, SourceRef,
};

use crate::{codex, discover, models};

const TRAE_PROVIDER: &str = "trae";

#[derive(Debug, Clone, Copy, Default)]
pub struct TraeCliAdapter;

impl TraeCliAdapter {
    pub fn new() -> TraeCliAdapter {
        TraeCliAdapter
    }
}

pub fn default_roots_from(home: Option<PathBuf>) -> Vec<PathBuf> {
    home.map(|h| {
        let cli = h.join(".trae").join("cli");
        vec![cli.join("sessions"), cli.join("archived_sessions")]
    })
    .unwrap_or_default()
}

impl HarnessAdapter for TraeCliAdapter {
    fn id(&self) -> HarnessId {
        HarnessId::TRAE_CLI
    }

    fn display_name(&self) -> &str {
        "TRAE CLI"
    }

    fn default_roots(&self) -> Vec<PathBuf> {
        default_roots_from(std::env::home_dir())
    }

    fn discover(&self, roots: &[PathBuf]) -> Result<Vec<SourceRef>> {
        Ok(discover::sources_with_extension(
            roots,
            "jsonl",
            SourceKind::JsonlFile,
        ))
    }

    fn read(&self, src: &SourceRef, cursor: &Cursor) -> Result<ReadBatch> {
        let mut batch = codex::read_rollout(HarnessId::TRAE_CLI, src, cursor)?;
        for event in &mut batch.events {
            if event.provider == TRAE_PROVIDER {
                event.provider = provider_for(&event.model).to_owned();
            }
        }
        Ok(batch)
    }

    fn has_limits(&self) -> bool {
        true
    }

    fn read_recent_limits(&self, src: &SourceRef) -> Result<Vec<LimitSample>> {
        codex::recent_rollout_limits(HarnessId::TRAE_CLI, src)
    }
}

fn provider_for(model: &str) -> &'static str {
    models::known_provider(model).unwrap_or(TRAE_PROVIDER)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_roots_cover_live_and_archived_sessions() {
        assert_eq!(
            default_roots_from(Some(PathBuf::from("/h"))),
            [
                PathBuf::from("/h/.trae/cli/sessions"),
                PathBuf::from("/h/.trae/cli/archived_sessions"),
            ]
        );
        assert!(default_roots_from(None).is_empty());
    }

    #[test]
    fn trae_models_are_priced_by_their_vendor() {
        assert_eq!(provider_for("gpt-5-codex"), "openai");
        assert_eq!(provider_for("claude-sonnet-4-5"), "anthropic");
        assert_eq!(provider_for("doubao-seed-code"), "trae");
    }
}
