# Plan: Limits tab

Goal: show how much of each subscription limit is used, over time, starting with
**Claude Code**. Codex and Antigravity follow.

## 1. Where Claude Code's limit data is

| Source | Data | Verdict |
|---|---|---|
| **Status-line stdin** (documented, code.claude.com/docs/en/statusline) | `rate_limits.five_hour` and `rate_limits.seven_day`, each `{ used_percentage: 0–100 float, resets_at: unix s }`; gateway only: `spend_limit { used_percentage, resets_at, used_usd, limit_usd, period }`. Present for Pro, Max and Ultra after the first API response; each window may be missing; a window is dropped once its reset time passes. | **Primary source.** Live percentages, but only while Claude Code runs and only if TBT is in the status-line chain. |
| Project JSONL (already read) | Only on a rejected request: `apiErrorParams.rate_limit_info` / `quotaLimits` with `status:"rejected"`, `rateLimitType`, `resetsAt` | **Secondary.** Limit-hit markers, including history from before capture existed. |
| Hook inputs | No limit data (`StopFailure.error = "rate_limit"` only) | No |
| `~/.claude/stats-cache.json` | Token and cost totals for `/usage` | No |
| Agent SDK `/usage` → `usage_report` | Percentages, but it needs a running SDK session and is experimental | No |
| `api.anthropic.com/api/oauth/usage` with the OAuth token | Percentages | **Rejected.** It sends the user's credentials off the machine, which breaks the product's core promise. |

Nothing on disk holds the percentages, so TBT has to capture them from the status line.

## 2. Claude Code capture: `tbt-daemon statusline`

A new subcommand that Claude Code runs as its `statusLine.command`:

1. Read stdin (the status-line JSON).
2. If `rate_limits` is present and differs from the last written values, append one line to
   the spool `<data_dir>/limits/claude_code.jsonl`:
   `{"v":1,"at":"<UTC now>","five_hour":{"used_percentage":23.5,"resets_at":1738425600},"seven_day":{…},"spend_limit":{…}}`
   Only limit fields go in, never the session, cwd, model or transcript path. The last values
   are kept in `<data_dir>/limits/claude_code.last`, so an unchanged refresh costs one small
   read.
