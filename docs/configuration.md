# Configuration

Settings live in `~/.config/tokenburntrack/config.toml` (the platform config directory
on macOS and Windows). Every field is optional.

```toml
privacy = "metadata_only"        # off | metadata_only | truncated_preview
sync_interval_minutes = 60       # app scheduler and long-running daemon
limits_interval_minutes = 5      # usage limits only, between syncs
# data_dir = "/path/to/data"     # default: $XDG_DATA_HOME/tokenburntrack
# raw_json_retention_days = 30   # drop the stored raw usage JSON of events older than N days
check_for_updates = true         # app asks GitHub for the latest release at startup
collect_while_closed = false     # Flatpak: last answer of the background portal, set by the app
minimize_to_tray = false         # Linux: closing the window keeps the app running in the tray

[[generic_jsonl]]
id = "llm_proxy"
display_name = "LLM proxy"
roots = ["~/.local/share/llm-proxy/logs"]
glob = "**/*.jsonl"
filter = "$.usage"
timestamp = "$.created_ms"
timestamp_format = "unix_millis" # rfc3339 (default) | unix_seconds | unix_millis
session_id = "$.session"
provider = "$.provider"
model = "$.model"
input_tokens = "$.usage.prompt_tokens"
input_includes_cache_read = true
cache_read_tokens = "$.usage.prompt_tokens_details.cached_tokens"
output_tokens = "$.usage.completion_tokens"
reported_cost = "$.cost_usd"
project_path = "$.metadata.cwd"
dedup_key = "{$.id}"
```

In `[[generic_jsonl]]` tables, values starting with `$` are paths into each JSON line;
`provider`, `model`, `session_id`, `project_path` and `git_branch` may also be
constants. `dedup_key` must be built from IDs that are stable per API call. More
examples are in
[`tests/fixtures/generic_jsonl/config.toml`](../tests/fixtures/generic_jsonl/config.toml).

The data directory is chosen in this order: `--data-dir`, `TBT_DATA_DIR`, `data_dir` in
the config, then the platform default (`~/.local/share/tokenburntrack` on Linux).

## Remembered window and view

The app remembers the window's size, position, display and whether it was maximized or
fullscreen, and stores them in `window_state.json` next to the database. A saved position
that is no longer on any connected display is ignored and the window opens centered. On
Wayland the compositor decides where windows go, so only the size and the maximized and
fullscreen state are restored there. On X11 fullscreen is restored as a window of the same
size.

It also remembers whether the top bar was last set to Cost or Tokens, and the chart
resolution, in `ui_state.json` next to the database.

## Chart resolution

For ranges of up to two days (Today, or a custom range of one or two days), the
resolution dropdown next to the date range in the top bar sets the width of each chart
bar: 1, 5, 10, 15 or 30 minutes, or 1 hour (the default). For longer ranges it offers 1,
3, 6 or 12 hours, or 1 day (the default). Resolutions that would need more than 750 bars
are left out, so 90 days starts at 3 hours. The choice is remembered separately for short
and long ranges.

The resolution only changes how stored events are grouped for display. It is separate
from `sync_interval_minutes`, which sets how often logs are read, and it applies to all
data already in the database.

## Harness locations

Each harness is read from the default location listed in [harnesses.md](harnesses.md).
To read it from somewhere else, change its roots in *Settings → Harnesses*, or set the same
environment variable the harness itself uses:

| Harness | Variable or file |
|---|---|
| Claude Code | `CLAUDE_CONFIG_DIR` |
| Codex CLI | `CODEX_HOME` |
| Gemini CLI | `GEMINI_CLI_HOME` |
| Grok Build | `GROK_HOME` |
| pi | `PI_CODING_AGENT_DIR`, `PI_CODING_AGENT_SESSION_DIR` |
| OpenCode | `XDG_DATA_HOME` |
| Cursor | `XDG_CONFIG_HOME` (Linux) |
| GitHub Copilot CLI | `COPILOT_HOME` |
| Antigravity | `GEMINI_CLI_HOME` |
| LM Studio | `~/.lmstudio-home-pointer` (a file holding LM Studio's home folder) |
| Zed Agent | `XDG_DATA_HOME` (Linux) |
| Goose | `GOOSE_PATH_ROOT`, `XDG_DATA_HOME` (not Windows) |
| DeepSeek Harness | `DSH_HOME` |
| OpenClaw | `OPENCLAW_STATE_DIR` |
| Hermes Agent | `HERMES_HOME` |
| oh-my-pi | `XDG_DATA_HOME` (Linux and macOS, used only once oh-my-pi has moved its data there) |
| Generic JSONL | `roots` in its `[[generic_jsonl]]` table |

The scheduled `tbt-daemon` does not see variables exported by your shell; see
[install.md](install.md) for passing them to it.

## Sync and prices

While the app is open it syncs at startup, every `sync_interval_minutes` on the hour
grid, and on *Sync now*. In between, every `limits_interval_minutes` it reads only the
end of recently changed Claude Code and Codex logs and stores just their usage limits, so
the Limits page stays current without a full sync. The long-running `tbt-daemon` does
the same; a daemon started by a systemd timer, launchd or Task Scheduler (`--once`)
refreshes limits only with each scheduled sync. Set `TBT_WATCH=1` to also sync shortly after log files change.

Prices come from the bundled table (`assets/prices.toml`), an optional LiteLLM import
and your own overrides. Calls to models without a price count as $0; those models are
listed under *Settings → Prices* so you can add a price.
