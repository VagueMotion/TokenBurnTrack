#!/usr/bin/env python3

import datetime
import json
import sqlite3
from compression import zstd
from pathlib import Path

ROOT = Path(__file__).resolve().parent / "2026.11.12" / "state" / "agents"
T0 = 1795165200000
LOREM = "/home/user/projects/lorem"
IPSUM = "/home/user/projects/ipsum"

MAIN = "4f0c2a1e-6b1d-4a52-9d0e-0f6f3b7a1c01"
FORK = "4f0c2a1e-6b1d-4a52-9d0e-0f6f3b7a1c02"
ROUTED = "4f0c2a1e-6b1d-4a52-9d0e-0f6f3b7a1c03"
LEGACY = "4f0c2a1e-6b1d-4a52-9d0e-0f6f3b7a1c04"

NODES = """
CREATE TABLE session_nodes (
  session_key TEXT NOT NULL PRIMARY KEY,
  current_session_id TEXT NOT NULL,
  entry_json TEXT NOT NULL,
  updated_at INTEGER NOT NULL,
  label TEXT,
  display_name TEXT
) STRICT;
"""

WINDOWS = """
CREATE TABLE session_windows (
  session_id TEXT NOT NULL PRIMARY KEY,
  session_key TEXT NOT NULL,
  previous_session_id TEXT,
  reason TEXT,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  model_provider TEXT,
  model TEXT,
  display_name TEXT,
  FOREIGN KEY (session_key) REFERENCES session_nodes(session_key) ON DELETE CASCADE
) STRICT;
"""

EVENTS = """
CREATE TABLE transcript_events (
  session_id TEXT NOT NULL,
  seq INTEGER NOT NULL,
  event_json TEXT,
  created_at INTEGER NOT NULL,
  event_zstd BLOB,
  event_utf8_bytes INTEGER,
  navigation_json TEXT,
  message_role TEXT,
  PRIMARY KEY (session_id, seq),
  FOREIGN KEY (session_id) REFERENCES "session_windows"(session_id) ON DELETE CASCADE,
  CHECK (
    (event_json IS NOT NULL AND event_zstd IS NULL)
    OR (event_json IS NULL AND event_zstd IS NOT NULL AND navigation_json IS NOT NULL)
    OR (event_json IS NULL AND event_zstd IS NULL AND navigation_json IS NOT NULL)
  )
) STRICT;
"""

LEGACY_EVENTS = """
CREATE TABLE transcript_events (
  session_id TEXT NOT NULL,
  seq INTEGER NOT NULL,
  event_json TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  PRIMARY KEY (session_id, seq),
  FOREIGN KEY (session_id) REFERENCES "session_windows"(session_id) ON DELETE CASCADE
) STRICT;
"""


def iso(ms):
    s, ms = divmod(ms, 1000)
    t = datetime.datetime.fromtimestamp(s, datetime.UTC)
    return t.strftime("%Y-%m-%dT%H:%M:%S") + f".{ms:03d}Z"


def header(sid, cwd, at, **extra):
    h = {"type": "session", "version": 3, "id": sid, "timestamp": iso(at), "cwd": cwd}
    h.update(extra)
    return h