3. **Chain:** if a previous status-line command was saved at install, run it with the same
   stdin and print its stdout. Otherwise print nothing. A user who already has a status line
   (this machine has Orca's) keeps it.
4. **It must never break the status line.** Any error falls through to step 3 silently, there
   is a hard time budget (~50 ms for our part), and no DB access or collector lock, just an
   append to the spool.

### Install (opt-in, user-triggered)

- `tbt-daemon statusline install [--dry-run]` and `tbt-daemon statusline uninstall [--dry-run]`.
- Install backs up `~/.claude/settings.json`, saves the current `statusLine` object to
  `<config_dir>/claude_statusline_prev.json`, and sets `statusLine.command` to
  `<tbt-daemon path> statusline`. Uninstall restores the saved object.
- This is the only TBT write into `~/.claude`. It is a config file, not a log, and happens only
  on explicit user action. `docs/` and the Settings page say so. Agents only ever run
  `--dry-run`.
- App: under Settings → Claude Code, a "Capture usage limits" toggle that runs the same code,
  with a confirmation that names the file being changed.
- Flatpak: Claude Code runs on the host, so the command must be
  `flatpak run --command=tbt-daemon io.VagueMotion.TokenBurnTrack statusline`. Startup is
  slow, so measure it; if it is too slow, document a host install of `tbt-daemon`. The spool
  lives in the Flatpak's data dir, which the daemon resolves itself.

### Ingest

- The Claude Code adapter discovers the spool as one more `JsonlFile` source (path from
  `tbt_store::paths`), with the normal incremental `FileCursor`. Each line becomes up to three
  samples: `claude:five_hour` (300 min), `claude:seven_day` (10080), and
  `claude:spend_<period>`.
- Rejections in project JSONL become `Rejected` samples with the same `limit_id` mapping, so
  hits line up with the curve.
- The spool is never rotated by the capture. The daemon may truncate it after a successful
  ingest (the cursor handles `Truncated`). Lines are tiny and written only on change, so this
  is optional.

## 3. Shared model (all harnesses)

### tbt-core
```rust
pub struct LimitSample {
    pub limit_id: String,            // "claude:five_hour", "codex:primary", …
    pub window_minutes: u32,         // 300, 10080; 0 = unknown or monthly
    pub observed_at: Timestamp,
    pub used_bp: Option<u16>,        // basis points 0..=10000; None = only "rejected" known
    pub resets_at: Option<Timestamp>,
    pub status: LimitStatus,         // Ok | Rejected
    pub plan: Option<String>,
}
```
`ReadBatch.limits: Vec<LimitSample>`. Update `CONTRACTS.md`.

### tbt-store, migration V4
```sql
CREATE TABLE limit_sample (
  id INTEGER PRIMARY KEY,
  harness_id TEXT NOT NULL REFERENCES harness(id),
  limit_id TEXT NOT NULL, window_minutes INTEGER NOT NULL,
  resets_at INTEGER NOT NULL,           -- unix s, 0 = unknown
  used_bp INTEGER NOT NULL,             -- -1 = unknown
  status TEXT NOT NULL, plan TEXT,
  first_seen TEXT NOT NULL, last_seen TEXT NOT NULL,
  UNIQUE (harness_id, limit_id, window_minutes, resets_at, used_bp, status)
);
CREATE INDEX limit_sample_time ON limit_sample (harness_id, first_seen);
```
Dedup is by value with an upsert on `first_seen` / `last_seen`: idempotent, no session or path
in the key. API: `SourceTx::insert_limit_samples`, `Store::limit_series(&QueryFilter)`,
`Store::limit_current(now)` (latest per window, `stale` when `resets_at < now`),
`Store::reset_cursors(&HarnessId)`.

## 4. Limits tab (tbt-app)

`Page::Limits`, gauge icon, listed second after Dashboard.

1. **Now**: one card per window, for example "Claude Code · 5-hour · 23% · resets in 2 h 13 m"
   with a bar, and "Claude Code · weekly · 41% · resets Fri 09:00". If `stale`: "reset at
   14:00 · no data since". If capture is off: a card explaining it, with a button to Settings.
2. **% used over time**: a step chart with y fixed at 0–100, one line per window. Values hold
   until the next sample and drop to 0 at `resets_at`. Dashed reset markers.
3. **Limit hits**: a lane of red markers for `Rejected` samples, plus a small table (when,
   window, reset time).

Filters: time range and harness only.

## 5. Other harnesses (after Claude Code)

- **Codex**: `token_count.rate_limits.primary` / `.secondary` (`used_percent`,
  `window_minutes`, `resets_at`, `plan_type`) are already in the logs, so there is no capture
  step. Needs a one-time `reset_cursors` backfill. Trae shares the parser (its value is
  `null` today).
- **Antigravity**: the CLI refreshes quota (`quota_manager.go`) but writes no values to disk
  on this machine. Starts as a read-only spike; see open questions.

## 6. Sub-agent work split

Each agent works in its own worktree from `feat/limits-tab`, owns only its files, finishes
with `scripts/check.sh <crates>` green, and is a separate PR.

| Phase | Agent | Owns | Delivers |
|---|---|---|---|
| 1 | **A: Model + store** | `tbt-core` (`event.rs`, `adapter.rs`, `lib.rs`, `CONTRACTS.md`); `tbt-store` (`schema.rs`, `ingest.rs`, `query.rs`, `api.rs`, `paths.rs` for the spool path) | §3 exactly, with tests for dedup, re-insert, stale and filters |
| 1 | **S: Status-line capture** | `tbt-daemon/src/statusline.rs` (new), `main.rs` subcommand wiring, its tests | §2 capture, chaining, time budget, `install`/`uninstall` with backup and `--dry-run`. Tests run against a temp `HOME` and data dir; it never touches the real `~/.claude`. The spool format in §2 is the contract with C. |
| 2 | **C: Claude Code ingest** | `tbt-adapters/src/claude_code.rs`, `scripts/anonymize.py` (enum allowlist), new `tests/fixtures/claude_code/<ver>/` (with a spool file), snapshots | Spool source and rejection parsing → `LimitSample`s; collector call to `insert_limit_samples` in `tbt-collector/src/pipeline.rs` |
| 2 | **D: App** | `tbt-app` (`pages/limits.rs`, `pages/mod.rs`, `workspace.rs`, `data.rs`, `data/*`, `charts/line.rs` step mode, Settings toggle), `docs/harnesses.md`, `docs/install.md` | §4 and the Settings toggle; mock data; uses the `fixture_db` example in a scratch `TBT_DATA_DIR` |
| 3 | **B: Codex** | `tbt-adapters/src/codex.rs`, snapshots, backfill flag | §5 Codex |
| 3 | **E: Antigravity spike** | read-only | Where quota lives, or that it doesn't |

A and S can run in parallel (S depends only on the spool format). C and D start after A.
B and E are not on the Claude Code path.

Every agent gets: `scripts/cargo` only; no writes to harness dirs or the live data/config
dir; `install`/`uninstall` only with `--dry-run` or a temp `HOME`; no `dbus-run-session`;
kill only its own PIDs; no f64 money; no explanatory comments or doc comments; no new
dependencies without a reason.

## 7. Open questions

1. **Writing `~/.claude/settings.json` on opt-in**: acceptable, or should TBT only show the
   snippet for the user to paste?
2. **Flatpak startup time** for the status-line command: measure before choosing.
3. **Multiple Claude accounts**: the status line doesn't identify the account; fine for v1?
4. **Antigravity**: if no on-disk source exists, querying the running local Antigravity
   process is the only route. It stays on the machine but is a live probe.
