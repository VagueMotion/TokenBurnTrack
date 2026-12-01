import calendar, json, os, sqlite3, sys, time

HOME = os.path.join(os.path.dirname(os.path.abspath(__file__)), "2026.12.1", "home")

DDL = """
CREATE TABLE schema_version (
    version INTEGER NOT NULL
);
CREATE TABLE system_prompts (
    hash TEXT PRIMARY KEY,
    prompt TEXT NOT NULL
);
CREATE TABLE sessions (
    id TEXT PRIMARY KEY,
    runtime_revision INTEGER NOT NULL DEFAULT 0,
    runtime_generation INTEGER NOT NULL DEFAULT 0,
    source TEXT NOT NULL,
    created_source TEXT,
    user_id TEXT,
    session_key TEXT,
    chat_id TEXT,
    chat_type TEXT,
    thread_id TEXT,
    display_name TEXT,
    origin_json TEXT,
    expiry_finalized INTEGER DEFAULT 0,
    model TEXT,
    model_config TEXT,
    system_prompt TEXT,
    system_prompt_hash TEXT,
    parent_session_id TEXT,
    started_at REAL NOT NULL,
    ended_at REAL,
    end_reason TEXT,
    message_count INTEGER DEFAULT 0,
    tool_call_count INTEGER DEFAULT 0,
    input_tokens INTEGER DEFAULT 0,
    output_tokens INTEGER DEFAULT 0,
    cache_read_tokens INTEGER DEFAULT 0,
    cache_write_tokens INTEGER DEFAULT 0,
    reasoning_tokens INTEGER DEFAULT 0,
    cwd TEXT,
    git_branch TEXT,
    git_repo_root TEXT,
    git_metadata_generation INTEGER NOT NULL DEFAULT 0,
    billing_provider TEXT,
    billing_base_url TEXT,
    billing_mode TEXT,
    estimated_cost_usd REAL,
    actual_cost_usd REAL,
    cost_status TEXT,
    cost_source TEXT,
    pricing_version TEXT,
    title TEXT,
    title_source TEXT,
    last_activity_at REAL,
    last_activity_description TEXT,
    last_activity_provenance TEXT,
    api_call_count INTEGER DEFAULT 0,
    handoff_state TEXT,
    handoff_platform TEXT,
    handoff_error TEXT,
    compression_failure_cooldown_until REAL,
    compression_failure_error TEXT,
    compression_fallback_streak INTEGER NOT NULL DEFAULT 0,
    compression_ineffective_count INTEGER NOT NULL DEFAULT 0,
    compression_recovery_deadline REAL,
    compression_overload_streak INTEGER NOT NULL DEFAULT 0,
    profile_name TEXT,
    transport_profile TEXT,
    rewind_count INTEGER NOT NULL DEFAULT 0,
    archived INTEGER NOT NULL DEFAULT 0,
    auto_archived INTEGER NOT NULL DEFAULT 0,
    pinned INTEGER NOT NULL DEFAULT 0,
    hidden INTEGER NOT NULL DEFAULT 0,
    last_read_at REAL,
    tool_names TEXT,
    transcript_revision INTEGER NOT NULL DEFAULT 0,
    prompt_cache_clock TEXT,
    FOREIGN KEY (parent_session_id) REFERENCES sessions(id),
    FOREIGN KEY (system_prompt_hash) REFERENCES system_prompts(hash)
);
CREATE TABLE session_model_usage (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    model TEXT NOT NULL,
    billing_provider TEXT NOT NULL DEFAULT '',
    billing_base_url TEXT NOT NULL DEFAULT '',
    billing_mode TEXT NOT NULL DEFAULT '',
    task TEXT NOT NULL DEFAULT '',
    api_call_count INTEGER NOT NULL DEFAULT 0,
    input_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens INTEGER NOT NULL DEFAULT 0,
    cache_write_tokens INTEGER NOT NULL DEFAULT 0,
    reasoning_tokens INTEGER NOT NULL DEFAULT 0,
    estimated_cost_usd REAL NOT NULL DEFAULT 0,
    actual_cost_usd REAL NOT NULL DEFAULT 0,
    cost_status TEXT,
    cost_source TEXT,
    first_seen REAL,
    last_seen REAL,
    PRIMARY KEY (session_id, model, billing_provider, billing_base_url, billing_mode, task)
);
CREATE INDEX idx_session_model_usage_session ON session_model_usage(session_id);
CREATE INDEX idx_session_model_usage_model ON session_model_usage(model);
"""

MAIN = "20261120_091500_a1b2c3"
SUB = "20261120_093000_d4e5f6"
COMPRESSED = "20261120_094800_0a1b2c"
LEGACY = "20261018_140000_9f8e7d"
GATEWAY = "20261122_080000_c3d4e5"


