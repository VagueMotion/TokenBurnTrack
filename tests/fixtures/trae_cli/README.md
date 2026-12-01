# TRAE CLI fixtures

**confidence: low.** TRAE CLI is closed source and not installed on the harvest machine.
These files were written by a one-off script; no real TRAE CLI wrote them. Text is lorem,
ids are made up, token numbers are plausible but invented.

Sources (checked 2026-12-01): agentsview `docs/internal/session-format-sources.md`
(section TraeX) and its de-identified TraeX test data, which describe TRAE CLI 2.0
(`traecli 0.200.x`) as a codex-rs fork.

## Files

| File under `0.200.19/sessions/` | Scenario |
|---|---|
| `2026/11/27/rollout-…-019fe1a0…01.jsonl` | `token_count` dialect: two `claude-sonnet-4-5` responses (one repeated total, skipped), then a switch to `gpt-5-codex` |
| `2026/11/27/rollout-…-019fe1a2…02.jsonl` | subagent (`source.subagent.thread_spawn.parent_thread_id`) on `gpt-5-codex` |
| `2026/11/29/rollout-…-019fe6c8…03.jsonl` | newer dialect: transcript in `history_mutation`, usage in `token_usage_record` with `response_id`; models TRAE serves itself (`doubao-seed-code`, `kimi-k2`) |

## Format (from those notes)

- Location: `~/.trae/cli/sessions/YYYY/MM/DD/rollout-<ts>-<uuid>.jsonl`; `traex archive`
  moves a rollout to `~/.trae/cli/archived_sessions/`. A `history.jsonl` of prompts sits
  in `~/.trae/cli` and is not read.
- Codex envelope: `session_meta` (`id`, `cwd`, `cli_version`, `originator: "codex-tui"`,
  `model_provider: "trae"`), `turn_context` (`model`), `response_item`, `event_msg`
  with `token_count` (`info.last_token_usage`, `info.total_token_usage`). Newer rollouts
  write `token_usage_record` (`response_id`, `usage`) and keep messages in
  `history_mutation.payload.items[]`.
- Usage fields are Codex's: `input_tokens` includes `cached_input_tokens`,
  `reasoning_output_tokens` is part of `output_tokens`.
