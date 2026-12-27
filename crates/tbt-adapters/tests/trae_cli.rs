#![cfg(feature = "trae_cli")]

mod common;

use common::*;
use tbt_adapters::TraeCliAdapter;
use tbt_core::HarnessId;

const ROOT: &str = "trae_cli/0.200.19/sessions";
const MAIN: &str =
    "2026/11/27/rollout-2026-11-27T09-00-00-019fe1a0-3c00-7a10-8b20-0c3d4e5f6a01.jsonl";
const RECORDS: &str =
    "2026/11/29/rollout-2026-11-29T15-30-00-019fe6c8-5a00-7c30-8d40-2e5f6a7b8c03.jsonl";

#[test]
fn golden() {
    let batch = read_all(&TraeCliAdapter::new(), &[fixture(ROOT)]);
    assert_unique_dedup_keys(&batch);
    assert!(
        batch
            .events
            .iter()
            .all(|e| e.harness == HarnessId::TRAE_CLI)
    );
    assert!(
        batch
            .sessions
            .iter()
            .all(|s| s.harness == HarnessId::TRAE_CLI)
    );
    insta::assert_yaml_snapshot!("fixture", Projection::of(&batch));
}

#[test]
fn token_counts_are_priced_by_the_model_vendor() {
    let batch = read_file(&TraeCliAdapter::new(), &fixture(ROOT).join(MAIN));
    let calls: Vec<_> = batch
        .events
        .iter()
        .map(|e| (e.provider.as_str(), e.model.as_str(), e.input_tokens))
        .collect();
    assert_eq!(
        calls,
        [
            ("anthropic", "claude-sonnet-4-5", 1200),
            ("anthropic", "claude-sonnet-4-5", 1000),
            ("openai", "gpt-5-codex", 1400),
        ]
    );
}

#[test]
fn usage_records_keep_trae_for_unknown_models() {
    let batch = read_file(&TraeCliAdapter::new(), &fixture(ROOT).join(RECORDS));
    let calls: Vec<_> = batch
        .events
        .iter()
        .map(|e| (e.provider.as_str(), e.model.as_str(), e.cache_read_tokens))
        .collect();
    assert_eq!(
        calls,
        [
            ("trae", "doubao-seed-code", 1200),
            ("trae", "kimi-k2", 2500)
        ]
    );
    assert!(batch.warnings.is_empty(), "{:?}", batch.warnings);
}
