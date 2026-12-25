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

# [[sync]]                       # share usage with another PC, see "Sync between PCs"
# ssh = "me@laptop"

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

## Sync between PCs

Two or more PCs running TokenBurnTrack can share their usage, so each one shows the total.
It is off until you add a `[[sync]]` table to `config.toml`. Each table has either `ssh` or
`folder`, and you can have several:

```toml
[[sync]]
ssh = "me@laptop"                            # or a host from ~/.ssh/config
# remote_command = "~/.local/bin/tbt-daemon" # default: tbt-daemon

[[sync]]
folder = "~/Sync/tokenburntrack"             # absolute, or starting with ~/
```

PCs sync after each collection by the app or the daemon, so also after *Sync now*, but not
after the ones `TBT_WATCH` triggers. `tbt-daemon sync` syncs right away and reports any
target that failed, so use it to test your setup. With the systemd timer, also run
`tbt-daemon install` again after changing `[[sync]]`; see
[install.md](install.md#sync-between-pcs-and-the-systemd-service).

The first start of a version with sync upgrades the database, even if you don't use sync.
Older versions cannot open it afterwards, so copy `tbt.sqlite` first, with the app and the
daemon stopped, if you may want to go back.

### Over SSH

Only one of the two PCs needs the table: one connection syncs both directions.

1. Install `tbt-daemon` on both PCs. The other PC must run an SSH server.
2. Set up a key that works without a prompt, either without a passphrase or loaded in an
   SSH agent.
3. Connect once by hand (`ssh me@laptop`) and accept the host key.
4. Check that `ssh -o BatchMode=yes me@laptop tbt-daemon --version` prints a version. If the
   command is not found, set `remote_command` to the path of `tbt-daemon` on the other PC:
   SSH commands often run without `~/.local/bin` in `PATH`.
5. If the other PC keeps its data in a directory set with `TBT_DATA_DIR` or `XDG_DATA_HOME`,
   set `data_dir` in its `config.toml` instead. SSH commands often do not see variables from
   your shell profile, and would then sync a new, empty database without an error.
6. Add the table and run `tbt-daemon sync`.

### Over a shared folder

This works with any folder that all PCs can reach, such as Syncthing, a NAS, a cloud drive
or a USB stick.

1. Create the folder. TokenBurnTrack does not create it, and reports a missing one as an
   error. On a removable or network disk, use a subfolder: an unmounted disk can leave an
   empty mount point that looks like an empty folder.
2. Add the table on every PC, with the path the folder has there.
3. Run `tbt-daemon sync` on each PC. Usage shows up once the other PC has written its files
   and they have arrived.

The files are not encrypted: anyone who can read the folder can read what is listed below.

Files written by the systemd service are readable only by your user. If another PC opens a NAS
or USB disk as a different user and cannot read them, run `systemctl --user edit
tbt-daemon.service` and add `UMask=0022` under `[Service]`. New files then use it; delete the
PC's old directory in the folder once to have its files written again.

### What is sent

- Each API call: its ID, time, harness, provider, model, project path, token counts and the
  cost the harness reported.
- Sessions: IDs, title, project path, git branch, harness version, start and end. Titles are
  left out with `privacy = "off"`.
- Messages, as far as the sender's `privacy` setting allows. The receiver then applies its
  own setting.
- The PC's name and an ID derived from the system's machine ID, which is not sent itself.

Raw usage JSON, computed costs, prices and settings are not sent. Each PC computes costs
from its own prices, so totals can differ if the prices do.

A PC sends only the usage it read itself and does not pass on what it received. With three
or more PCs, connect each pair over SSH or let all of them use one folder.

### Known limits

- **Flatpak:** SSH sync is not supported. Use a folder and give the app write access to it:
  `flatpak override --user --filesystem=~/Sync/tokenburntrack io.VagueMotion.TokenBurnTrack`.
- **Renamed PC:** folder sync stops with an error, because the PC looks like a clone. Delete
  the `machine.json` named in the error once.
- **Cloned system:** two PCs with the same system machine ID and the same data directory path
  cannot sync; give one a new machine ID. In a shared folder, clones that also have the same name are not detected.
- **Reinstalled system or moved data directory:** the PC counts as a new one, and its Goose
  usage is counted twice on PCs that already have it. In a shared folder, delete the
  directory of the old ID.
- **Goose, Zed, Hermes and Grok data copied between PCs:** if you continue a copied session
  on both PCs, the added usage is not synced. Copied sessions can be counted twice if a PC
  received them before it read its own copy, if they arrive from two other PCs, or after the
  sending PC's database was rebuilt.
- **Generic JSONL:** each `dedup_key` must be unique across all your PCs, or calls are
  missing.
- **Message previews** that another PC already received stay there if you choose a stricter
  `privacy` level later.
