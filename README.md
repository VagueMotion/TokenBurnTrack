<p align="center">
  <img src="packaging/icons/io.VagueMotion.TokenBurnTrack.svg" alt="TokenBurnTrack icon" width="128">
</p>

<h1 align="center">TokenBurnTrack</h1>

<p align="center">
  <a href="LICENSE"><img alt="License: GPL-3.0-or-later" src="https://img.shields.io/badge/license-GPL--3.0--or--later-blue"></a>
  <img alt="Linux, macOS, Windows" src="https://img.shields.io/badge/platform-Linux%20%7C%20macOS%20%7C%20Windows-lightgrey">
</p>

<p align="center">
  <img src="docs/images/dashboard.png" alt="TokenBurnTrack dashboard" width="900">
</p>

<p align="center">
  <img src="docs/images/demo.gif" alt="Demo: the dashboard, the cost and tokens toggle, models, projects and sessions" width="900">
</p>

<p align="center">
  See what your AI coding agents cost: token usage and spend from their own logs, kept in a
  local database and shown in one desktop app.
</p>

<p align="center">
  <a href="#-quick-start">Install</a> ·
  <a href="#-how-it-works">How it works</a> ·
  <a href="#-features">Features</a> ·
  <a href="#-screenshots">Screenshots</a> ·
  <a href="#-supported-harnesses">Harnesses</a> ·
  <a href="#-privacy">Privacy</a> ·
  <a href="#-sync-between-pcs">Sync</a> ·
  <a href="docs/configuration.md">Configuration</a>
</p>

> [!NOTE]
> Your usage data stays on your machine unless you connect your own sync server.
> TokenBurnTrack only reads the agents' log files, and keeps your history after the agents
> delete or rotate them.

## 🚀 Quick start

