# Harnesses

Source files are only ever read. Changing where a harness is read from is covered in
[configuration.md](configuration.md#harness-locations).

| Harness | Reads |
|---|---|
| Claude Code | `~/.claude/projects/**/*.jsonl` (sessions and subagent runs) |
| Codex CLI | `~/.codex/sessions/YYYY/MM/DD/*.jsonl` |
| Gemini CLI | `~/.gemini/tmp/<project>/chats/*.jsonl` and legacy `session-*.json` (macOS also `~/.cache/.gemini/tmp`) |
| Grok Build | `~/.grok/agent-host/sessions/<session>/usage.json` (Grok Build 2.x) and `~/.grok/sessions/<cwd>/<session>/usage.json` (1.x; subagent sessions are skipped, their usage is already in the parent) |
| pi | `~/.pi/agent/sessions/--<cwd>--/*.jsonl` (turns a fork copied from its parent are skipped) |
| oh-my-pi | `~/.omp/agent/sessions/<project>/**/*.jsonl`, each profile's `~/.omp/profiles/<profile>/agent/sessions`, and `$XDG_DATA_HOME/omp` once oh-my-pi has moved its data there (subagent and advisor transcripts included) |
| OpenCode | `~/.local/share/opencode/opencode.db` (opened read-only) |
| Cursor | `~/.config/Cursor/User/globalStorage/state.vscdb` (opened read-only; macOS `~/Library/Application Support/Cursor`, Windows `%APPDATA%\Cursor`) |
| GitHub Copilot CLI | `~/.copilot/session-state/<session-id>/events.jsonl` |
| Antigravity | `~/.gemini/{antigravity,antigravity-insiders,antigravity-cli}/conversations/*.db` (app, Insiders and CLI; opened read-only) |
| LM Studio | `~/.lmstudio/conversations/**/*.conversation.json` (the chat window; not requests to its local server) |
| Zed Agent | `~/.local/share/zed/threads/threads.db` (Zed's own agent; opened read-only; Zed Flatpak `~/.var/app/dev.zed.Zed/data/zed/threads`, macOS `~/Library/Application Support/Zed/threads`, Windows `%LOCALAPPDATA%\Zed\threads`) |
| Goose | `~/.local/share/goose/sessions/sessions.db` (opened read-only; Windows `%APPDATA%\Block\goose\data\sessions`) |
| DeepSeek Harness | `~/.dsh/sessions/<project>/<session>/session.v4.jsonl.zstd` (the newest log generation per session; plain `.jsonl` logs too) |
| OpenClaw | `~/.openclaw/agents/<agent>/agent/openclaw-agent.sqlite` (opened read-only) |
| TRAE CLI | `~/.trae/cli/sessions/YYYY/MM/DD/*.jsonl` and `~/.trae/cli/archived_sessions` (TRAE CLI 2.x) |
| Hermes Agent | `~/.hermes/state.db` and each profile's `~/.hermes/profiles/<profile>/state.db` (opened read-only; Windows `%LOCALAPPDATA%\hermes`) |
| Generic JSONL | any JSONL log you describe in `config.toml` (see [configuration.md](configuration.md)) |

## Usage limits

The *Limits* page shows how much of each subscription limit is used, over time.

- **Codex** (and TRAE CLI, when it reports them): the 5-hour and weekly limits are in the
  session logs, so they are read with everything else, including history.
- **Claude Code** reports its 5-hour and weekly limits (and a gateway spend limit) only to
  its status line, and only for Pro, Max and Ultra plans. Click *Turn on capture* on the
  Limits page, tick *Capture usage limits* on Claude Code under *Settings → Harnesses*,
  or run `tbt-daemon statusline install`. This sets `statusLine` in `~/.claude/settings.json` to
  run `tbt-daemon statusline`, after saving a copy of the file as
  `claude_settings.json.bak` in the TokenBurnTrack config folder. It is the only file
  outside its own folders that TokenBurnTrack writes, and only when you turn this on. A
  status line you already had keeps showing: it gets the same input and its output is
  what Claude Code shows. Turning capture off (or `tbt-daemon statusline uninstall`) puts
  it back. Values are only recorded while Claude Code
  is running, and the limit fields alone go into `<data dir>/limits/claude_code.jsonl`.
  Requests Claude Code rejected for a limit show up as limit hits even without capture,
  also from before it was turned on.

## Notes per harness

**Grok Build.** Grok Build 2.x writes `usage.json` only when a turn ends, so a turn
still running shows up after it finishes. 2.x does not report a dollar amount; cost comes
from the price table. The 1.x reader was built from upstream source rather than real logs,
so treat its numbers with more caution.

**Cursor.** Treat its numbers with more caution too: the chat database format is not
documented. It reads the agent and chat
panel's per-message `tokenCount`, which Cursor does not fill in for every model, and it
does not read the `cursor-agent` CLI.

**GitHub Copilot CLI.** Built from the published event schema, not real logs. Copilot
does not write per-call usage to disk, only per-model running totals at checkpoints and at
shutdown, so each usage row covers the calls since the previous total, and only the CLI is
read, not Copilot in VS Code or other editors.

**Antigravity.** Antigravity keeps token counts in undocumented protobuf blobs, and the
field layout comes from other open-source usage trackers, not from Google. Model names
come from the model picker label (`Gemini 3.6 Flash (High)` → `gemini-3.6-flash`), or
from the response model when it extends that name (`gemini-3.1-pro-preview`), so the
thinking level is not priced separately. Messages are not read.

**LM Studio.** Models run locally, so its usage is counted but has no price unless you add
one for the `lmstudio` provider.

**Zed Agent.** Built from Zed's source, not real threads. Zed keeps only a running token
total per thread, so each usage row covers the calls since the previous read, is timed at
the thread's last update and is charged to the model the thread had selected then. Threads
run through external agents (Claude Code, Codex, Gemini CLI) are not in Zed's database;
they are counted by those harnesses. Models served by LM Studio, Ollama or llama.cpp keep
that provider, so they have no price.

**Goose.** Built from Goose's source, not real sessions. It reads Goose's per-call usage
ledger, keeps Goose's own cost only when the provider reported it, and skips sessions run
through the Claude Code, Codex, Gemini CLI, Copilot or pi providers, which those harnesses
already count. Sessions from before the ledger (Goose before schema version 15) only have
a running total, so each of their usage rows covers the calls since the previous read and
is timed at the session's last update. Models served by Goose's local providers (Ollama,
LM Studio, llama-swap, built-in local inference and the like) keep that provider, so they
have no price.

**DeepSeek Harness.** Built from DeepSeek Harness's source, not real sessions. It reads the
usage on each model reply, on failed attempts that were retried, and on compaction
summaries; session titles written by a model are not counted, since their usage is not
saved. A fork skips the rows it copied from its parent, and subagents are their own
sessions linked to their parent. The `deepseek-official`, `deepseek-account` and
`deepseek-messages` providers are priced as `deepseek`; other providers keep their name.

**OpenClaw.** Built from OpenClaw's source, not real sessions. It reads the usage OpenClaw
records on each model reply in its per-agent database, the same usage OpenClaw's own usage
report counts. Transcripts that OpenClaw has moved to cold storage (by default after 30 days
without activity) are not read, so a session that went cold before the first sync is
missing. Rows a fork copied from its parent are skipped. Replies run through a CLI backend
such as Claude CLI are in OpenClaw's transcript too, so they may also be counted by that
CLI's own harness. A PostgreSQL-backed OpenClaw is not read.

**Hermes Agent.** Built from Hermes Agent's source, not real sessions. Hermes keeps only a
running token total per session, model, provider and task (the main loop and auxiliary
calls such as title generation or vision), so each usage row covers the calls since the
previous read and is timed at the last call. Hermes's own cost estimates are not used.
Subagents are linked to the session that started them; sessions that continue after a
compression stand on their own. Models served by LM Studio or a `custom` endpoint keep that
provider, so they have no price.

**oh-my-pi.** Built from oh-my-pi's source, not real sessions. It reads the usage on each
model reply and on each side call oh-my-pi records in the session (titles, compaction,
commit messages, web search and the like). Subagent and advisor transcripts are linked to
the session that started them. A fork skips the turns it copied from its parent.
Transcripts that oh-my-pi has compressed (`.jsonl.gz`) are not read. Under Flatpak only
`~/.omp/agent/sessions` is readable, so profiles and an XDG data folder need a
`flatpak override`.

**TRAE CLI.** Built from other open-source readers' notes on TRAE CLI 2.x, not real logs.
TRAE CLI 2.x writes Codex-style rollouts, so they are read like Codex sessions. Calls
made through TRAE's own service are priced by the model's vendor (`gpt-*` as OpenAI,
`claude-*` as Anthropic and so on); other models keep the `trae` provider and have no
price. TRAE CLI 1.x and the TRAE IDE are not read: the IDE keeps its chats in an encrypted
database without token counts.