def usage(i, o, cr=0, cw=0, cw1h=None, reasoning=None, cost=None, origin=None, report=None):
    u = {"input": i, "output": o, "cacheRead": cr, "cacheWrite": cw, "totalTokens": i + o + cr + cw}
    if cw1h is not None:
        u["cacheWrite1h"] = cw1h
    if reasoning is not None:
        u["reasoningTokens"] = reasoning
    c = {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": cost or 0}
    if origin:
        c["totalOrigin"] = origin
    u["cost"] = c
    if report:
        u["usageReport"] = {"state": report}
    return u


def message(eid, parent, at, role, text, provider=None, model=None, usage=None):
    m = {"role": role, "content": [{"type": "text", "text": text}], "timestamp": at}
    if provider:
        m["api"] = "anthropic-messages"
        m["provider"] = provider
    if model:
        m["model"] = model
    if usage:
        m["usage"] = usage
        m["stopReason"] = "stop"
    return {"type": "message", "id": eid, "parentId": parent, "timestamp": iso(at), "message": m}


def navigation(n):
    return json.dumps(
        {
            "version": 1,
            "report": {"kind": "canonical"},
            "navigation": {},
            "reset": {},
            "model": {},
            "modelBytes": n,
            "modelWithoutCheckpointBytes": n,
            "withoutCustomDataBytes": n,
        }
    )


class Db:
    def __init__(self, agent, legacy=False):
        path = ROOT / agent / "agent" / "openclaw-agent.sqlite"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.unlink(missing_ok=True)
        self.legacy = legacy
        self.db = sqlite3.connect(path)
        self.db.executescript(NODES + WINDOWS + (LEGACY_EVENTS if legacy else EVENTS))

    def window(self, sid, key, at, title=None, previous=None, reason="initial", provider=None, model=None):
        self.db.execute(
            "INSERT OR IGNORE INTO session_nodes (session_key, current_session_id, entry_json, updated_at) VALUES (?, ?, '{}', ?)",
            (key, sid, at),
        )
        self.db.execute(
            "INSERT INTO session_windows (session_id, session_key, previous_session_id, reason, created_at, updated_at, model_provider, model, display_name) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            (sid, key, previous, reason, at, at, provider, model, title),
        )

    def events(self, sid, events, at, compress=(), archived=()):
        for seq, event in enumerate(events):
            text = json.dumps(event, separators=(",", ":"))
            role = event.get("message", {}).get("role")
            if self.legacy:
                self.db.execute(
                    "INSERT INTO transcript_events (session_id, seq, event_json, created_at) VALUES (?, ?, ?, ?)",
                    (sid, seq, text, at + seq),
                )
                continue
            json_text, blob, nav = text, None, None
            if seq in compress:
                json_text, blob, nav = None, zstd.compress(text.encode()), navigation(len(text))
            elif seq in archived:
                json_text, nav = None, navigation(len(text))
            self.db.execute(
                "INSERT INTO transcript_events (session_id, seq, event_json, created_at, event_zstd, event_utf8_bytes, navigation_json, message_role) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                (sid, seq, json_text, at + seq, blob, None if json_text else len(text.encode()), nav, role),
            )

    def close(self):
        self.db.commit()
        self.db.close()


def main_agent():
    db = Db("main")
    t = T0
    db.window(MAIN, "agent:main:main", t, title="Lorem ipsum refactor", provider="anthropic", model="claude-sonnet-4-5")
    main = [
        header(MAIN, LOREM, t),
        message("a1000000-0000-4000-8000-000000000001", None, t + 1000, "user", "Lorem ipsum dolor sit amet."),
        message(
            "a1000000-0000-4000-8000-000000000002",
            "a1000000-0000-4000-8000-000000000001",
            t + 5000,
            "assistant",
            "Consectetur adipiscing elit.",
            "anthropic",
            "claude-sonnet-4-5",
            usage(1200, 340, cr=0, cw=8000, cw1h=2000, cost=0.0451),
        ),
        message(
            "a1000000-0000-4000-8000-000000000003",
            "a1000000-0000-4000-8000-000000000002",
            t + 9000,
            "assistant",
            "Sed do eiusmod tempor. " * 60,
            "anthropic",
            "claude-sonnet-4-5",
            usage(150, 900, cr=8000, reasoning=400, cost=0.0162),
        ),
        message(
            "a1000000-0000-4000-8000-000000000004",
            "a1000000-0000-4000-8000-000000000003",
            t + 12000,
            "assistant",
            "Interrupted.",
            "anthropic",
            "claude-sonnet-4-5",
            usage(90, 12, report="unavailable"),
        ),
        message(
            "a1000000-0000-4000-8000-000000000005",
            "a1000000-0000-4000-8000-000000000004",
            t + 13000,
            "assistant",
            "Ut enim ad minim veniam.",
            None,
            None,
            usage(300, 60, cr=8000),
        ),
        message(
            "a1000000-0000-4000-8000-000000000006",
            "a1000000-0000-4000-8000-000000000005",
            t + 14000,
            "assistant",
            "Quis nostrud exercitation.",
            "anthropic",
            "claude-sonnet-4-5",
            usage(210, 45, cr=8000),
        ),
    ]
    db.events(MAIN, main, t, compress={3}, archived={6})

    f = t + 60000
    db.window(FORK, "agent:main:fork", f, title="Lorem fork", previous=MAIN, reason="fork", provider="anthropic", model="claude-sonnet-4-5")
    fork = [
        header(FORK, LOREM, f, parentSession=MAIN, inheritedThrough=["a1000000-0000-4000-8000-000000000003"]),
        *main[1:4],
        message(
            "a2000000-0000-4000-8000-000000000001",
            "a1000000-0000-4000-8000-000000000003",
            f + 4000,
            "assistant",
            "Duis aute irure dolor.",
            "anthropic",
            "claude-sonnet-4-5",
            usage(400, 120, cr=8000),
        ),
    ]
    db.events(FORK, fork, f)

    r = t + 3_600_000
    db.window(ROUTED, "agent:main:telegram:direct:1", r, provider="openrouter", model="z-ai/glm-4.6")
    db.events(
        ROUTED,
        [
            header(ROUTED, IPSUM, r),
            message("a3000000-0000-4000-8000-000000000001", None, r + 1000, "user", "Excepteur sint occaecat."),
            message(
                "a3000000-0000-4000-8000-000000000002",
                "a3000000-0000-4000-8000-000000000001",
                r + 4000,
                "assistant",
                "Cupidatat non proident.",
                "openrouter",
                "z-ai/glm-4.6",
                usage(2400, 310, cost=0.00231, origin="provider-billed"),
            ),
        ],
        r,
    )
    db.close()


def legacy_agent():
    db = Db("work", legacy=True)
    t = T0 - 86_400_000
    db.window(LEGACY, "agent:work:main", t, title="Sunt in culpa", provider="openai", model="gpt-5.1")
    db.events(
        LEGACY,
        [
            header(LEGACY, IPSUM, t),
            message("a4000000-0000-4000-8000-000000000001", None, t + 1000, "user", "Nemo enim ipsam."),
            message(
                "a4000000-0000-4000-8000-000000000002",
                "a4000000-0000-4000-8000-000000000001",
                t + 3000,
                "assistant",
                "Voluptatem quia voluptas.",
                "openai",
                "gpt-5.1",
                usage(1500, 220, cr=3000),
            ),
        ],
        t,
    )
    db.close()


if __name__ == "__main__":
    main_agent()
    legacy_agent()
