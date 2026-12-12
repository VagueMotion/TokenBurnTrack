# Plan: Limits tab (rate-limit usage over time)

Branch: `feat/limits-tab`. This file is ignored locally through `.git/info/exclude`
(AGENTS.md: plans are not committed). Track the work in an issue.

## 1. What the harnesses record

| Harness | Where | Data | Result |
|---|---|---|---|
| Codex | rollout JSONL, `event_msg` / `token_count` → `payload.rate_limits` | `limit_id`, `plan_type`, `primary` and `secondary` windows with `used_percent`, `window_minutes` (300 / 10080) and `resets_at` (unix s); `credits`; `rate_limit_reached_type` | Full **% used** curve per window |
| Trae CLI | Same format as Codex | `rate_limits` is `null` today | Free once Trae fills it |
| Claude Code | project JSONL, only on a rejected request: `apiErrorParams.rate_limit_info` and `quotaLimits` | `status:"rejected"`, `rateLimitType` (`five_hour`, `seven_day*`), `resetsAt`, `overageStatus`. No percentage. | **Limit-hit** markers and reset times |
| Antigravity | **Unresolved, see §6** | The app shows quota, but on this machine the CLI only logs `quota_manager.go: doRefreshQuota` with no values. No quota field in `conversations/*.db`, `jetski_state.pbtxt`, `cli.log`, `log/*.log` or `~/.config/antigravity`. The only errors are server "No capacity available" (`UNAVAILABLE`), which are not account limits. | Spike first |
| Others | — | No quota data in any fixture | — |

## 2. Shared contract (agreed before parallel work starts)

### tbt-core (`event.rs`, re-exported from `lib.rs`)
```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitSample {
    pub limit_id: String,            // "codex", "claude:five_hour", "claude:seven_day_opus"
    pub window_minutes: u32,         // 300, 10080; 0 = unknown
    pub observed_at: Timestamp,
    pub used_bp: Option<u16>,        // basis points 0..=10000; None = only "rejected" known
    pub resets_at: Option<Timestamp>,
    pub status: LimitStatus,
    pub plan: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitStatus { Ok, Rejected }
```
- `ReadBatch` gets `pub limits: Vec<LimitSample>` (it is `Default`, so other adapters are unaffected).
- The percentage is integer basis points, never `f64`, so values are exact and dedup works.
- `CONTRACTS.md`: add a row for the type and a "Limits" convention paragraph.

### tbt-store, migration V4 (`schema.rs`)
```sql
CREATE TABLE limit_sample (
  id             INTEGER PRIMARY KEY,
  harness_id     <same type as usage_event.harness_id> NOT NULL REFERENCES harness,
  limit_id       TEXT    NOT NULL,
  window_minutes INTEGER NOT NULL,
  resets_at      INTEGER NOT NULL,   -- unix s, 0 = unknown
  used_bp        INTEGER NOT NULL,   -- -1 = unknown
  status         TEXT    NOT NULL,   -- 'ok' | 'rejected'
  plan           TEXT,
  first_seen     INTEGER NOT NULL,
  last_seen      INTEGER NOT NULL,
  UNIQUE (harness_id, limit_id, window_minutes, resets_at, used_bp, status)
);
CREATE INDEX limit_sample_time ON limit_sample (harness_id, first_seen);
```
- Columns use sentinels, not NULL, because SQLite treats NULLs as distinct inside `UNIQUE`.
- **Dedup by value.** Limits belong to the account, and Codex repeats one snapshot on every
  turn and in parallel sessions. Insert with `ON CONFLICT DO UPDATE SET first_seen =
  min(first_seen, excluded.first_seen), last_seen = max(last_seen, excluded.last_seen)`. This is
  idempotent and uses no session ID or path.
- No text is stored, so the rows are the same at every privacy level.

API:
```rust
impl SourceTx<'_> { pub fn insert_limit_samples(&mut self, s: &[LimitSample]) -> Result<usize>; }
impl Store {
    pub fn limit_series(&self, filter: &QueryFilter) -> Result<Vec<LimitSeries>>;
    pub fn limit_current(&self, now: Timestamp) -> Result<Vec<LimitCurrent>>;
    pub fn reset_cursors(&mut self, harness: &HarnessId) -> Result<usize>;
}
pub struct LimitSeries  { pub harness: HarnessId, pub limit_id: String, pub window_minutes: u32,
                          pub points: Vec<LimitPoint> }
pub struct LimitPoint   { pub at: Timestamp, pub used_bp: Option<u16>,
                          pub resets_at: Option<Timestamp>, pub status: LimitStatus }
pub struct LimitCurrent { pub harness: HarnessId, pub limit_id: String, pub window_minutes: u32,
                          pub latest: LimitPoint, pub plan: Option<String>,
                          pub stale: bool,                  // resets_at < now
                          pub rejected_in_window: u32 }
```
`limit_series` honours the time range and the harness filter, and ignores project and model.

## 3. Behaviour per component

- **Codex adapter** (`codex.rs`, `token_count()` ~l.347). Read `payload.rate_limits` (missing
  or `null` means none). Each of `primary` and `secondary` becomes one sample with `observed_at`
  = the line timestamp, `used_bp = round(used_percent * 100)`, `resets_at` from unix s, and
  `plan = plan_type`. Set `status = Rejected` when `rate_limit_reached_type` is non-null.
  Trae shares this parser.
