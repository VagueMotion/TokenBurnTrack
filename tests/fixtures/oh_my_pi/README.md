# oh-my-pi fixtures

**confidence: low.** oh-my-pi has no sessions on the harvest machine. These files were
written by a one-off script that follows the upstream source; no real oh-my-pi wrote them.
Titles are lorem, ids are made up, token numbers and costs are plausible but invented.

Source: can1357/oh-my-pi `main` (2026-12-01, coding-agent 19.4.0):
`packages/coding-agent/src/session/session-entries.ts`, `session-manager.ts`,
`sub-sessions.ts`, `packages/utils/src/dirs.ts`, `packages/catalog/src/types.ts` (`Usage`),
`packages/stats/src/parser.ts` (oh-my-pi's own usage stats).

## Files

| File under `19.4.0/sessions/-projects-lorem/` | Scenario |
|---|---|
| `2026-11-25T09-00-00-000Z_019ab2c0…01.jsonl` | main session: a title slot, a `claude-sonnet-4-5` turn with 5m and 1h cache writes, a `model_usage` title call on `claude-haiku-4-5`, a `gpt-5.1-codex` turn with reasoning, an aborted turn with zero usage, a `title_change`, a `model_usage` compaction call |
| `2026-11-25T09-00-00-000Z_019ab2c0…01/Explore.jsonl` | task subagent (`parentSession` is the main session's file) on `github-copilot` with orchestration tokens |
| `2026-11-25T09-00-00-000Z_019ab2c0…01/__advisor.jsonl` | advisor transcript (no `parentSession`) on `gemini-2.5-flash` |
| `2026-11-26T10-00-00-000Z_019ab7e6…02.jsonl` | fork of the main session (`parentSession` is its id): the first entries copied with their ids and timestamps, then one new `deepseek-chat` turn |

## Format (from source)

- Location: `~/.omp/agent/sessions` (`PI_CONFIG_DIR` renames `.omp`), each named profile's
  `~/.omp/profiles/<name>/agent/sessions`, or `$XDG_DATA_HOME/omp/sessions` (and
  `…/omp/profiles/<name>/sessions`) on Linux and macOS once that folder exists. One
  directory per cwd (`-<path under home>` or `--<absolute path>--`), files
  `<ISO timestamp with : and . replaced by ->_<session id>.jsonl`.
- A session's subagents are `<session file without .jsonl>/<AgentId>.jsonl`, nested the
  same way for their own subagents; advisor transcripts are `__advisor*.jsonl` in those
  folders. Old transcripts may be compressed to `.jsonl.gz`.
- Line 1 is a fixed-width title slot `{"type":"title","v":1,"title",…}` rewritten in place;
  line 2 is the header `{"type":"session","version":3,"id","title"?,"timestamp","cwd",
  "parentSession"?}`. `parentSession` is the parent's id (fork, continuation) or the path of
  its file (subagent, branch). `title_change` entries record later titles.
- Usage sits on `message` entries with `message.role == "assistant"` (`provider`, `model`,
  `usage`, `timestamp` in Unix ms) and on `model_usage` entries (`purpose`, `provider`,
  `model`, `usage`) for side calls, compaction and branch summaries included.
- `usage`: `input` (excludes cache), `output` (includes `reasoningTokens`), `cacheRead`,
  `cacheWrite`, `cttl.ephemeral1h` (part of `cacheWrite`), `orchestration`
  (`input`, `cacheRead`, `output`, billed on top), `cost.total` (oh-my-pi's USD estimate).
- Forks copy entries with their `id` and `timestamp`. The adapter skips entries of a
  session with `parentSession` dated at or before its header, so the parent keeps them.
