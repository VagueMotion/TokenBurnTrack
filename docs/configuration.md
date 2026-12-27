# Configuration

Settings live in `~/.config/tokenburntrack/config.toml` (the platform config directory
on macOS and Windows). Every field is optional.

```toml
privacy = "metadata_only"        # off | metadata_only | truncated_preview
sync_interval_minutes = 60       # app scheduler and long-running daemon
# data_dir = "/path/to/data"     # default: $XDG_DATA_HOME/tokenburntrack
# raw_json_retention_days = 30   # drop the stored raw usage JSON of events older than N days
check_for_updates = true         # app asks GitHub for the latest release at startup
collect_while_closed = false     # Flatpak: last answer of the background portal, set by the app
minimize_to_tray = false         # Linux: closing the window keeps the app running in the tray
# server_sync_interval_minutes = 30 # sync server: every N minutes, 5 to 1440; omitted = with each collection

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
grid, and on *Sync now*. Set `TBT_WATCH=1` to also sync shortly after log files change.

Prices come from the bundled table (`assets/prices.toml`), an optional LiteLLM import
and your own overrides. Calls to models without a price count as $0; those models are
listed under *Settings → Prices* so you can add a price.

## Synchronization with your own server

The app can combine the usage of several PCs through a sync server that you run yourself.
Each PC sends what it read from its own logs and gets the data of the others. Nothing is
sent until you connect. [Privacy](../README.md#-privacy) lists what is sent; whoever runs
the server can read it.

1. Set up [TokenBurnTrack Server](https://github.com/VagueMotion/TokenBurnTrack-server) as
   its README describes, open its web page and create your login.
2. On each PC, open *Settings → Synchronization*, enter the server address, username,
   password and a device name, and connect.

Give every PC a different device name. The server treats two PCs with the same name as one
device.

Use an `http://` address only in a network you trust, because the password and your data
can be read on the way. Anywhere else, put the server behind HTTPS or a VPN.

The first synchronization sends the whole history of this PC. After that, the interval
decides when the app synchronizes:

- **With each collection** (default): every time the app has read the logs.
- **Every N minutes**: 5 to 1440 minutes, stored as `server_sync_interval_minutes`.

*Sync with server now* does it at once. *Sync now* in the title bar reads the logs. If the
server cannot be reached, the data stays on this PC and is sent later.

`tbt-daemon` never synchronizes. What it collected is sent the next time the app does.

Costs are calculated on each PC with its own prices, so they can differ between PCs. Add
your own price overrides on every PC.

### Full sync

*Full sync* sends and gets everything again. Nothing is counted twice, except in the cases
under [Known limits](#known-limits). Run it:

- on every PC after you restored the server from a backup;
- after you changed `privacy` from `off` to another level, because messages of other PCs
  were not stored while it was `off`;
- if records were skipped, best after updating the app and the server.

### Updating

Update the server first, then the app on every PC. An updated app does not synchronize with a
server that is too old: it shows an error and changes nothing. A PC with an older app keeps
synchronizing, but gets no new Zed, Hermes Agent and Grok Build usage until it is updated.

Older versions could count Zed, Hermes Agent and Grok Build usage twice. This is repaired
session by session: once a PC that read the session has the new version and has synchronized,
the other updated PCs correct it at their next synchronization. Sessions that no updated PC has
read stay as they are.

### Login and disconnecting

The login is stored in `sync_account.json` in the data directory. It holds the server
address, username, device name and a token, but no password. Treat the file like a password:
the token gives access to the synchronized data.

*Disconnect* removes the token. Data already on the server stays there, and data from other
PCs stays in the local database. If the server cannot be reached, also log out this PC on
the server's web page. Lowering `privacy` does not remove what was already sent either.

### Known limits

- **Do not copy the data directory to another PC** that you also keep using. Both PCs would
  count as the same one, and each would miss Goose usage of the other.
- **Goose:** if you delete `tbt.sqlite` and synchronize again, Goose usage that this PC sent
  before is counted twice, because it looks like the usage of another PC.
- **Zed, Hermes Agent and Grok Build:** usage of a session is never added up across PCs.
  - If you copied their data folder to another PC and continued the same session on both, each
    of the two PCs shows its own usage of that session, and other PCs show only the larger one.
  - If you delete `tbt.sqlite`, usage that is read again can get the time of that reading, also
    on the other PCs.
  - When a session is [repaired](#updating), usage of it that only a PC no longer in use had
    read is lost.
  - A session with more than 16 MiB of usage data is skipped.
  - In rare cases a turn that a forked Grok Build session shares with its original is missing on
    another PC. A full sync on that PC brings it back.
- **Message previews:** after you raised `privacy` from `metadata_only` to
  `truncated_preview`, messages that were already synchronized stay without a preview on the
  other PCs.
- **Projects:** when a folder is later grouped into its git repository, calls that were
  already sent keep the old project path on the other PCs.
- **Session titles** can differ between two PCs that both read the same session.