- **Claude Code adapter** (`claude_code.rs`). Lines with `apiErrorParams.rate_limit_info` or
  `quotaLimits` (one per line, prefer `rate_limit_info`) produce one `Rejected` sample:
  `five_hour` → (`claude:five_hour`, 300), `seven_day` → 10080, `seven_day_*` →
  (`claude:<type>`, 10080), anything unknown → (`claude:<raw>`, 0).
- **Collector** (`pipeline.rs`, next to `tx.insert_events` ~l.620). Call
  `tx.insert_limit_samples(&batch.limits)` in the same `SourceTx`. **Backfill:** a one-time
  `reset_cursors` for `codex`, `trae_cli` and `claude_code`, guarded by a store meta flag so it
  runs once after V4. Ingest is idempotent, so this is a re-read and never a double count.
- **App.** Add `Page::Limits` (gauge icon) to `pages/mod.rs`, `workspace.rs` and the new
  `pages/limits.rs`. Add `limit_series` and `limit_current` to `DataSource` (`data.rs`), with
  implementations in `data/store.rs` and `data/mock.rs`.
  1. Current-window cards: "Codex · 5-hour · 24% · resets in 2 h 13 m" with a progress bar.
     Claude cards: "5-hour limit hit N× in range · resets 14:00". Stale cards: "reset · no data
     since".
  2. Step chart of % used (y fixed at 0–100), one line per window. Each value holds until the
     next sample and drops to 0 at `resets_at`, with dashed reset markers. This needs a step
     mode and a fixed y-domain in `charts/line.rs`.
  3. A limit-hit lane: red markers for `Rejected` samples on the same time axis.
  Filters: time and harness on; project and model disabled on this page.
- **Docs.** Add a "Limits" column to `docs/harnesses.md`. No Flatpak change, because no new
  paths are read.

## 4. Sub-agent work split

Each agent works in its own git worktree (`isolation: worktree`) branched from
`feat/limits-tab`, owns only the files listed, and finishes with
`scripts/check.sh <its crates>` green. Each one is a separate PR to `master`.

| # | Agent | Phase | Owns | Depends on | Delivers |
|---|---|---|---|---|---|
| A | **Foundation** | 1 | `tbt-core/src/event.rs`, `adapter.rs`, `lib.rs`, `CONTRACTS.md`; `tbt-store/src/schema.rs`, `ingest.rs`, `query.rs`, `api.rs`, new `limits.rs` | — | §2 exactly: types, V4, insert/query/reset API, unit tests (dedup, idempotent re-insert, stale, filter) |
| E | **Antigravity spike** | 1 (parallel to A) | none, read-only research | — | A report: where Antigravity keeps quota (GUI app storage, CLI state, protobuf blobs, cache), sample shape, and whether it is on disk at all. No code. Must not write to `~/.gemini`. |
| B | **Codex + collector** | 2 | `tbt-adapters/src/codex.rs`, Codex/Trae snapshots, `tbt-collector/src/pipeline.rs`, backfill flag | A | Parsing, wiring, one-time cursor reset, updated insta snapshots, collector test proving no double count |
| C | **Claude Code** | 2 | `tbt-adapters/src/claude_code.rs`, `scripts/anonymize.py`, new `tests/fixtures/claude_code/<ver>/`, its snapshots | A | Enum allowlist in the anonymizer (`status`, `rateLimitType`, `overageStatus`), a new fixture (the old one's `rateLimitType` is scrambled; don't edit it), parsing and snapshots. Grep the fixture for home paths and names. |
| D | **App** | 2 | `tbt-app/src/pages/limits.rs`, `pages/mod.rs`, `workspace.rs`, `data.rs`, `data/*.rs`, `charts/line.rs`, `docs/harnesses.md` | A | Page, DataSource methods, mock data, step chart, docs. Never runs the app against live dirs; uses the `fixture_db` example with a scratch `TBT_DATA_DIR`. |
| F | **Antigravity adapter** | 3 (optional) | `tbt-adapters/src/antigravity.rs`, a new fixture | A, and E finding a persisted source | Same as B for Antigravity |

Phase 3 (main session): merge order A → B, C, D → F; run `scripts/check.sh` for the whole
workspace; build `fixture_db` into a scratch dir; ask the user for a screenshot of the tab.

## 5. Rules every agent gets
- `scripts/cargo`, never `cargo`; clippy `-D warnings`.
- Never write to harness dirs or the live data/config dir; no `tbt-daemon install`; no
  `dbus-run-session`; kill only PIDs it started.
- No f64 for money; time is UTC `jiff::Timestamp`; dedup keys never from session or path.
- No explanatory or change-describing comments; no doc comments on new items.
- No new dependencies without a reason.

## 6. Open questions
- **Antigravity source:** the CLI refreshes quota from the server without persisting the
  values. If agent E finds no on-disk source, the only route is querying the running local
  Antigravity server. That stays on the machine but is a live probe, not log reading, so it is
  a design change for the user to decide.
- **Multiple accounts:** the logs don't identify the account, so accounts with the same
  `limit_id` merge. Accepted for v1; `plan` is shown as a hint.
- **Codex credits** (`credits.balance`): out of scope for v1?
- **Claude Code percentages** exist only in live status-line input. Capturing them would need
  a hook in `~/.claude`, which breaks the read-only rule. Out of scope.