Download from the [latest release](https://github.com/VagueMotion/TokenBurnTrack/releases/latest):

| Platform | App | Download |
|---|---|---|
| Windows | `TokenBurnTrack-<version>-windows-x64.exe` | [![Download for Windows](https://img.shields.io/badge/Download-0078D4?style=for-the-badge&logo=data:image/svg%2bxml;base64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCAyNCAyNCIgcm9sZT0iaW1nIj48ZyBmaWxsPSIjZmZmIj48cmVjdCB4PSIwIiB5PSIwIiB3aWR0aD0iMTEuNCIgaGVpZ2h0PSIxMS40Ii8+PHJlY3QgeD0iMTIuNiIgeT0iMCIgd2lkdGg9IjExLjQiIGhlaWdodD0iMTEuNCIvPjxyZWN0IHg9IjAiIHk9IjEyLjYiIHdpZHRoPSIxMS40IiBoZWlnaHQ9IjExLjQiLz48cmVjdCB4PSIxMi42IiB5PSIxMi42IiB3aWR0aD0iMTEuNCIgaGVpZ2h0PSIxMS40Ii8+PC9nPjwvc3ZnPgo=)](https://github.com/VagueMotion/TokenBurnTrack/releases/download/v1.3.1/TokenBurnTrack-1.3.1-windows-x64.exe) |
| macOS | `TokenBurnTrack-<version>-macos-universal.dmg` | [![Download for macOS](https://img.shields.io/badge/Download-000000?style=for-the-badge&logo=apple&logoColor=white)](https://github.com/VagueMotion/TokenBurnTrack/releases/download/v1.3.1/TokenBurnTrack-1.3.1-macos-universal.dmg) |
| Linux | `TokenBurnTrack-<version>-x86_64.flatpak` (preferred) or `.AppImage` | [![Download Flatpak for Linux](https://img.shields.io/badge/Download%20Flatpak-FCC624?style=for-the-badge&logo=linux&logoColor=black)](https://github.com/VagueMotion/TokenBurnTrack/releases/download/v1.3.1/TokenBurnTrack-1.3.1-x86_64.flatpak) [![Download AppImage for Linux](https://img.shields.io/badge/Download%20AppImage-FCC624?style=for-the-badge&logo=linux&logoColor=black)](https://github.com/VagueMotion/TokenBurnTrack/releases/download/v1.3.1/TokenBurnTrack-1.3.1-x86_64.AppImage) |

The app reads the logs on startup, every hour and on *Sync now*, but only while it is
open. The daemon (`tbt-daemon`) is a small collector without a window that runs once an
hour in the background, so usage is still recorded when the app is closed, before some agents
delete their old logs. It is optional. Run it with `uninstall` to remove it.

### <img src="docs/images/platforms/windows.svg" alt="" height="20"> Windows

Run `TokenBurnTrack-<version>-windows-x64.exe`.

Daemon: put `tbt-daemon-<version>-windows-x64.exe` somewhere it will stay (the
schedule points at that path) and run it with `install`.

### <img src="docs/images/platforms/macos.svg" alt="" height="20"> macOS

Open the `.dmg` and drag TokenBurnTrack to Applications.

Daemon:

```sh
/Applications/TokenBurnTrack.app/Contents/MacOS/tbt-daemon install
```

### <img src="docs/images/platforms/linux.svg" alt="" height="20"> Linux

**Flatpak (preferred)**

```sh
flatpak install --user TokenBurnTrack-<version>-x86_64.flatpak
flatpak run io.VagueMotion.TokenBurnTrack
```

Daemon: turn on *Settings → General → Collect while closed*.

**AppImage**

```sh
chmod +x TokenBurnTrack-<version>-x86_64.AppImage
./TokenBurnTrack-<version>-x86_64.AppImage
```

Daemon:

```sh
install -Dm755 tbt-daemon-<version>-linux-x86_64 ~/.local/bin/tbt-daemon
~/.local/bin/tbt-daemon install
```

**From source** (needs a Wayland session)

```sh
scripts/cargo build --release
install -Dm755 target/release/tbt-app ~/.local/bin/tbt-app
install -Dm755 target/release/tbt-daemon ~/.local/bin/tbt-daemon
~/.local/bin/tbt-daemon install --app ~/.local/bin/tbt-app
```

System dependencies, what `install` writes and the daemon options are in
[docs/install.md](docs/install.md), settings in
[docs/configuration.md](docs/configuration.md), and tests and release builds in
[docs/development.md](docs/development.md).

## 🧭 How it works

1. **Read.** Adapters read the local logs of your coding agents. The logs are never
   modified.
2. **Store.** Every API call becomes a row in a local SQLite database, priced at the
   rate that applied on that day.
3. **Show.** The desktop app charts cost and tokens by harness, model, project and
   session. `tbt-daemon` can keep collecting while the app is closed.

## ✨ Features

- **Incremental, idempotent collection.** Each run reads only what is new, a re-run
  never counts anything twice, and a machine that slept catches up on the next run.
- **Session linking.** Resumed and forked sessions are linked instead of double counted;
  subagent runs are linked to the session that started them.
- **Projects by git repository.** Sessions run in a subdirectory or a worktree count toward
  the main checkout's project, also after the folder is deleted if it was seen before, is a
  Claude Code `.claude/worktrees` worktree, or git still lists it. A deleted herdr or T3
  worktree counts toward the repository its path names, if exactly one known project
  matches and it still exists.
- **Per-call cost.** Bundled prices, an optional LiteLLM import and your own overrides,
  versioned by date so a price change does not rewrite old costs. When a harness logs
  its own cost, both values are kept.
- **Dashboards.** KPIs, usage by harness and by token type (per day, per hour or down
  to one minute), top models and projects, and a daily activity heatmap of the last year,
  each by cost or by tokens. Also a sessions table with session detail, and CSV/JSON
  export.
- **Background collector.** `tbt-daemon` runs from a systemd user timer, a launchd agent
  or a Windows scheduled task, and shares a lock with the app so only one ingests at a
  time.
- **Optional synchronization.** Combine the usage of several PCs through a
  [server you run yourself](#-sync-between-pcs).

## 🖼️ Screenshots

| Models | Sessions |
|---|---|
| <img src="docs/images/models.png" alt="Models page with cost and tokens by model"> | <img src="docs/images/sessions.png" alt="Sessions table"> |

The screenshots use anonymized fixture data.

## 🔌 Supported harnesses

| Harness | State | Info |
|---|---|---|
| Claude Code | ✅ | Passive reader `~/.claude/projects/**/*.jsonl` |
| Codex CLI | ✅ | Passive reader `~/.codex/sessions/**/*.jsonl` |
| OpenCode | ✅ | Passive reader `~/.local/share/opencode/opencode.db` |
| LM Studio | ✅ | Passive reader `~/.lmstudio/conversations/**/*.conversation.json` |
| Gemini CLI | ✅ | Passive reader `~/.gemini/tmp/<project>/chats/*.jsonl` |
| Grok Build | ✅ | Passive reader `~/.grok/agent-host/sessions/*/usage.json` (2.x) and `~/.grok/sessions/**/usage.json` (1.x) |
| pi | ✅ | Passive reader `~/.pi/agent/sessions/**/*.jsonl` |
| oh-my-pi | ✅ | Passive reader `~/.omp/agent/sessions/**/*.jsonl` |
| Cursor | ✅ | Passive reader `~/.config/Cursor/User/globalStorage/state.vscdb` |
| GitHub Copilot CLI | ✅ | Passive reader `~/.copilot/session-state/*/events.jsonl` |
| Antigravity | ✅ | Passive reader `~/.gemini/antigravity*/conversations/*.db` |
| Zed Agent | ✅ | Passive reader `~/.local/share/zed/threads/threads.db` |
| Goose | ✅ | Passive reader `~/.local/share/goose/sessions/sessions.db` |
| DeepSeek Harness | ✅ | Passive reader `~/.dsh/sessions/**/session.v*.jsonl.zstd` |
| OpenClaw | ✅ | Passive reader `~/.openclaw/agents/*/agent/openclaw-agent.sqlite` |
| TRAE CLI | ✅ | Passive reader `~/.trae/cli/sessions/**/*.jsonl` (TRAE CLI 2.x; not the TRAE IDE) |
| Hermes Agent | ✅ | Passive reader `~/.hermes/state.db` and `~/.hermes/profiles/*/state.db` |
| Generic JSONL | ⚙️ | Passive reader for any JSONL log described in `config.toml` |

✅ tested on real logs · ⚙️ format defined by you.
Paths per platform and per-harness caveats are in [docs/harnesses.md](docs/harnesses.md),
and how to read a harness from another location in
[docs/configuration.md](docs/configuration.md#harness-locations).

## 🔄 Sync between PCs

[TokenBurnTrack Server](https://github.com/VagueMotion/TokenBurnTrack-server) is an optional,
self-hosted server that passes usage data between your PCs, so each one shows the total. It
runs as one small Docker container and stores the usage data in a single SQLite file.

1. Run the server and create your login on its web page.
2. On each PC, connect to it in *Settings → Synchronization*.

The setup, updates and known limits are in [docs/sync.md](docs/sync.md).

## 🔒 Privacy

Everything stays on your machine unless you connect a sync server. The data directory
(`~/.local/share/tokenburntrack` on Linux) holds:

- `tbt.sqlite`: sessions, one row per API call (time, harness, provider, model, token
  counts by type, computed and reported cost, project path, git branch, and the raw
  usage JSON unless `raw_json_retention_days` drops it), hourly rollups, prices and a
  log of ingest runs;
- `collector.lock`: the lock shared by the app and the daemon;
- `daemon.lock`: held by a long-running `tbt-daemon`, so only one runs per data
  directory;
- `sync_account.json` and `sync.lock`: only if you use a sync server, its address, your
  login (a token, never the password) and the fingerprint of the certificate you trusted, and
  a lock so only one synchronization runs;
- `window_state.json` and `ui_state.json`: the remembered window and view;
- `price_updates.json`: when prices were last updated automatically, and which models still
  had no price then;
- `logs/`: daily-rotated daemon logs (30 days kept).

Message content depends on the `privacy` setting:

| Level | Stored per message |
|---|---|
| `off` | nothing |
| `metadata_only` (default) | role, kind, tool name, timestamps; no text |
| `truncated_preview` | the above plus the first 280 characters of the text |

The app makes three kinds of request:

- At startup it asks GitHub for the latest release to tell you about a new version. Turn
  this off in *Settings → General* or with `check_for_updates = false`.
- It downloads LiteLLM's public price list when a model has no price, while the app is open.
  Turn this off in *Settings → Prices* or with `update_prices_for_new_models = false`. The
  list is also downloaded when you click the import there, or once a day if you turn that on.
- If you connect a sync server in *Settings → Synchronization*, the app exchanges usage
  data with that server. Without one, no usage data is sent anywhere.

What the sync server gets depends on the same `privacy` setting:

| Level | Sent to your sync server |
|---|---|
| `off` | sessions (IDs and links between them, project path, git branch, harness version, times) and API calls (ID, time, harness, provider, model, token counts, cost reported by the harness, project path); no messages |
| `metadata_only` (default) | the above plus ID, role, kind, tool name and time of each message; no message text and no session titles |
| `truncated_preview` | the above plus session titles and the stored message previews |

For LM Studio, the ID of a user message contains a short hash of its text. It does not show
the text, but someone could use it to check a guess.

The server also gets your username and the device name. The raw usage JSON and the costs
calculated by the app are never sent. Whoever runs the server can read everything it
stores. `tbt-daemon` never synchronizes, and the systemd unit runs it without network
access.

## 📄 License

Copyright (C) 2026 vaguemotion

TokenBurnTrack is free software: you can redistribute it and/or modify it under the
terms of the GNU General Public License as published by the Free Software Foundation,
either version 3 of the License, or (at your option) any later version. See
[`LICENSE`](LICENSE).