def t(s):
    return float(calendar.timegm(time.strptime(s, "%Y-%m-%d %H:%M:%S")))


# id, source, parent, model_config, title, cwd, branch, started, ended, end_reason, last_activity
SESSIONS = {
    "state.db": [
        (MAIN, "cli", None, {"reasoning_effort": "medium"}, "Lorem ipsum refactor",
         "/home/user/projects/lorem", "main", "2026-11-20 09:15:00", "2026-11-20 09:48:00",
         "compression", "2026-11-20 09:47:30"),
        (SUB, "subagent", MAIN, {"_delegate_from": MAIN}, None,
         "/home/user/projects/lorem", "main", "2026-11-20 09:30:00", "2026-11-20 09:36:00",
         None, None),
        (COMPRESSED, "cli", MAIN, None, "Lorem ipsum refactor #2",
         "/home/user/projects/lorem", "main", "2026-11-20 09:48:00", None, None,
         "2026-11-20 10:05:00"),
        (LEGACY, "cli", None, None, "Duis aute irure", "/home/user/projects/dolor", None,
         "2026-10-18 14:00:00", None, None, "2026-10-18 14:05:09"),
    ],
    "profiles/work/state.db": [
        (GATEWAY, "telegram", None, None, "Sunt in culpa", None, None,
         "2026-11-22 08:00:00", None, None, "2026-11-22 08:04:00"),
    ],
}

# session, model, provider, base_url, mode, task, calls, in, out, cache_read, cache_write, reasoning, last_seen
USAGE = {
    "state.db": [
        (MAIN, "claude-sonnet-4-5", "anthropic", "https://api.anthropic.com", "official_docs_snapshot", "",
         6, 4200, 3100, 52000, 8800, 900, "2026-11-20 09:31:10"),
        (MAIN, "gpt-5.1-codex", "openai-codex", "https://chatgpt.com/backend-api/codex", "subscription_included", "",
         3, 2100, 1500, 12000, 0, 600, "2026-11-20 09:47:30"),
        (MAIN, "google/gemini-2.5-flash", "openrouter", "https://openrouter.ai/api/v1", "official_models_api",
         "title_generation", 1, 380, 12, 0, 0, 0, "2026-11-20 09:15:20"),
        (MAIN, "google/gemini-2.5-flash", "openrouter", "https://openrouter.ai/api/v1", "official_models_api",
         "vision", 1, 0, 0, 0, 0, 0, "2026-11-20 09:20:00"),
        (SUB, "deepseek-chat", "deepseek", "https://api.deepseek.com/v1", "official_docs_snapshot", "",
         4, 1800, 700, 6400, 0, 0, "2026-11-20 09:36:00"),
        (COMPRESSED, "qwen3-coder-30b", "lmstudio", "http://localhost:1234/v1", "unknown", "",
         2, 5200, 640, 0, 0, 0, "2026-11-20 10:05:00"),
        (LEGACY, "unknown", "", "", "", "", 0, 900, 120, 0, 0, 0, None),
    ],
    "profiles/work/state.db": [
        (GATEWAY, "moonshotai/kimi-k2", "nous", "https://inference-api.nousresearch.com/v1", "official_models_api", "",
         2, 3000, 400, 1000, 0, 0, "2026-11-22 08:04:00"),
    ],
}


def write(rel):
    out = os.path.join(HOME, rel)
    os.makedirs(os.path.dirname(out), exist_ok=True)
    if os.path.exists(out):
        os.remove(out)
    con = sqlite3.connect(out)
    con.executescript(DDL)
    con.execute("INSERT INTO schema_version (version) VALUES (33)")
    for sid, source, parent, config, title, cwd, branch, started, ended, reason, activity in SESSIONS[rel]:
        con.execute(
            "INSERT INTO sessions (id, source, parent_session_id, model_config, title, cwd, git_branch,"
            " started_at, ended_at, end_reason, last_activity_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            (sid, source, parent, json.dumps(config) if config else None, title, cwd, branch, t(started),
             t(ended) if ended else None, reason, t(activity) if activity else None),
        )
    for sid, m, provider, url, mode, task, calls, i, o, cr, cw, r, seen in USAGE[rel]:
        con.execute(
            "INSERT INTO session_model_usage (session_id, model, billing_provider, billing_base_url, billing_mode,"
            " task, api_call_count, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,"
            " reasoning_tokens, first_seen, last_seen) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            (sid, m, provider, url, mode, task, calls, i, o, cr, cw, r, t(seen) if seen else None,
             t(seen) if seen else None),
        )
    con.commit()
    con.execute("VACUUM")
    con.close()


def main():
    for rel in SESSIONS:
        write(rel)


if __name__ == "__main__":
    sys.exit(main())
