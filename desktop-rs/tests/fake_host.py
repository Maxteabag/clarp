#!/usr/bin/env python3
"""A minimal scripted Pod Host for the desktop checks (stdlib only).

Serves /server-info, /agents/snapshot, /log, /select, /send, /stop,
/agent-model-options and an /events SSE stream. A /send files the user row
under u-<client_msg_id>, appends an assistant reply, bumps the revision and
pushes transcript-updated. Every request is appended to --log as JSON lines.
Usage: fake_host.py --port-file PATH --log PATH [--roster N] [--peer]

--roster N fills the roster to N agents like a real Host's: a quarter are
helpers under a parent, some work, some wait, a few have attention items or
background jobs, and each has its own 512 px portrait (the Host's bundled
ones, as served from /static/avatars).
"""
import argparse
import copy
import hashlib
import json
import os
import pathlib
import queue
import random
import re
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, unquote, urlparse

TOKEN = "probe-token"


def solid_png(width, height, rgba):
    """A tiny valid PNG, built with the standard library."""
    import struct
    import zlib

    def chunk(kind, data):
        body = kind + data
        return struct.pack(">I", len(data)) + body + struct.pack(">I", zlib.crc32(body) & 0xFFFFFFFF)

    rows = b"".join(b"\x00" + bytes(rgba) * width for _ in range(height))
    header = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b"")


AVATAR_PNG = solid_png(64, 48, (30, 120, 200, 255))
MEDIA_PNG = solid_png(8, 8, (250, 200, 0, 255))
SCREENSHOT_PNG = None  # made on first request
# Pairing mints this device token; it is accepted like TOKEN afterwards.
PAIRED_TOKEN = "cld_probe_paired_device"
state_lock = threading.Lock()
revision = 2
pair_revision = 3
rooms_gone = False  # an older Host without /agent-conversations
agents = [
    {"agent_id": "a1", "session": "rachel", "persona": "Rachel", "backend": "claude",
     "latest_state": "idle", "alive": True, "last_activity": 2000, "turn_started_at": 0, "conversation_id": "c-rachel", "head_revision": 2,
     "stalled_since": None, "stalled_action": None, "availability": None},
    {"agent_id": "a2", "session": "mike", "persona": "Mike", "backend": "codex",
     "latest_state": "idle", "alive": True, "last_activity": 1000, "turn_started_at": 0, "conversation_id": "c-mike", "head_revision": 1,
     "stalled_since": None, "stalled_action": None, "availability": None},
]
turns = {
    "rachel": [
        {"id": "r1", "role": "user", "text": "Hello", "revision": 1, "timestamp": "2026-09-29T10:00:00Z"},
        {"id": "r2", "role": "assistant", "text": "Hi, how can I help?", "revision": 2, "timestamp": "2026-09-29T10:00:05Z"},
    ],
    "pair:a1:a2": [{"id": "p1", "role": "assistant", "text": "Rachel to Mike: ready?", "revision": 3,
                    "timestamp": "2026-09-29T09:30:00Z", "sender_name": "Rachel"}],
    "mike": [{"id": "m1", "role": "assistant", "text": "Mike here", "revision": 1, "timestamp": "2026-09-29T09:00:00Z"},
             {"id": "m2", "role": "assistant", "revision": 2, "timestamp": "2026-09-29T09:01:00Z", "text":
              "## Build plan\n\nRun `cargo test` first, then read the [guide](https://example.com).\n\n"
              "```rust\nfn main() {\n    println!(\"hello\");\n}\n```\n\n> Keep the main checkout untouched.\n\n"
              "- core models\n- **Qt bridges**\n\n| step | state |\n|---|---|\n| port | done |\n| verify | running |"}],
}
jobs = []
# job id -> its log's text (GET /background-jobs/<id>); /__control/job-log
# appends to it.
job_logs = {}
# The agent publications fixture (/__control/gallery): {"media": [...],
# "artifacts": [...]}, or None for the plain fixtures. While set, GET /media
# pages one chat's images as the Host does (newest first, `before` cursor,
# `next_before`), GET /artifacts?order=created filters by session, agent_id
# and type, honours created_to and offset, and each asset's own `url`
# (canonical or /media/files/<id>) serves a picture.
gallery = None


def gallery_media_page(query):
    rows = [a for a in gallery["media"] if a.get("session") == query.get("session", "")]
    rows.sort(key=lambda a: (a.get("created_at", 0), a["asset_id"]), reverse=True)
    before = query.get("before", "")
    if before:
        at, _, ident = before.partition(".")
        rows = [a for a in rows if (a.get("created_at", 0), a["asset_id"]) < (int(at), ident)]
    limit = max(1, min(500, int(query.get("limit", "100") or 100)))
    page, rest = rows[:limit], rows[limit:]
    cursor = f"{page[-1].get('created_at', 0)}.{page[-1]['asset_id']}" if page and rest else None
    return {"session": query.get("session", ""), "assets": page, "next_before": cursor, "total": len(rows)}


def gallery_artifact_page(query):
    rows = gallery["artifacts"]
    for key, field in (("session", "session"), ("agent_id", "agent_id"), ("type", "type")):
        if query.get(key):
            rows = [a for a in rows if a.get(field) == query[key]]
    if query.get("created_to"):
        rows = [a for a in rows if a.get("created_at", 0) < int(query["created_to"])]
    rows = sorted(rows, key=lambda a: (a.get("created_at", 0), a["artifact_id"]), reverse=True)
    offset, limit = int(query.get("offset", "0") or 0), max(1, min(500, int(query.get("limit", "100") or 100)))
    return {"artifacts": rows[offset:offset + limit]}


# /artifacts; /__control/artifacts replaces it.
artifacts = [
    {"artifact_id": "art1", "title": "Report"},
    {"artifact_id": "doc1", "title": "Findings", "summary": "What we found", "type": "document", "session": "rachel",
     "content": "# Findings\n\nAll *good*."},
    {"artifact_id": "html1", "title": "Page", "type": "research", "session": "rachel",
     "content": "<!doctype html><html><body><h1>Page</h1><img src=\"https://tracker.example/p.gif\"></body></html>"},
    {"artifact_id": "link1", "title": "Link", "type": "link", "session": "mike", "content": "https://example.com"}]
# /agents behaviour: "modern" returns the created agent row; "session-only"
# returns just the id and shows the row only after /__control/publish-pending.
explanation_polls = {}
teams = [{"team_id": "t1", "name": "Core", "color": "#fff", "member_agent_ids": ["a1"], "leader": "a1"}]
team_messages = {"t1": [{"id": "tm1", "text": "Standup at 9"}]}
turn_queue = {"rachel": [{"queue_id": "q1", "text": "later please"}, {"queue_id": "q2", "text": "and this"}]}
create_mode = "modern"
# The snapshot's personas (idle contacts); /__control/personas replaces them.
personas = [{"id": "p", "name": "Paula"}]
# /agent-model-options; /__control/catalog replaces it.
model_options = {"backends": []}
next_create_response = None
# What POST /stop answers; /__control/stop scripts it (contract 61 receipts).
stop_response = {"ok": True}
pending_agents = []
attention = [{"id": "d1", "session": "mike", "kind": "decision"}]
subscribers = []
event_id = 0
log_path = None
outage_until = 0.0
# Path -> [status, count]: the next `count` requests to `path` fail with
# `status` (a Host behind a proxy that timed out).
failures = {}
# HTML form event journals (server/lib/html_form_events.py): artifact id ->
# rows in Host order, the draft-key policy per artifact, and how many more
# accepted batches lose their receipt (stored, then answered 503).
form_events = {}
form_event_config = {}
form_event_lost_receipts = 0
# [seconds, count]: the next `count` roster snapshots take `seconds` (a slow
# Host); /__control/snapshot-delay sets it.
snapshot_delay = [0.0, 0]
# Seconds an older page (/log?before=) takes; /__control/older-delay sets it.
older_delay = 0.0
# Whether a delta pages its backlog by `limit` as the Host does (oldest
# first, has_more); /__control/page-deltas turns it on. Off, a delta is one
# page, which the checks that fill a chat at once rely on.
page_deltas = False
# Seconds a /send takes to be filed and answered (a slow Host's ack);
# /__control/send-delay sets it.
send_delay = 0.0
# Seconds GET /artifacts takes (a slow list); /__control/artifacts-delay sets it.
artifacts_delay = 0.0
# A Host that knows `representation` but not flat-v1 answers 400 to it;
# /__control/representation sets it.
flat_supported = True
# /artifacts as the Host lists it (newest updated first, unlisted types
# out, `limit`); off, the fixtures' order and all of them.
host_order = False
# The fields the Host copies from `payload` to the top level
# (server/lib/artifacts.py `_public`); the default representation carries
# both, flat-v1 only the top level.
PUBLIC_FIELDS = ("target_at", "url", "thumbnail_url", "mime_type", "file_name", "content",
                 "source_url", "commit", "branch", "repository", "progress",
                 "duration_ms", "size_bytes", "row_count", "source_count",
                 "sources", "columns", "rows", "chart", "recipients", "subject",
                 "starts_at", "ends_at", "time_zone", "location", "notes", "all_day",
                 "version", "build", "environment", "files_changed", "additions",
                 "deletions", "diff", "path_label", "artifact_ids", "asset_id", "asset_ids",
                 "root", "relative_path", "provider", "run_id", "run_url", "workflow_name",
                 "current_step", "conclusion", "total_steps", "completed_steps", "podcast",
                 "read_only", "connect_origins")
# Fields the Host keeps in `payload` only (`_public` never copies them up): a
# fixture may name them at the top level, but no representation shows them
# there (Host dfc489bb, tests/fixtures/summary-v1/).
PAYLOAD_ONLY = ("answer_schema", "plan_id")
UNLISTED_TYPES = ("image", "image_gallery", "live_task", "event")
# The summary-v1 artifact list (feature artifact_summary_v1), off until
# /__control/artifact-summary turns it on. Its `hash_pending` and
# `digest_pending` artifacts' markers have no hash (the Host over its hash
# budget); `wrong_sha` ones a hash their content does not have; `corrupt`
# counts the next item reads of an artifact that answer altered content;
# `item_delay` slows GET /artifacts/<id>; `refuse` advertises the feature
# but answers the list as an old Host (400); `item_ignores_flat` makes
# GET /artifacts/<id> ignore representation=flat-v1 (an older item route);
# `lone_surrogate` ids hold content with a lone surrogate (see `stored`);
# `unknown_hash` ones carry a
# content hash of a kind the client cannot check (not `c1:`).
artifact_summary = {"on": False, "hash_pending": [], "digest_pending": [], "wrong_sha": [], "corrupt": {}, "item_delay": 0.0}
# /server-info's server_id; /__control/server-id changes it (another Host).
server_id = "fake-host-1"
previous_server_ids = []
# An agent's terminal (GET /terminal/<session>): an echo of the keys it is
# sent. /__control/terminal makes the next ones refused: an HTTP `status`
# with a `body` (text, or JSON when an object), or a close frame with
# `close_reason` right after the upgrade.
terminal_refusal = {}
# /server-info's name; --peer answers as another Host.
host_name = "Fake Host"
CLOSE = object()
# Live items (docs/live-items.md): off until /__control/live turns the
# feature on. The recorded streams in contract/live/ are replayed as `live`
# events to the streams that asked for their session (/events?live=), and
# GET /live answers from the Host's reference reducer fed the same steps.
REPO = pathlib.Path(__file__).resolve().parents[2]
LIVE_FIXTURES = REPO / "contract" / "live"
# The reference reducer, kept beside this file since the Python Host it came from was removed.
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from live_projection import LiveView  # noqa: E402

live_features = False
notification_events_offered = True
# Notifications per event (feature notification_events): the owner's
# document, as GET/POST /notification-settings answer it.
NOTIFY_EVENTS = [("reply", True), ("needs_you", True), ("failed", True), ("update", True),
                 ("job_done", False), ("helper_report", False), ("call", True), ("account", True)]
# decision_undo: answers held for Undo, by decision id -> (revision, attention item).
held_answers = {}
chat_read_receipts = []
chat_read_release = threading.Event()
notification_settings = {
    "events": [{"id": i, "message_key": f"notify.event.{i}", "default": d, "on": d} for i, d in NOTIFY_EVENTS],
    "agents": {},
    "version": 1,
}
# Message search across chats (feature message_search, Rust Host contract
# 196): off until /__control/message-search turns it on. `partial` answers
# partial: true (older history still being indexed); `page` caps a page
# below the limit asked, so a check can page with a few rows.
# `positions` also offers search_positions: a chat's search (`session`)
# with `positions=1` lists every matching row of it, oldest first.
message_search = {"on": False, "partial": False, "page": 0, "positions": False}
# Steer now and take over for waiting messages (feature queue_steer): off
# until /__control/queue-steer turns it on. Then GET /turn-queue items carry
# `steerable` (a `waiting` item of the user's while its agent works).
queue_steer = {"on": False}
# Send while working (#920, feature send_while_busy): off until
# /__control/send-while-working turns it on. Then GET /send-settings says
# {while_busy}, POST /send-settings {while_busy} changes it and sends
# send-settings-updated; `fallback` (a control option) is put on the next
# /send's answer once.
send_while_working = {"on": False, "value": "steer", "fallback": None}
# One agent's change in its roster event (feature roster_fields, Rust Host
# contract 182) and the read of one row, GET /agents/<session> (agent_row,
# 183): off until /__control/roster-rows turns them on.
roster_rows = {"fields": False, "row": False}
# The kinds whose events carry `fields`, and those an app reads one row for.
ROSTER_CARRIED = ("helper-state", "mute-changed", "chat_view", "agent-transit", "availability")
# A stalled turn (feature stalled_turn, Host contract 149): on, as a current
# Host has it; /__control/stall-feature turns it off for an older Host.
stall_feature = True
# Why an agent cannot answer now (feature agent_availability, #918): on, as a
# current Host has it; /__control/availability-feature turns it off.
availability_feature = True
# Module manifest advertisement (feature `module_manifest` + top-level `modules`
# array in /server-info): off until /__control/modules sets it.
module_manifest = {"feature": False, "contract": None, "modules": None}
# Conversation and Session views (feature chat_view, #702) and conversation
# forks (conversation_fork): off until /__control/chat-view turns them on.
# `refuse`: POST /agent-chat-view answers 403 agents_may_not.
chat_view = {"on": False, "fork": False, "refuse": False}
# session -> the agent's own turn beside a fork's (GET /live's main_turn).
main_turns = {}
# /log rows carry turn summaries (feature log_turn_summary, Host contract 47).
turn_summaries = False
# A turn that did not complete says why on its end (feature turn_end_reason,
# Rust Host contract 162): off until /__control/turn-reason turns it on.
turn_reasons = False
# The Host tells a Stop in one sentence (feature stop_receipt_text, Rust Host
# contract 184): off until /__control/stop-text turns it on. /stop answers and
# events carry text/stop_text as their fixtures give them.
stop_receipt_text = False
# The Host speaks an answer only when its send asks for it (feature
# spoken_when_asked, contract 173): off until /__control/spoken-when-asked.
spoken_when_asked = False
live_truth = {}      # session -> LiveView: what GET /live answers
live_cursor = {}     # session -> (fixture name, next step index, time shift)
live_filters = {}    # id(inbox) -> set of sessions ("*" for all), None without ?live=
# The stream following the panes (events_live_change + events_chat_previews,
# #892/#905): off until /__control/viewport turns it on. A stream opened with
# live_change=1 names itself first ({type: stream, stream_id}); POST
# /events/{id}/live changes its followed and shown chats and sends
# live-changed on it. Such a stream gets item ops and transcript-updated only
# for the chats both followed and shown; `refuse` answers the POST 404.
viewport = {"on": False, "refuse": False, "hold": False}
viewport_held = []     # (inbox, chunks) openings held while viewport["hold"]
viewport_streams = {}  # stream_id -> inbox
viewport_full = {}     # id(inbox) -> the chats it streams in full
stream_counter = 0
tool_explanation_settings = {"enabled": True, "detail_level": 2}
# Coordination between agents (feature hidden_coordination, Host contract
# 120): off until a check turns it on; the Host's value, and each chat's own.
coordination = {"on": False, "visibility": "hide", "overrides": {}}
# The owner's settings of lanes (feature lane_settings, Rust Host contract
# 178): off until /__control/lane-settings turns it on. `settings` are the
# values the Host uses, `held` what the lanes hold now.
LANE_RANGES = {"most": {"min": 1, "max": 32}, "memory_mb": {"min": 256, "max": 16384},
               "idle_minutes": {"min": 1, "max": 240}}
lanes = {"on": False,
         "settings": {"codex_chat_lane": True, "claude_chat_lane": True, "most": 8, "memory_mb": 2200, "idle_minutes": 15},
         "held": {"lanes": 8, "memory_mb": 1945, "unanswered": 0,
                  "tools": {"codex": {"lanes": 0, "busy": 0, "memory_mb": 0},
                            "claude": {"lanes": 8, "busy": 2, "memory_mb": 1945}}}}
# Limits that follow the free memory (feature lane_auto_limits, Rust Host
# contract 180): off until /__control/lane-settings sends "auto": true. Then
# the answer carries `auto` settings and their ranges, and `held` the `free`
# values (each may be null: the Host cannot read its memory).
LANE_AUTO_RANGES = {"reserve_percent": {"min": 5, "max": 50}, "ceiling": {"min": 1, "max": 64}}
lanes_auto = {"on": False,
              "settings": {"limits": "auto", "reserve_percent": 20, "ceiling": 24},
              "free": {"available_mb": 15800, "reserve_mb": 6200, "room_mb": 9600}}
# Turns held while the machine is under pressure (feature
# turn_pressure_admission, Rust Host contract 186): off until
# /__control/lane-settings sends "pressure": true. Then the answer carries the
# three thresholds and their ranges, and what loads the machine (`status`:
# pressure, held_for_pressure, live, cold_starts_last_hour), which the event
# never carries.
LANE_PRESSURE_RANGES = {"pressure_cpu_percent": {"min": 5, "max": 95}, "pressure_io_percent": {"min": 5, "max": 95},
                        "pressure_memory_percent": {"min": 5, "max": 95}}
lanes_pressure = {"on": False, "live": False,
                  "settings": {"pressure_cpu_percent": 60, "pressure_io_percent": 30, "pressure_memory_percent": 10},
                  "status": {"pressure": {"cpu_source": "host-cgroup",
                                          "cpu": {"some": {"avg10": 70.2, "avg60": 64.5}, "full": None},
                                          "io": {"some": {"avg10": 3.1, "avg60": 4.0}, "full": {"avg10": 1.0, "avg60": 0.8}},
                                          "memory": {"some": {"avg10": 0.0, "avg60": 0.0}, "full": {"avg10": 0.0, "avg60": 0.0}},
                                          "high": True,
                                          "thresholds": {"cpu_some_avg60": 60, "io_some_avg60": 30, "memory_full_avg10": 10}},
                             "held_for_pressure": 2,
                             "live": {"lanes": 8, "busy": 2, "idle": 6,
                                      "tools": {"codex": {"lanes": 0, "busy": 0, "idle": 0},
                                                "claude": {"lanes": 8, "busy": 2, "idle": 6},
                                                "muse": {"lanes": 0, "busy": 0, "idle": 0}}},
                             "cold_starts_last_hour": {"total": 5, "tools": {"claude": 3, "codex": 2}}}}
# Moving an agent to another backend (feature agent_backend_transit, Rust
# Host contract 158): off until /__control/transit turns it on. `respond`
# answers the next POST /agent-transit instead ({status, body}); `fail`
# makes the next move fail with that error; moves are kept by transit id
# (GET /agent-transit) and by request id (a repeated start is the same).
transit = {"on": False, "respond": None, "fail": None, "by_request": {}, "states": {}, "count": 0}
# A live turn's audience goes back to agents (feature turn_audience_returns,
# Rust Host contract 164, docs/live-items.md §1.4): off until
# /__control/audience-flip turns it on. Without it step 3 is refused: an
# older Host never turns a turn back to agents.
audience_returns = False
BELLA = {"agent_id": "agent-bella", "name": "Bella"}
# The words written for Bella after the note: a check looks for them.
FOR_BELLA = "Bella, the build is green, as you asked."
audience_started = {}  # (session, turn id) -> when the turn began


def transit_label(backend, model):
    """A backend's and a model's labels, as /agent-model-options names them."""
    row = model_options.get("providers", {}).get(backend, {}) if isinstance(model_options.get("providers"), dict) else {}
    label = row.get("label") or backend.title()
    names = {m.get("id"): m.get("label") or m.get("id") for m in row.get("models", [])}
    return label, names.get(model) or model or "default"


def run_transit(transit_id, session, backend, model, fail):
    """The move's phases as events, then its result in the agent's row and chat."""
    global revision
    with state_lock:
        agent = next(a for a in agents if a["session"] == session)
        before = (agent.get("backend", ""), agent.get("model", ""))
    state = {"agent_id": agent["agent_id"], "session": session, "transit_id": transit_id, "backend": backend,
             "model": model, "error": None, "previous_backend": before[0], "previous_model": before[1], "carried": None}
    for phase in ["reading", "translating", "registering", "switching"]:
        state["phase"] = phase
        transit["states"][transit_id] = dict(state)
        broadcast({"type": "agent-transit", **state})
        # Long enough for a check to see the move running (the chat header's
        # "Moving to …", #723).
        time.sleep(0.15)
    label, model_label = transit_label(backend, model)
    old_label, old_model = transit_label(*before)
    with state_lock:
        if fail:
            text = f"Couldn't move to {label}: {fail}. Still on {old_label} · {old_model}."
        else:
            agent["backend"], agent["model"] = backend, model
            text = f"Now on {label} · {model_label}. The conversation came along."
        revision += 1
        turns.setdefault(session, []).append({"id": f"transit-{transit_id}", "role": "system", "origin": "system",
                                              "kind": "agent-transit", "text": text, "revision": revision,
                                              "timestamp": "2026-09-29T10:01:00Z"})
        agent["head_revision"] = revision
    state["phase"] = "failed" if fail else "done"
    state["error"] = fail
    state["carried"] = None if fail else {"turns": 1, "user": 1, "assistant": 1, "omitted": 0}
    transit["states"][transit_id] = dict(state)
    broadcast({"type": "agent-transit", **state})
    broadcast({"type": "transcript-updated", "session": session})
    broadcast({"type": "agent-roster", "session": session, "kind": "agent-transit"})


def coordination_effective(session):
    return coordination["overrides"].get(session) or coordination["visibility"]


def coordination_rows(session, rows, mode):
    """The rows a read with `coordination=mode` answers, the echo, and the
    count after the newest visible row (docs/protocol.md "Hidden
    coordination"): under an effective hide the rows of a turn for other
    agents (audience "agents", never a note) are left out, and the next
    visible row says how many with hidden_before."""
    source = "request" if mode == "show" else ("chat" if session in coordination["overrides"] else "global")
    visibility = "show" if mode == "show" else coordination_effective(session)
    echo = {"hidden": visibility == "hide", "source": source, "visibility": visibility}
    if visibility != "hide":
        return rows, echo, None
    shown, run = [], []

    def count(run):
        names = []
        for row in run:
            name = row.get("sender_name") or ""
            if name and {"agent_id": row.get("sender_agent_id", ""), "name": name} not in names:
                names.append({"agent_id": row.get("sender_agent_id", ""), "name": name})
        return {"messages": len(run), "exchanges": 1, "agents": names, "capped": False}

    for row in rows:
        if row.get("audience") == "agents" and row.get("kind") != "note":
            run.append(row)
            continue
        row = {key: value for key, value in row.items() if key != "hidden_before"}
        if run:
            row["hidden_before"] = count(run)
            run = []
        shown.append(row)
    return shown, echo, (count(run) if run else None)


def put_rows(session, new_rows):
    """Updates rows by id or appends them, each with a new revision, and
    announces it (what a Host write does)."""
    global revision
    with state_lock:
        rows = turns.setdefault(session, [])
        for turn in new_rows:
            revision += 1
            turn = {"timestamp": "2026-09-29T10:00:00Z", **turn, "revision": revision}
            existing = next((t for t in rows if t["id"] == turn["id"]), None)
            if existing is None:
                rows.append(turn)
            else:
                existing.update(turn)
        for agent in agents:
            if agent["session"] == session:
                agent["head_revision"] = revision
    broadcast({"type": "transcript-updated", "session": session})


def send_live(session, ops):
    """One `live` event of `ops`, its lseq next, applied and sent."""
    with state_lock:
        view = live_view(session)
        event = {"type": "live", "conv": "conv-1", "epoch": view.epoch, "lseq": view.lseq + 1, "ops": ops}
    live_step(session, {"event": event})


def live_item(session, item_id, kind, item, op="upsert"):
    """An upsert (or done) op for `item_id` at its next revision."""
    with state_lock:
        held = next((i for i in live_view(session).items() if i.get("id") == item_id), None)
    rev = (held.get("rev", 0) if held else 0) + 1
    if op == "done":
        return {"op": "done", "id": item_id, "rev": rev, "status": item.pop("status", "completed"), "item": item}
    return {"op": "upsert", "id": item_id, "kind": kind, "rev": rev, "item": item}


def set_agent(session, fields):
    with state_lock:
        for agent in agents:
            if agent["session"] == session:
                agent.update(fields)
    broadcast({"type": "agent-roster", "session": session, "kind": "updated"})


def audience_step(session, t, step):
    """Step `step` of docs/live-items.md's sequence for turn `t`: 1 another
    agent (Bella) starts it ("agents"); 2 the user's message is read in
    ("user"); 3 the agent leaves a note, the turn is "agents" again and
    goes on for Bella (its words are "agents" in /log, so a hiding read
    leaves them out); 4 the user's next message is read in ("user"); 5 the
    turn ends and its rows are stored. Every `turn` op carries the same
    fields but `audience` (and the end's status)."""
    now = int(time.time() * 1000)
    started = audience_started.setdefault((session, t), now)
    turn = {"turn_id": t, "status": "running", "started_at_ms": started}

    def row(suffix, **fields):
        return {"id": f"{t}-{suffix}", "trace_id": t, "timestamp": iso_at(int(time.time() * 1000)), **fields}

    def message(n, text, phase, row_id=""):
        item = {"turn_id": t, "kind": "message", "status": "completed", "phase": phase, "ordinal": n,
                "started_at_ms": int(time.time() * 1000), "text": text}
        if row_id:
            item["row_id"] = f"{t}-{row_id}"
        return live_item(session, f"{t}-m{n}", "message", item)

    def tool(n, label, status):
        return live_item(session, f"{t}-c{n}", "tool", {"turn_id": t, "kind": "tool", "status": status, "ordinal": n,
                                                     "started_at_ms": int(time.time() * 1000),
                                                     "tool": {"name": "Bash", "call_id": f"{t}-call-{n}", "category": "exec",
                                                              "label": label, "command": label}})

    def done(n):
        return live_item(session, f"{t}-c{n}", "tool", {"status": "completed", "ended_at_ms": int(time.time() * 1000)}, op="done")

    if step == 1:
        put_rows(session, [row("ask", role="user", text="Can you check the build for me?", origin="agent", sender_name=BELLA["name"],
                               sender_agent_id=BELLA["agent_id"], audience="agents", view="session")])
        set_agent(session, {"busy": True, "latest_state": "thinking", "turn_started_at": started,
                            "working_audience": "agents", "working_with": BELLA})
        send_live(session, [{"op": "turn", "turn": {**turn, "audience": "agents"}},
                            {"op": "status", "activity": {"state": "thinking", "turn_started_ms": started}}])
        send_live(session, [message(0, "Bella asked me to look at the build.", "commentary", "r0")])
    elif step == 2:
        # The user steps in: the turn's rows are the user's from now on.
        put_rows(session, [{"id": f"{t}-ask", "audience": "user"},
                           row("u1", role="user", text="Is it green yet?", origin="user", audience="user", view="conversation")])
        set_agent(session, {"working_audience": "user", "working_with": None})
        send_live(session, [{"op": "turn", "turn": {**turn, "audience": "user"}},
                            {"op": "status", "activity": {"state": "tool", "turn_started_ms": started,
                                                          "tool": {"name": "Bash", "label": "make build"}}}])
        send_live(session, [message(1, "Checking the build log now.", "commentary", "r1"), tool(2, "make build", "running")])
        send_live(session, [done(2), message(3, "The build is green: every test passes.", "commentary", "r3"),
                            tool(4, "clarp-admin tell-user", "running")])
    elif step == 3:
        put_rows(session, [row("note", role="assistant", kind="note", origin="note", text="The build is green: every test passes.",
                               audience="user", view="conversation")])
        set_agent(session, {"working_audience": "agents", "working_with": BELLA})
        send_live(session, [done(4), {"op": "turn", "turn": {**turn, "audience": "agents"}}])
        # What the agent writes for Bella after the note: "agents" in /log.
        put_rows(session, [row("live", role="assistant", kind="live", text=FOR_BELLA, audience="agents", view="session")])
        send_live(session, [message(5, FOR_BELLA, "final", "live"), tool(6, "clarp-admin prompt --to bella", "running")])
    elif step == 4:
        put_rows(session, [row("u2", role="user", text="And the release notes?", origin="user", audience="user", view="conversation")])
        set_agent(session, {"working_audience": "user", "working_with": None})
        send_live(session, [done(6), {"op": "turn", "turn": {**turn, "audience": "user"}}])
        send_live(session, [message(7, "The release notes are next on my list.", "final", "final")])
    elif step == 5:
        ended = int(time.time() * 1000)
        summary = {"turn_id": t, "status": "completed", "started_at_ms": started, "ended_at_ms": ended,
                   "worked_ms": ended - started, "tool_count": 3}

        def call(n, label, audience):
            return row(f"r{n}", role="assistant", text="", audience=audience, view="session",
                       tools=[{"name": "Bash", "summary": label, "status": "ok", "id": f"{t}-call-{n}", "command": label, "result": "ok"}])
        put_rows(session, [
            row("r0", role="assistant", text="Bella asked me to look at the build.", phase="commentary", audience="user", view="session"),
            row("r1", role="assistant", text="Checking the build log now.", phase="commentary", audience="user", view="session"),
            call(2, "make build", "user"),
            row("r3", role="assistant", text="The build is green: every test passes.", phase="commentary", audience="user", view="session"),
            call(4, "clarp-admin tell-user", "user"),
            {"id": f"{t}-live", "kind": "", "phase": "commentary"},
            call(6, "clarp-admin prompt --to bella", "agents"),
            row("final", role="assistant", text="The release notes are next on my list.", phase="final", audience="user",
                view="conversation", session_rows=6, turn=summary),
        ])
        set_agent(session, {"busy": False, "latest_state": "idle", "turn_started_at": None, "working_audience": None, "working_with": None})
        send_live(session, [{"op": "turn", "turn": {**turn, "audience": "user", "status": "completed", "ended_at_ms": ended,
                                                     "worked_ms": ended - started, "tool_count": 3}},
                            {"op": "status", "activity": {"state": "idle"}}])


LOREM = ("The build runs the unit tests first, then the integration suite against a scratch "
         "database, and only then packages the desktop app. ")


def rich_turn(i):
    """Row `i` of a realistic chat: its kind cycles, its size varies."""
    size = 1 + (i * 7) % 5
    kind = i % 10
    if kind == 0:
        return {"role": "user", "text": f"Question {i}: can you check the build?"}
    if kind == 1:
        return {"role": "assistant", "text": f"Answer {i}. " + LOREM * (2 + size * 2)}
    if kind == 2:
        code = "\n".join(f"    let value_{n} = compute({n}, \"step\");" for n in range(3 + size * 3))
        return {"role": "assistant", "text": f"Code {i}:\n\n```rust\nfn main() {{\n{code}\n}}\n```"}
    if kind == 3:
        return {"role": "user", "text": f"Long request {i}. " + LOREM * (1 + size)}
    if kind == 4:
        table = "\n".join(f"| step {n} | {'done' if n % 2 else 'running'} | {n * 3}s |" for n in range(2 + size))
        return {"role": "assistant", "text": f"Table {i}:\n\n| step | state | time |\n|---|---|---|\n{table}"}
    if kind == 5:
        items = "\n".join(f"- item {n}: " + LOREM[: 40 + n * 9] for n in range(3 + size))
        return {"role": "assistant", "text": f"## List {i}\n\n{items}"}
    if kind == 6:
        tools = [{"name": "Bash", "command": f"cargo test -p part{n}", "status": "completed",
                  "result": "\n".join(f"test case_{m} ... ok" for m in range(4 + n))} for n in range(1 + size % 3)]
        return {"role": "assistant", "text": f"Ran the tests for {i}.", "tools": tools}
    if kind == 7:
        return {"role": "assistant", "text": f"Done {i}."}
    if kind == 8:
        return {"role": "assistant", "text": f"### Mixed {i}\n\n" + LOREM * size
                + "\n\n> Keep the main checkout untouched.\n\n```sh\ncargo build\ncargo test\n```"}
    return {"role": "user", "text": f"Follow-up {i}: " + LOREM[: 30 + size * 20]}


AVATAR_DIR = pathlib.Path(__file__).resolve().parents[2] / "static" / "avatars"


def fill_roster(count):
    """Grows `agents` to `count` (see --roster), with attention and jobs."""
    portraits = sorted(p.name for p in AVATAR_DIR.glob("*.png")) or ["rachel.png"]
    parents = [a["agent_id"] for a in agents]
    for i in range(len(agents), count):
        name = pathlib.Path(portraits[i % len(portraits)]).stem.capitalize()
        agent = {"agent_id": f"g{i}", "session": f"agent-{i}", "persona": f"{name} {i}",
                 "backend": ("claude", "codex", "grok")[i % 3], "cwd": f"/home/fake/src/project-{i % 7}",
                 "latest_state": "idle", "alive": True, "last_activity": 900 - i, "conversation_id": f"c-{i}",
                 "head_revision": 1, "avatar_url": f"/static/avatars/{portraits[i % len(portraits)]}",
                 "last_message": f"Finished step {i}: " + LOREM[: 40 + i % 60]}
        if i % 4 == 0:
            agent.update(role="helper", parent_agent_id=parents[i % len(parents)],
                         helper_state="done" if i % 8 == 0 else "running")
        else:
            parents.append(agent["agent_id"])
        if i % 7 == 0:
            agent.update(latest_state="working", status_text=f"Running the tests for part {i}")
        elif i % 11 == 0:
            agent["latest_state"] = "waiting"
        agents.append(agent)
        if i % 9 == 0:
            attention.append({"id": f"d{i}", "session": agent["session"], "kind": "decision"})
        if i % 6 == 0:
            jobs.append({"job_id": f"job-{i}", "agent_id": agent["agent_id"], "status": "running",
                         "title": f"Watch build {i}", "kind": "sub-agent" if i % 12 == 0 else "watcher"})


def interactive_form(artifact_id):
    """The listed html_form an event may be logged against (not a report)."""
    return next((a for a in artifacts if a.get("artifact_id") == artifact_id and a.get("type") == "html_form"
                 and a.get("read_only") is not True), None)


def append_form_events(artifact_id, data):
    """POST /artifacts/{id}/events as server/lib/html_form_events.append has
    it: 1-32 records, stable ids, 16 KiB per event, the form's version; the
    same id with the same event is its first row again, with another event
    the whole batch is refused."""
    if not isinstance(data, dict):
        raise ValueError("JSON object required")
    version, rows = data.get("version"), data.get("events")
    if not isinstance(rows, list) or not 1 <= len(rows) <= 32:
        raise ValueError("events must contain 1 to 32 records")
    normalized = []
    for row in rows:
        if not isinstance(row, dict):
            raise ValueError("event record must be an object")
        event_id = row.get("event_id")
        if not isinstance(event_id, str) or not re.fullmatch(r"[A-Za-z0-9-]{16,80}", event_id):
            raise ValueError("invalid event_id")
        for key in ("client_seq", "client_at"):
            if type(row.get(key)) is not int or not 0 <= row[key] <= 9007199254740991:
                raise ValueError(key + " must be a safe nonnegative integer")
        event = row.get("event")
        if not isinstance(event, dict):
            raise ValueError("event must be an object")
        encoded = json.dumps(event, ensure_ascii=False, sort_keys=True, separators=(",", ":"), allow_nan=False)
        if len(encoded.encode()) > 16384:
            raise ValueError("event exceeds 16 KiB")
        normalized.append((event_id, row["client_seq"], row["client_at"], encoded))
    with state_lock:
        form = interactive_form(artifact_id)
        if not form:
            raise ValueError("interactive form not found")
        if version != form.get("version"):
            raise ValueError("form version mismatch")
        journal = form_events.setdefault(artifact_id, [])
        known = {row["event_id"]: row for row in journal}
        added, accepted = [], []
        for event_id, client_seq, client_at, encoded in normalized:
            old = known.get(event_id)
            if old:
                if json.dumps(old["event"], ensure_ascii=False, sort_keys=True, separators=(",", ":")) != encoded or old["version"] != version:
                    raise ValueError("event ID already used for different data")
                accepted.append({"event_id": event_id, "seq": old["seq"]})
                continue
            row = {"seq": sum(len(j) for j in form_events.values()) + len(added) + 1, "artifact_id": artifact_id,
                   "version": version, "event_id": event_id, "client_seq": client_seq, "client_at": client_at,
                   "received_at": int(time.time() * 1000), "event": json.loads(encoded)}
            added.append(row)
            known[event_id] = row
            accepted.append({"event_id": event_id, "seq": row["seq"]})
        journal.extend(added)
    return {"artifact_id": artifact_id, "version": version, "accepted": True, "events": accepted}


def represent(artifact, representation):
    """An artifact as the Host answers it: flat-v1 without `payload`, the
    default with it (the top-level fields again)."""
    top = {k: v for k, v in artifact.items() if k != "payload" and k not in PAYLOAD_ONLY}
    if representation == "flat-v1":
        return top
    if "payload" in artifact:
        return {**top, "payload": artifact["payload"]}
    return {**top, "payload": {k: v for k, v in artifact.items() if k in PUBLIC_FIELDS + PAYLOAD_ONLY}}


def stored(artifact):
    """The artifact as the Host's database holds it: `lone_surrogate` ids
    have content no UTF-8 can carry (written directly as a JSON escape; the
    create route refuses it: canonical fixture v2-01)."""
    if artifact.get("artifact_id") not in artifact_summary.get("lone_surrogate", []):
        return artifact
    bad = "bad \ud800 text"
    return {**artifact, "content": bad, **({"payload": {**artifact["payload"], "content": bad}} if "payload" in artifact else {})}


def listed_artifacts(limit):
    if not host_order:
        return [stored(a) for a in artifacts]
    rows = [stored(a) for a in artifacts if a.get("type") not in UNLISTED_TYPES]
    rows.sort(key=lambda a: (a.get("updated_at") or 0, a.get("artifact_id", "")), reverse=True)
    return rows[:limit]


def announce(ids, session=""):
    """As the Host's `_broadcast_artifact`: one artifact-updated per
    artifact, naming it."""
    for artifact_id in dict.fromkeys(i for i in ids if i):
        broadcast({"type": "artifact-updated", "session": session, "agent_id": "", "artifact_id": artifact_id})


def seed_stream(body):
    global artifacts, jobs, host_order
    with state_lock:
        if "seed" in body:
            artifacts = body["seed"]
        if "jobs" in body:
            jobs = body["jobs"]
        if "attention" in body:
            attention[:] = body["attention"]
        host_order = True


def host_state(limit):
    with state_lock:
        return {"artifacts": [represent(a, "flat-v1") for a in listed_artifacts(limit)],
                "attention": list(attention), "jobs": list(jobs)}


def run_stream(spec):
    """A busy fleet for `seconds`: every `artifact_every` s an artifact is
    made, changed, archived or deleted (announced with an attention event,
    as the Host pairs them), every `attention_every` s the attention list
    changes, every `job_every` s a job moves on."""
    global artifacts
    rng = random.Random(spec.get("rng_seed", 7))
    every = {"artifact": spec.get("artifact_every", 1.0), "attention": spec.get("attention_every", 3.0),
             "job": spec.get("job_every", 0.3)}
    start = time.time()
    end = start + float(spec.get("seconds", 60))
    due = dict.fromkeys(every, start)
    made = 0
    while True:
        kind = min(due, key=due.get)
        if due[kind] >= end:
            break
        wait = due[kind] - time.time()
        if wait > 0:
            time.sleep(wait)
        due[kind] += every[kind]
        now_ms = int(time.time() * 1000)
        if kind == "artifact":
            with state_lock:
                roll = rng.random()
                pool = [a for a in artifacts if a.get("type") in ("document", "plan", "html_form")]
                if roll < 0.25 or not pool:
                    made += 1
                    artifact = {"artifact_id": f"new-{made}", "session": "rachel", "agent_id": "a1", "type": "document",
                                "title": f"New {made}", "summary": "Made while streaming", "status": "ready",
                                "content": "# New\n\n" + "Words. " * 300, "created_at": now_ms, "updated_at": now_ms}
                    artifacts.append(artifact)
                else:
                    artifact = rng.choice(pool)
                    if roll < 0.35:
                        artifacts = [a for a in artifacts if a is not artifact]
                    elif roll < 0.45:
                        artifact["archived_at"] = now_ms
                        artifact["updated_at"] = now_ms
                    else:
                        artifact["title"] = artifact["title"].split(" ·")[0] + f" · {now_ms}"
                        artifact["updated_at"] = now_ms
                count = len(attention)
            announce([artifact["artifact_id"]], artifact.get("session", ""))
            broadcast({"type": "attention-updated", "attention_count": count})
        elif kind == "attention":
            with state_lock:
                stamp = f"s{now_ms}"
                keep = [a for a in attention if not str(a.get("id", "")).startswith("s")]
                attention[:] = keep + [{"id": stamp, "session": "rachel", "kind": "question"}]
                count = len(attention)
            broadcast({"type": "attention-updated", "attention_count": count})
        else:
            with state_lock:
                job = jobs[0] if jobs else None
                if job is not None:
                    job["metadata"] = {"completed": job.get("metadata", {}).get("completed", 0) + 1, "total": 1000}
                    job["updated_at"] = now_ms
                    event = {"type": "background-job-updated", "job_id": job["job_id"], "session": job.get("session", ""),
                             "status": job["status"], "job": dict(job)}
            if job is not None:
                broadcast(event)


def summary_row(artifact):
    """An artifact as a summary-v1 list has it: an html_form without its
    content, a plan without its goal history, each with its marker."""
    row = copy.deepcopy(artifact)
    artifact_id = row.get("artifact_id", "")
    if row.get("type") == "html_form" and "content" in row:
        try:
            data = row.pop("content").encode("utf-8")
        except UnicodeEncodeError:
            data = None     # a lone surrogate: pending, as the Host (canonical v2-01)
        marker = {"reason": "summary", "version": row.get("version"), "updated_at": row.get("updated_at", 0)}
        if data is None or artifact_id in artifact_summary["hash_pending"]:
            marker.update({"bytes": None, "size_unknown": True, "sha256": None, "hash_pending": True})
        elif artifact_id in artifact_summary.get("unknown_hash", []):
            # Not a hash of this content either: a client must not check it.
            marker.update({"bytes": len(data), "sha256": "c9:" + hashlib.sha256(data + b"x").hexdigest()})
        else:
            sha = hashlib.sha256(data + (b"x" if artifact_id in artifact_summary["wrong_sha"] else b"")).hexdigest()
            marker.update({"bytes": len(data), "sha256": "c1:" + sha})
        row["content_omitted"] = marker
    goal = (row.get("plan") or {}).get("goal") if isinstance(row.get("plan"), dict) else None
    if isinstance(goal, dict) and "history" in goal:
        history = goal.pop("history")
        # As the Host: opaque to clients, who only compare it.
        canonical = json.dumps(history, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode("utf-8", "surrogatepass")
        digest = None if artifact_id in artifact_summary["digest_pending"] else "h1:" + hashlib.sha256(canonical).hexdigest()
        goal["history_omitted"] = {"reason": "summary", "count": len(history),
                                   "last_at": history[-1].get("at") if history else None, "digest": digest}
        if digest is None:
            goal["history_omitted"]["digest_pending"] = True
    return row


def search_answer(query):
    """GET /search as docs/protocol.md has it: the rows of every chat that
    hold each word of `q` at the start of one of their words, newest first,
    in pages; `before` is an offset into the hits here (opaque to clients)."""
    words = [w for w in re.findall(r"\w+", query.get("q", "").lower())]
    if not words:
        return 400, {"error": "nothing to search for in q"}
    session = query.get("session", "")
    limit = max(1, min(int(query.get("limit", "20") or 20), 100))
    if message_search["page"]:
        limit = min(limit, message_search["page"])
    before = query.get("before") or "0"
    if not before.isdigit():
        return 400, {"error": "before is not a cursor"}
    found = []
    with state_lock:
        for agent in agents:
            name = agent["session"]
            if session and session not in (name, agent.get("agent_id")):
                continue
            for row in turns.get(name, []):
                if row.get("role") not in ("user", "assistant") or row.get("activity") or row.get("kind") == "live":
                    continue
                text = " ".join((row.get("display_text") or row.get("text") or "").split())
                said = re.findall(r"\w+", text.lower())
                if all(any(w.startswith(word) for w in said) for word in words):
                    found.append((row.get("timestamp", ""), row.get("revision", 0), agent, row, text))
    found.sort(key=lambda f: (f[0], f[1]), reverse=True)
    start = int(before)
    page = found[start:start + limit]
    hits = []
    for timestamp, revision, agent, row, text in page:
        parts, at = [], 0
        for m in re.finditer(r"\w+", text):
            if any(m.group().lower().startswith(word) for word in words):
                if m.start() > at:
                    parts.append({"text": text[at:m.start()], "match": False})
                parts.append({"text": m.group(), "match": True})
                at = m.end()
        if at < len(text):
            parts.append({"text": text[at:], "match": False})
        hits.append({"session": agent["session"], "agent_id": agent.get("agent_id", ""), "name": agent.get("persona", ""),
                     "message_id": row["id"], "role": row["role"], "timestamp": timestamp, "revision": revision,
                     "snippet": text, "parts": parts})
    following = str(start + limit) if start + limit < len(found) else None
    answer = {"q": query.get("q", ""), "hits": hits, "next_before": following, "partial": message_search["partial"]}
    if session:
        answer["total"] = len(found)
    if message_search.get("unsolicited_positions"):
        answer["positions"] = []
    if query.get("positions") == "1" and message_search["positions"]:
        if not session:
            return 400, {"error": "positions needs a session"}
        oldest_first = list(reversed(found))[-2000:]
        answer["positions"] = [{"message_id": f[3]["id"], "revision": f[1], "timestamp": f[0]} for f in oldest_first]
        answer["positions_truncated"] = len(found) > 2000
    return 200, answer


def record(entry):
    entry.setdefault("at", time.time())
    with open(log_path, "a") as handle:
        handle.write(json.dumps(entry) + "\n")


# render_spec (Host feature render_spec, issue 428): the Host draws the kind
# only for a client its per-client table names at or above its minimum
# (server_identity.render_spec_capable); /__control/render-spec-clients
# replaces the table. The form's payload is kept apart from the row, as the
# Host keeps it; its one accepted submission beside it.
render_spec_min = {"ios": 74}
# Catalog version 2 (chart, table, button; issue 673): drawn only for a
# client named here too (server_identity.RENDER_SPEC_V2_MIN_CONTRACT); an
# unnamed client gets a v2 form as the plain card.
render_spec_v2_min = {}
render_spec_submissions = {}
_CLIENT = re.compile(r"([A-Za-z][A-Za-z0-9_-]{0,31})/[A-Za-z0-9._-]{1,80} contract=([0-9]{1,9})")
RENDER_SPEC_PAYLOAD = {
    "version": "preview-1", "catalog": "clarp.form", "catalog_version": 1,
    "spec": {"root": "root", "elements": {
        "root": {"type": "stack", "props": {}, "children": ["title", "intro", "verdict", "rule", "details", "pair", "echo_head", "echo"]},
        "title": {"type": "heading", "props": {"text": "Build 2968", "level": 1}},
        "intro": {"type": "text", "props": {"text": "The simulator checks passed. Two testers reported a crash in Settings on the last build; it is not confirmed fixed."}},
        "verdict": {"type": "card", "props": {"title": "Your call"}, "children": ["decision", "reason"]},
        "decision": {"type": "choice", "props": {"label": "What should happen", "value": {"$bindState": "/decision"}, "options": [
            {"value": "ship", "label": "Send it to all testers"},
            {"value": "internal", "label": "Send it to the internal group only"},
            {"value": "hold", "label": "Hold it until the crash is confirmed fixed"},
            {"value": "drop", "label": "Drop this build"}]}},
        "reason": {"type": "text_field", "props": {"label": "Reason", "placeholder": "Why, in a sentence or two", "multiline": True, "value": {"$bindState": "/reason"}}},
        "rule": {"type": "divider", "props": {}},
        "details": {"type": "card", "props": {}, "children": ["sub", "testers", "notify", "quiet"]},
        "sub": {"type": "heading", "props": {"text": "Details", "level": 2}},
        "testers": {"type": "text_field", "props": {"label": "Tester group", "placeholder": "internal", "value": {"$bindState": "/testers"}}},
        "notify": {"type": "toggle", "props": {"label": "Tell the testers when it is out", "value": {"$bindState": "/notify"}}},
        "quiet": {"type": "toggle", "props": {"label": "Skip the release notes", "value": {"$bindState": "/quiet"}}},
        "pair": {"type": "stack", "props": {"axis": "horizontal"}, "children": ["left", "right"]},
        "left": {"type": "text", "props": {"text": "Checks: 214 of 214."}},
        "right": {"type": "text", "props": {"text": "Size: 48 MB."}},
        "echo_head": {"type": "heading", "props": {"text": "Group as typed", "level": 3}},
        "echo": {"type": "text", "props": {"text": {"$state": "/testers"}}}},
        "state": {"notify": True, "testers": "internal"}},
    "submit": {"intent": "release_call", "label": "Send my call"},
    "answer_schema": {"type": "object", "required": ["decision", "reason"], "properties": {
        "decision": {"type": "string", "enum": ["ship", "internal", "hold", "drop"]},
        "reason": {"type": "string", "minLength": 10, "maxLength": 400},
        "testers": {"type": "string", "maxLength": 20},
        "notify": {"type": "boolean"}, "quiet": {"type": "boolean"}}},
}
# The Host's v2 example (tests/fixtures/render_spec/deploy-v2.json) with a
# bar chart in decimals, a pie, numbers in the table and a required note.
RENDER_SPEC_V2_PAYLOAD = {
    "version": "deploy-7", "catalog": "clarp.form", "catalog_version": 2,
    "spec": {"root": "root", "state": {}, "elements": {
        "root": {"type": "stack", "props": {}, "children": ["lat", "load", "share", "cmp", "note", "row"]},
        "lat": {"type": "chart", "props": {"kind": "line", "title": "p95 latency", "unit": "ms", "series": [
            {"name": "before", "points": [{"x": "Mon", "y": 120}, {"x": "Tue", "y": 118}, {"x": "Wed", "y": 121}]},
            {"name": "after", "points": [{"x": "Mon", "y": 80}, {"x": "Tue", "y": 77}, {"x": "Wed", "y": 79}]}]}, "children": []},
        "load": {"type": "chart", "props": {"kind": "bar", "title": "CPU per host", "y_label": "Load", "unit": "%", "decimals": 1, "series": [
            {"name": "before", "points": [{"x": "one", "y": 625}, {"x": "two", "y": 418}, {"x": "three", "y": 125}]},
            {"name": "after", "points": [{"x": "one", "y": 402}, {"x": "two", "y": 391}, {"x": "three", "y": 120}]}]}, "children": []},
        "share": {"type": "chart", "props": {"kind": "pie", "title": "Traffic share", "unit": "%", "series": [
            {"name": "share", "points": [{"x": "eu", "y": 55}, {"x": "us", "y": 35}, {"x": "asia", "y": 10}]}]}, "children": []},
        "cmp": {"type": "table", "props": {"title": "Hosts", "columns": [
            {"key": "host", "label": "Host"}, {"key": "ok", "label": "Healthy", "align": "end"},
            {"key": "p95", "label": "p95 ms", "align": "end", "decimals": 1}, {"key": "requests", "label": "Requests", "align": "end"},
            {"key": "region", "label": "Region"}],
            "rows": [{"host": "one", "ok": True, "p95": 802, "requests": 12500, "region": "eu-north"},
                     {"host": "two", "ok": False, "p95": 771, "requests": 9100, "region": None},
                     {"host": "three", "ok": True, "requests": 4}]}, "children": []},
        "note": {"type": "text_field", "props": {"label": "Note", "placeholder": "Why", "value": {"$bindState": "/note"}}, "children": []},
        "row": {"type": "stack", "props": {"axis": "horizontal"}, "children": ["ship", "hold"]},
        "ship": {"type": "button", "props": {"label": "Ship it", "action": "ship", "style": "primary"}, "children": []},
        "hold": {"type": "button", "props": {"label": "Hold", "action": "hold", "style": "destructive", "confirm": "Hold the release?"}, "children": []}}},
    "answer_schema": {"type": "object", "properties": {
        "action": {"type": "string", "enum": ["ship", "hold"]}, "note": {"type": "string", "maxLength": 500}},
        "required": ["action", "note"]},
}
RENDER_SPEC_REASONS = {
    "client_contract": "This app cannot answer forms on this Host.",
    "already_answered": "This form was already answered.",
    "version_mismatch": "The form changed since it was opened.",
    "missing_key": "An answer the form requires is missing.",
    "intent_mismatch": "The answer is for another form.",
    "not_open": "This form is not open.",
}


def render_spec_artifact(artifact_id):
    return next((a for a in artifacts if a.get("artifact_id") == artifact_id and a.get("type") == "render_spec"), None)


def reopen_render_specs():
    with state_lock:
        render_spec_submissions.clear()
        for artifact in artifacts:
            if artifact.get("type") == "render_spec":
                artifact["status"] = "ready"
                artifact["updated_at"] = int(time.time() * 1000)


def render_spec_capable(header):
    found = _CLIENT.fullmatch(header or "")
    if not found:
        return False
    minimum = render_spec_min.get(found.group(1))
    return isinstance(minimum, int) and minimum >= 1 and int(found.group(2)) >= minimum


def render_spec_level(header):
    """The newest catalog version the client draws: 0, 1 or 2
    (server_identity.render_spec_level)."""
    if not render_spec_capable(header):
        return 0
    found = _CLIENT.fullmatch(header or "")
    minimum = render_spec_v2_min.get(found.group(1))
    return 2 if isinstance(minimum, int) and minimum >= 1 and int(found.group(2)) >= minimum else 1


def answered_button(row, payload):
    """An answered v2 button form's chosen button on every row
    (render_spec_store.answered_button, Host contract 138)."""
    if payload.get("catalog_version") != 2 or row.get("status") != "completed":
        return {}
    labels = {e["props"]["action"]: e["props"]["label"] for e in payload["spec"]["elements"].values() if e["type"] == "button"}
    held = render_spec_submissions.get(row.get("artifact_id"))
    action = ((held or {}).get("answers") or {}).get("state", {}).get("action")
    return {"answered_action": action, "answered_label": labels[action]} if action in labels else {}


def spec_canonical(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode()


def spec_identity(payload):
    raw = spec_canonical(payload["spec"])
    return {"version": payload["version"], "bytes": len(raw), "sha256": "c1:" + hashlib.sha256(raw).hexdigest()}


def render_view(row, capable, full):
    """A render_spec row as the Host projects it (render_spec_store): the
    plain row for a client that does not draw its catalog version
    (`capable`, render_spec_level's); for one that does, the marker (never
    the spec), and on the single read the payload flat beside it. An
    answered button form names its button on every row."""
    if row.get("type") != "render_spec":
        return row
    payload = row.get("render_payload") or RENDER_SPEC_PAYLOAD
    out = {k: v for k, v in row.items() if k != "render_payload"}
    out.update(answered_button(out, payload))
    if int(capable) < payload["catalog_version"]:
        return out
    identity = spec_identity(payload)
    out.update({k: payload[k] for k in ("version", "catalog", "catalog_version")})
    out["catalog_sha256"] = "c1:fake"
    out["element_count"] = len(payload["spec"]["elements"])
    if not full:
        out["content_omitted"] = {**identity, "updated_at": out.get("updated_at", 0)}
        return out
    out.update({k: copy.deepcopy(payload[k]) for k in ("spec", "submit", "answer_schema") if k in payload})
    out["content_identity"] = identity
    if out.get("artifact_id") in render_spec_submissions:
        out["submission"] = copy.deepcopy(render_spec_submissions[out["artifact_id"]])
    return out


def lane_settings_now():
    """The settings the Host uses now, the auto ones with the feature."""
    now = copy.deepcopy(lanes["settings"])
    if lanes_auto["on"]:
        now.update(copy.deepcopy(lanes_auto["settings"]))
    if lanes_pressure["on"]:
        now.update(copy.deepcopy(lanes_pressure["settings"]))
    return now


def lane_settings_answer():
    answer = {**lane_settings_now(), "ranges": copy.deepcopy(LANE_RANGES), "held": copy.deepcopy(lanes["held"])}
    if lanes_auto["on"]:
        answer["ranges"].update(copy.deepcopy(LANE_AUTO_RANGES))
        answer["held"].update(copy.deepcopy(lanes_auto["free"]))
    if lanes_pressure["live"] and not lanes_pressure["on"]:
        # lanes_live (contract 194): the live lanes and cold starts, no pressure.
        status = lanes_pressure["status"]
        answer.update({k: copy.deepcopy(status[k]) for k in ("live", "cold_starts_last_hour") if k in status})
    if lanes_pressure["on"]:
        answer["ranges"].update(copy.deepcopy(LANE_PRESSURE_RANGES))
        answer.update(copy.deepcopy(lanes_pressure["status"]))
        if isinstance(answer.get("pressure"), dict):
            limits = lanes_pressure["settings"]
            answer["pressure"]["thresholds"] = {"cpu_some_avg60": limits["pressure_cpu_percent"],
                                                "io_some_avg60": limits["pressure_io_percent"],
                                                "memory_full_avg10": limits["pressure_memory_percent"]}
    return answer


def lane_settings_change(body):
    """POST /lane-settings as the Host answers it: (status, body)."""
    if not isinstance(body, dict):
        return 400, {"ok": False, "code": "bad_json", "error": "the body must be a JSON object"}
    settings = lane_settings_now()
    ranges = {**LANE_RANGES, **(LANE_AUTO_RANGES if lanes_auto["on"] else {}),
              **(LANE_PRESSURE_RANGES if lanes_pressure["on"] else {})}
    known = [k for k in body if k in settings and body[k] is not None]
    if not known:
        return 400, {"ok": False, "code": "nothing_to_change", "error": "name a setting to change"}
    changes = {}
    for key in known:
        value, now = body[key], settings[key]
        if value == now:
            continue
        if key == "limits":
            if value not in ("auto", "fixed"):
                return 400, {"ok": False, "code": "wrong_type", "error": 'limits must be "auto" or "fixed"', "setting": key}
        elif key.endswith("_chat_lane"):
            if not isinstance(value, bool):
                return 400, {"ok": False, "code": "wrong_type", "error": f"{key} must be true or false", "setting": key}
        else:
            span = ranges[key]
            if isinstance(value, bool) or not isinstance(value, int):
                return 400, {"ok": False, "code": "wrong_type", "error": f"{key} must be a whole number", "setting": key, "range": span}
            if not span["min"] <= value <= span["max"]:
                return 400, {"ok": False, "code": "out_of_range", "error": f"{key} must be between {span['min']} and {span['max']}",
                             "setting": key, "range": span}
        changes[key] = value
    # A count or a budget set selects the fixed limits, unless the request names limits.
    if lanes_auto["on"] and "limits" not in body and ("most" in changes or "memory_mb" in changes):
        changes["limits"] = "fixed"
    if changes:
        for key, value in changes.items():
            owner = next(group for group in (lanes["settings"], lanes_auto["settings"], lanes_pressure["settings"]) if key in group)
            owner[key] = value
        broadcast({"type": "lane-settings-updated", **lane_settings_now()})
    return 200, lane_settings_answer()


def broadcast(event):
    global event_id
    with state_lock:
        event_id += 1
        payload = f"id: {event_id}\ndata: {json.dumps(event)}\n\n".encode()
        for subscriber in list(subscribers):
            full = viewport_full.get(id(subscriber))
            if full is not None and event.get("type") == "transcript-updated" and event.get("session") not in full:
                continue  # a background chat: its preview tells the list
            subscriber.put(payload)


def roster_event(body):
    """Changes an agent's row as `set` says, and its maker's as `parent.set`,
    then sends the change's agent-roster event: with roster_fields on and a
    carried kind, its `fields` (and the maker's in `parent`) as the rows
    have them now; otherwise only {type, kind, session}."""
    session, kind = body.get("session", ""), body.get("kind", "updated")
    parent = body.get("parent") or {}
    event = {"type": "agent-roster", "kind": kind, "session": session}
    with state_lock:
        rows = {a["session"]: a for a in agents}
        if session in rows:
            rows[session].update(body.get("set", {}))
        if parent.get("session") in rows:
            rows[parent["session"]].update(parent.get("set", {}))
        if roster_rows["fields"] and kind in ROSTER_CARRIED and session in rows and body.get("set"):
            row = rows[session]
            event["agent_id"] = row["agent_id"]
            event["fields"] = {key: copy.deepcopy(row.get(key)) for key in body["set"]}
            if kind == "chat_view":
                event["chat_view"] = row.get("chat_view")
            if parent.get("session") in rows:
                maker = rows[parent["session"]]
                event["parent"] = {"session": maker["session"], "agent_id": maker["agent_id"],
                                   "fields": {key: copy.deepcopy(maker.get(key)) for key in parent.get("set", {})}}
    broadcast(event)


def roster_burst_event(i, tag):
    """The `i`th roster event of a busy stretch, in turn: Mike's helper state
    with Rachel's counts, Rachel muted or not, Mike's chat view, then two
    kinds an app reads one row for (Mike's portrait, Rachel's stale work).
    The texts carry `tag`, so the last event of each kind leaves a known
    value."""
    step = i % 5
    if step == 0:
        running = (i // 5) % 2 == 0
        return {"session": "mike", "kind": "helper-state",
                "set": {"helper_state": "running" if running else "reported", "archived_at": None},
                "parent": {"session": "rachel", "set": {"latest_state": "background" if running else "idle",
                                                         "status_text": f"{tag} {i}", "child_count": 1,
                                                         "running_children": 1 if running else 0,
                                                         "background_jobs": {"count": 0, "sub_agents": 1 if running else 0}}}}
    if step == 1:
        return {"session": "rachel", "kind": "mute-changed", "set": {"muted": (i // 5) % 2 == 0}}
    if step == 2:
        return {"session": "mike", "kind": "chat_view", "set": {"chat_view": "session" if (i // 5) % 2 == 0 else "conversation"}}
    if step == 3:
        return {"session": "mike", "kind": "portrait-selected", "set": {"avatar_symbol": f"{tag}-{i}"}}
    return {"session": "rachel", "kind": "stale-work", "set": {"status_text": f"{tag} stale {i}"}}


def broadcast_live(session, event):
    """A `live` event: no SSE id (never replayed), only to the streams that
    asked for this session or for every one."""
    payload = f"data: {json.dumps(event)}\n\n".encode()
    with state_lock:
        for subscriber in list(subscribers):
            wanted = live_filters.get(id(subscriber))
            if wanted is not None and (session in wanted or "*" in wanted):
                subscriber.put(payload)


def live_view(session):
    view = live_truth.get(session)
    if view is None:
        view = live_truth[session] = LiveView()
        view.apply_snapshot({"epoch": "boot-a", "lseq": 0, "activity": {"state": "idle"}, "turn": None, "items": []})
    return view


def live_snapshot(session):
    view = live_view(session)
    agent = next((a for a in agents if a["session"] == session), {})
    return {"conv": agent.get("conversation_id", ""), "session": session, "agent_id": agent.get("agent_id", ""),
            "epoch": view.epoch, "lseq": view.lseq, "server_now_ms": int(time.time() * 1000),
            "activity": copy.deepcopy(view.activity), "turn": copy.deepcopy(view.turn),
            "items": copy.deepcopy(view.items()), "tool_explanations": dict(tool_explanation_settings),
            "main_turn": copy.deepcopy(main_turns.get(session))}


def live_step(session, step, skip=()):
    """One recorded step: a snapshot becomes what GET /live answers; an
    event feeds the reducer and goes out unless its lseq is skipped (a gap)."""
    (name, payload), = step.items()
    with state_lock:
        view = live_view(session)
        if name == "snapshot":
            view.apply_snapshot(payload)
            return
        if view.awaiting_snapshot or view.epoch != payload.get("epoch"):
            # The Host's own truth never waits: a new epoch starts afresh.
            view.awaiting_snapshot = False
            if view.epoch != payload.get("epoch"):
                view.apply_snapshot({"epoch": payload.get("epoch"), "lseq": payload["lseq"] - 1,
                                     "activity": view.activity, "turn": view.turn, "items": view.items()})
        view.apply_event(payload)
        view.awaiting_snapshot = False
    if payload["lseq"] not in skip:
        broadcast_live(session, {**payload, "session": session})


def shifted(value, shift):
    """A recorded step with every `*_ms` time moved by `shift` ms."""
    if isinstance(value, dict):
        return {k: v + shift if k.endswith("_ms") and isinstance(v, int) and not isinstance(v, bool) and v > 10**12 else shifted(v, shift)
                for k, v in value.items()}
    if isinstance(value, list):
        return [shifted(v, shift) for v in value]
    return value


def iso_at(ms, offset_hours=0):
    """An ISO 8601 stamp with an explicit offset, as the Host requires."""
    import datetime
    zone = datetime.timezone(datetime.timedelta(hours=offset_hours))
    return datetime.datetime.fromtimestamp(ms / 1000, zone).isoformat(timespec="seconds")


def big_report():
    """A 1.16 MB self-contained HTML report (see the html_big fixture)."""
    import base64, random
    rng = random.Random(7)
    blob = lambda n: base64.b64encode(bytes(rng.getrandbits(8) for _ in range(n * 3 // 4))).decode()[:n]
    links = ["https://www.digdir.no/media/2291/download", "https://lovdata.no/lov/2017-06-16-51/§18",
             "https://info.altinn.no/nyheter/enklere-tilgangsstyring-i-nye-altinn/", "https://www.err.ee/1610076352/"]
    style = ("@font-face{font-family:\"Archivo\";src:url(data:font/woff2;base64," + blob(150_000) + ") format(\"woff2\")}"
             + "".join(".c%d{margin:%dpx;background:url(data:image/png;base64,%s)}" % (i, i, blob(3_000)) for i in range(16)))
    script = ("(function(){const s=document.querySelectorAll('section');for(let i=0;i<s.length;i++){if(i<3&&s[i].offsetTop>0){"
              "s[i].classList.add('seen')}}document.querySelectorAll('a[href^=\"#\"]').forEach(a=>a.addEventListener('click',e=>{}));"
              "/* filler */" + "x".join(str(i) for i in range(4_000)) + "})();")
    sizes = [114_551, 20_015, 20_547, 21_495, 79_895, 70_267, 60_559, 60_935, 50_755, 63_151, 53_271, 66_531]
    parts = ['<!doctype html><html lang="nb"><head><meta charset="utf-8"><title>Agentretten</title><style>', style,
             '</style></head><body><nav><a class="logo" href="#">§ Agentretten</a> <a href="#historier">Historiene</a> '
             '<a href="#fakta">Fakta</a></nav>']
    for i, size in enumerate(sizes):
        parts.append('<section id="s%d"><h2>Del %d: Du er ikke en maskin</h2>' % (i, i))
        parts.append('<img alt="illustrasjon %d" src="data:image/webp;base64,%s">' % (i, blob(size)))
        for j in range(12):
            parts.append('<p>Likevel bruker norske systemer kroppen og hodet ditt som grensesnitt &amp; det koster tid. '
                         'Se <a href="%s">kilden</a> og <a href="#fakta">fakta</a>.</p>' % links[(i + j) % len(links)])
        parts.append('</section>')
    parts += ['<script>', script, '</script></body></html>']
    html = "".join(parts)
    return html + "<!--" + "p" * max(0, 1_158_099 - len(html) - 7) + "-->"


def artifact_fixtures(kind, session, now_ms):
    """Realistic artifacts of one type, as the Host's flat-v1 list returns
    them: long titles, failed and expired states, missing parts."""
    s = session
    day = 86_400_000
    if kind == "countdown":
        return [
            {"artifact_id": "cd-launch", "type": "countdown", "status": "active", "session": s,
             "title": "Launch window for the Nordics production rollout of the new billing pipeline (phase two of three)",
             "summary": "Freeze starts an hour before.", "content": "Remember to **page** the on-call.",
             "target_at": iso_at(now_ms + day + 7_384_000 + 600, 2), "time_zone": "Europe/Oslo"},
            {"artifact_id": "cd-reached", "type": "countdown", "status": "active", "session": s, "title": "Stand-up",
             "target_at": iso_at(now_ms - 20_000), "time_zone": "UTC"},
            {"artifact_id": "cd-past", "type": "countdown", "status": "completed", "session": s, "title": "Deploy finished",
             "target_at": iso_at(now_ms - 7_505_000, -4), "time_zone": "America/New_York"},
            {"artifact_id": "cd-cancelled", "type": "countdown", "status": "cancelled", "session": s, "title": "Offsite (called off)",
             "target_at": iso_at(now_ms + 3 * day, 2), "time_zone": "Europe/Oslo"},
            {"artifact_id": "cd-broken", "type": "countdown", "status": "active", "session": s, "title": "Someday",
             "target_at": "next tuesday", "time_zone": "UTC"},
        ]
    if kind == "render_spec":
        return [
            {"artifact_id": "rs-release", "type": "render_spec", "status": "ready", "session": s,
             "title": "Release check", "summary": "Your call on tonight's build.", "reference_id": "",
             "source_trace_id": ""},
        ]
    if kind == "render_spec_v2":
        return [
            {"artifact_id": "rs-deploy", "type": "render_spec", "status": "ready", "session": s,
             "title": "Deploy check", "summary": "Ship or hold the release.", "reference_id": "",
             "source_trace_id": "", "render_payload": copy.deepcopy(RENDER_SPEC_V2_PAYLOAD)},
        ]
    if kind == "html_form":
        form = ("<h1>Trip planner</h1><form><label>Destination <input name=\"destination\" value=\"Bergen\"></label>"
                "<label>Nights <input name=\"nights\" type=\"number\" value=\"2\"></label>"
                "<label><input name=\"train\" type=\"checkbox\"> By train</label><button>Send</button></form>")
        schema = {"type": "object", "properties": {"destination": {"type": "string"}, "nights": {"type": "number"},
                                                   "train": {"type": "boolean"}}}
        return [
            {"artifact_id": "form-trip", "type": "html_form", "status": "active", "session": s, "version": 3,
             "title": "Plan the team offsite: destination, nights, and whether we take the night train from Oslo",
             "summary": "Pick where we go and for how long.", "content": form, "answer_schema": schema},
            {"artifact_id": "form-report", "type": "html_form", "status": "ready", "session": s, "version": 1, "read_only": True,
             "title": "Quarterly cost report", "summary": "Spend by team, read only.",
             "content": "<h1>Costs</h1><p>Compute is <b>up 12%</b>.</p><ul><li>Core: 40k</li><li>Web: 12k</li></ul>",
             "answer_schema": {"type": "object", "properties": {}}},
            {"artifact_id": "form-stale", "type": "html_form", "status": "active", "session": s, "version": 1,
             "title": "Lunch order", "summary": "", "content": "<form><input name=\"dish\"></form>",
             "answer_schema": {"type": "object", "properties": {"dish": {"type": "string"}}}},
        ]
    if kind == "html_open":
        # Pages that reach out: an external script, stylesheet, picture and
        # fetch, each marked with the page it came from, and a link away.
        def outside(page):
            # First: each request the page's policy refuses is written down.
            return ("<p id=\"refused\"></p><script>document.addEventListener('securitypolicyviolation', (e) => {"
                    "document.getElementById('refused').textContent += ' REFUSED[' + e.blockedURI + ']';});"
                    "try { new WebSocket('ws://sock.example.com/plain?from=" + page + "'); } catch (e) {}"
                    "try { new WebSocket('wss://sock.example.com/secure?from=" + page + "'); } catch (e) {}"
                    "fetch('http://plain.example.com/http-fetch?from=" + page + "').catch(() => {});</script>"
                    "<img src=\"http://plain.example.com/http-img?from=" + page + "\" alt=\"\">"
                    "<script src=\"https://cdn.example.com/chart.js?from=%s\"></script>"
                    "<link rel=\"stylesheet\" href=\"https://fonts.example.com/css?from=%s\">"
                    "<img src=\"https://images.example.com/logo.png?from=%s\" alt=\"logo\">"
                    "<script>fetch('https://api.example.com/rates?from=%s').then(r => r.text()).then(t => {"
                    "document.title = 'fetched ' + t;}, () => {});</script>"
                    "<a href=\"https://links.example.com/away?from=%s\">away</a> <a href=\"#top\">top</a>") % ((page,) * 5)
        return [
            {"artifact_id": "open-report", "type": "html_form", "status": "ready", "session": s, "version": 1, "read_only": True,
             "title": "Exchange rates", "summary": "Live rates, read only.",
             "content": "<h1 id=\"top\">Rates</h1><p id=\"rates\">Loading</p>" + outside("report"),
             "answer_schema": {"type": "object", "properties": {}}},
            {"artifact_id": "open-form", "type": "html_form", "status": "active", "session": s, "version": 1,
             "title": "Pick a currency", "summary": "", "content": "<form><input name=\"currency\"></form>" + outside("form"),
             "answer_schema": {"type": "object", "properties": {"currency": {"type": "string"}}}},
        ]
    if kind == "html_big":
        # The shape of a real 1.16 MB report: a 200 KB style with a data: font,
        # twelve data: WebP pictures, a 23 KB inline script, ~600 tags of
        # text, fragment links and plain external links.
        return [
            {"artifact_id": "big-report", "type": "html_form", "status": "ready", "session": s, "version": "1", "read_only": True,
             "title": "Agentretten, offentlig stil", "summary": "A long self-contained report.",
             "content": big_report(), "answer_schema": {"type": "object", "properties": {}, "additionalProperties": False}},
            {"artifact_id": "big-net", "type": "html_form", "status": "ready", "session": s, "version": "1", "read_only": True,
             "title": "The same report, with a connection", "summary": "", "connect_origins": ["https://api.example.com"],
             "content": big_report(), "answer_schema": {"type": "object", "properties": {}, "additionalProperties": False}},
        ]
    if kind == "decision":
        def decision(did, status, revision=4, **more):
            return {"decision_id": did, "question": "", "context": "", "status": status, "revision": revision,
                    "response_type": "approval", "response_effort": "quick", "urgency": "normal", **more}
        return [
            {"artifact_id": "dec-deploy", "type": "decision", "status": "active", "session": s,
             "title": "Deploy the billing migration to production tonight, during the low-traffic window after 22:00",
             "decision": decision("d-deploy", "pending", question="Deploy the billing migration tonight?",
                                  context="All checks are green on staging. Rolling back takes about ten minutes.",
                                  yes_label="Ship it", no_label="Hold", urgency="time_sensitive", response_effort="review",
                                  priority_reason="Blocks the release train")},
            {"artifact_id": "dec-refused", "type": "decision", "status": "active", "session": s, "title": "Rotate the API keys",
             "decision": decision("d-refused", "pending", revision=2, question="Rotate the keys now?",
                                  _host_revision=3)},
            {"artifact_id": "dec-discard", "type": "decision", "status": "active", "session": s, "title": "Archive old branches",
             "decision": decision("d-discard", "pending", question="Archive the 40 merged branches?",
                                  deadline_at=iso_at(now_ms + 2 * day))},
            {"artifact_id": "dec-approved", "type": "decision", "status": "completed", "session": s, "title": "Upgrade Postgres",
             "decision": decision("d-approved", "accepted", question="Upgrade to Postgres 17?", resolved_choice="accepted")},
            {"artifact_id": "dec-declined", "type": "decision", "status": "completed", "session": s, "title": "Delete the staging data",
             "decision": decision("d-declined", "rejected", question="Delete staging data?", resolved_choice="rejected")},
            {"artifact_id": "dec-expired", "type": "decision", "status": "expired", "session": s, "title": "Book the venue",
             "decision": decision("d-expired", "expired", question="Book it before Friday?")},
            {"artifact_id": "dec-waiting", "type": "decision", "status": "completed", "session": s, "title": "Merge the docs PR",
             "decision": decision("d-waiting", "accepted", question="Merge it?", delivery_pending=True)},
            {"artifact_id": "dec-missing", "type": "decision", "status": "active", "session": s, "title": "A decision without its question"},
            {"artifact_id": "dec-click", "type": "decision", "status": "active", "session": s, "title": "Turn on the nightly backups",
             "decision": decision("d-click", "pending", question="Back up every night at 03:00?", yes_label="Turn on", no_label="Not now")},
        ]
    if kind == "question":
        def question(did, status, options, revision=7, **more):
            return {"decision_id": did, "status": status, "revision": revision, "response_type": "single_choice",
                    "response_effort": "quick", "urgency": "normal", "options": options, **more}
        trip = [{"id": "bergen", "label": "Bergen", "description": "Fjords and rain; seven hours by train from Oslo."},
                {"id": "tromso", "label": "Tromsø", "description": "Northern lights season starts in October."},
                {"id": "stay", "label": "Stay in Oslo (recommended)", "description": ""}]
        days = [{"id": "thu", "label": "Thursday"}, {"id": "fri", "label": "Friday"}]
        return [
            {"artifact_id": "q-trip", "type": "question", "status": "active", "session": s,
             "title": "Where should the team offsite go this autumn, given the budget we agreed in August?",
             "decision": question("q-trip", "pending", trip, question="Where should we go?",
                                  context="Budget is 40k for twelve people, travel included.", recommended_option_id="tromso",
                                  allow_custom_text=True, response_effort="short")},
            {"artifact_id": "q-custom", "type": "question", "status": "active", "session": s, "title": "Pick the demo day",
             "decision": question("q-custom", "pending", days, question="Which day suits the demo?", allow_custom_text=True)},
            {"artifact_id": "q-picked", "type": "question", "status": "completed", "session": s, "title": "Database for the prototype",
             "decision": question("q-picked", "answered", [{"id": "pg", "label": "Postgres"}, {"id": "lite", "label": "SQLite"}],
                                  question="Which database?", answer={"option_id": "lite"})},
            {"artifact_id": "q-written", "type": "question", "status": "completed", "session": s, "title": "Name the release",
             "decision": question("q-written", "answered", [{"id": "a", "label": "Aurora"}], question="Which name?",
                                  allow_custom_text=True, answer={"text": "Let's call it Fjord instead"})},
            {"artifact_id": "q-ranking", "type": "question", "status": "active", "session": s, "title": "Rank the features",
             "decision": {**question("q-ranking", "pending", []), "response_type": "ranking", "question": "Rank them"}},
            {"artifact_id": "q-escape", "type": "question", "status": "active", "session": s, "title": "Venue for the dinner",
             "decision": question("q-escape", "pending", [{"id": "inn", "label": "The inn"}, {"id": "boat", "label": "The boat"}],
                                  question="Where do we eat?", allow_custom_text=True)},
            {"artifact_id": "q-click", "type": "question", "status": "active", "session": s, "title": "Coffee or tea at the offsite",
             "decision": question("q-click", "pending", [{"id": "coffee", "label": "Coffee"}, {"id": "tea", "label": "Tea"}],
                                  question="Coffee or tea?")},
        ]
    if kind == "plan":
        def item(title, status, subtasks=(), detail=""):
            return {"item_id": title[:8], "title": title, "status": status, "detail": detail, "subtasks": list(subtasks)}
        ship = [item("Freeze the API", "completed"),
                item("Port the transcript to Slint without changing how it scrolls for a reader who is up", "in_progress", [
                    item("Embed the cards", "completed"), item("Measure the row heights before and after", "in_progress")]),
                item("Write the release notes", "pending", detail="Short, for the changelog")]
        return [
            {"artifact_id": "plan-ship", "type": "plan", "status": "active", "session": s,
             "title": "Ship the Slint desktop client to the beta group before the end of the quarter",
             "summary": "Three steps, the second under way.",
             "plan": {"plan_id": "p1", "title": "Ship 2.0", "status": "active", "goal": "Beta testers on the Slint app",
                      "items": ship, "completed_count": 2, "total_count": 5}},
            {"artifact_id": "plan-done", "type": "plan", "status": "completed", "session": s, "title": "Tidy the repo",
             "plan": {"plan_id": "p2", "title": "Tidy", "status": "completed", "items": [item("Prune branches", "completed")],
                      "completed_count": 1, "total_count": 1}},
            {"artifact_id": "plan-blocked", "type": "plan", "status": "failed", "session": s, "title": "Migrate the database",
             "plan": {"plan_id": "p3", "title": "Migrate", "status": "blocked",
                      "items": [item("Back up", "completed"), item("Wait for the DBA", "blocked")], "completed_count": 1, "total_count": 2}},
            {"artifact_id": "plan-missing", "type": "plan", "status": "active", "session": s, "title": "A plan whose details went missing"},
            {"artifact_id": "plan-last", "type": "plan", "status": "active", "session": s, "title": "Rotate the certificates",
             "plan": {"plan_id": "p4", "title": "Certificates", "status": "active",
                      "items": [item("Renew", "completed"), item("Deploy the new certificates to the edge", "in_progress")],
                      "completed_count": 1, "total_count": 2}},
        ]
    if kind == "document":
        spec = ("# Slint client: design notes\n\nThe **transcript** keeps its offset while a reader is up; cards keep their height.\n\n"
                "## Keyboard\n\nK and J move over the cards on screen. Enter acts on the selected one.\n\n"
                "- one\n- two\n\n```rust\nfn main() {}\n```")
        huge = "\n\n".join(f"## Section {i}\n\nParagraph {i} of a long report, with enough words to wrap across the card's width at least once." for i in range(120))
        return [
            {"artifact_id": "doc-spec", "type": "document", "status": "ready", "session": s,
             "title": "Design notes for the Slint desktop client's transcript, cards and keyboard", "content": spec},
            {"artifact_id": "doc-summary", "type": "document", "status": "draft", "session": s, "title": "Outline only",
             "summary": "Only a summary so far; the body comes later."},
            {"artifact_id": "doc-huge", "type": "document", "status": "ready", "session": s, "title": "A very long report", "content": huge},
        ]
    if kind == "research":
        return [
            {"artifact_id": "res-market", "type": "research", "status": "ready", "session": s,
             "title": "Desktop agent clients in 2026: who ships what, on which toolkit, and why Slint",
             "summary": "Four vendors compared.",
             "content": "## Findings\n\nMost clients ship **Electron**; two ship native toolkits.\n\n## Method\n\nWe read the release notes.",
             "sources": [{"title": "Gartner forecast", "url": "https://gartner.example/r"},
                         {"title": "Vendor blog", "url": "https://vendor.example/b"},
                         {"title": "Old mirror", "url": "http://insecure.example/old"},
                         {"title": "Unlinked note"}]},
            {"artifact_id": "res-html", "type": "research", "status": "ready", "session": s, "title": "Market page",
             "content": "<!doctype html><html><body><h1>Market</h1><p>Growth is <b>12%</b> a year.</p><script>steal()</script></body></html>"},
            {"artifact_id": "res-plain", "type": "research", "status": "ready", "session": s, "title": "Notes without sources",
             "content": "Short notes."},
        ]
    if kind == "code_change":
        diff = ("diff --git a/src/main.rs b/src/main.rs\n--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,3 +1,4 @@\n"
                " use std::io;\n-fn main() {}\n+fn main() {\n+    println!(\"cards\");\n+}\n")
        return [
            {"artifact_id": "cc-big", "type": "code_change", "status": "ready", "session": s,
             "title": "Embed every artifact type in the Slint chat, test first, with stable card heights",
             "repository": "clarp", "branch": "slint-artifacts", "commit": "4560a8ed", "files_changed": 12,
             "additions": 840, "deletions": 132, "diff": diff, "source_url": "https://github.com/example/clarp/commit/4560a8ed"},
            {"artifact_id": "cc-bare", "type": "code_change", "status": "draft", "session": s, "title": "A change without details",
             "repository": ""},
            {"artifact_id": "cc-failed", "type": "code_change", "status": "failed", "session": s, "title": "Rebase onto main",
             "repository": "clarp", "branch": "rebase", "files_changed": 1, "additions": 0, "deletions": 3},
        ]
    if kind == "data":
        regions = ["Nordics", "Benelux", "Iberia", "Baltics"]
        sales = [[f"{regions[i % 4]} {i}", 100 + i, 120 + i, 90 + 2 * i, 150 + 3 * i, i % 3 == 0, None if i % 5 == 0 else "ok"]
                 for i in range(120)]
        wide = [[f"r{r}c{c}" for c in range(30)] for r in range(3)]
        return [
            {"artifact_id": "data-sales", "type": "data", "status": "ready", "session": s,
             "title": "Quarterly sales by region, every store, with the audit flags the finance team asked for",
             "columns": ["Region", "Q1", "Q2", "Q3", "Q4", "Audited", "Note"], "rows": sales,
             "chart": {"kind": "bar", "category_column": "Region", "value_column": "Q4"}},
            {"artifact_id": "data-wide", "type": "data", "status": "ready", "session": s, "title": "Thirty columns",
             "columns": [f"Column {c}" for c in range(30)], "rows": wide},
            {"artifact_id": "data-empty", "type": "data", "status": "ready", "session": s, "title": "No rows yet",
             "columns": ["Name", "Value"], "rows": []},
            {"artifact_id": "data-broken", "type": "data", "status": "failed", "session": s, "title": "Export that failed"},
        ]
    if kind == "audio":
        return [
            {"artifact_id": "aud-brief", "type": "audio", "status": "ready", "session": s,
             "title": "This morning's stand-up, summarised for the people who could not make it to the call",
             "url": "/media/aud1", "mime_type": "audio/mpeg", "file_name": "standup-summary.mp3", "duration_ms": 72000},
            {"artifact_id": "aud-gone", "type": "audio", "status": "ready", "session": s, "title": "An expired recording",
             "url": "/media/gone", "mime_type": "audio/mpeg", "file_name": "old.mp3", "duration_ms": 5000},
            {"artifact_id": "aud-elsewhere", "type": "audio", "status": "ready", "session": s, "title": "A clip on another site",
             "url": "http://evil.example/x.mp3", "mime_type": "audio/mpeg", "file_name": "x.mp3"},
        ]
    if kind == "video":
        return [
            {"artifact_id": "vid-demo", "type": "video", "status": "ready", "session": s,
             "title": "Screen recording of the new artifact cards, keyboard first, with every type in one chat",
             "url": "/media/vid1", "mime_type": "video/mp4", "file_name": "cards-demo.mp4", "duration_ms": 95000,
             "thumbnail_url": "/media/thumb-slow"},
            {"artifact_id": "vid-plain", "type": "video", "status": "ready", "session": s, "title": "No poster",
             "url": "/media/vid1", "mime_type": "video/mp4", "file_name": "plain.mp4"},
            {"artifact_id": "vid-gone", "type": "video", "status": "ready", "session": s, "title": "Expired video",
             "url": "/media/gone", "mime_type": "video/mp4", "file_name": "gone.mp4"},
            {"artifact_id": "vid-none", "type": "video", "status": "failed", "session": s, "title": "A video that never rendered"},
        ]
    if kind == "file":
        return [
            {"artifact_id": "file-pdf", "type": "file", "status": "ready", "session": s, "title": "The signed contract",
             "url": "/media/pdf1", "mime_type": "application/pdf", "file_name": "contract-2026-signed.pdf", "size_bytes": 1258291},
            {"artifact_id": "file-csv", "type": "file", "status": "ready", "session": s, "title": "Numbers",
             "url": "/media/csv1", "mime_type": "text/csv",
             "file_name": "third-quarter-numbers-for-every-region-and-store-with-the-audit-flags.csv", "size_bytes": 2048},
            {"artifact_id": "file-gone", "type": "file", "status": "ready", "session": s, "title": "Expired",
             "url": "/media/gone", "mime_type": "application/zip", "file_name": "logs.zip", "size_bytes": 900},
            {"artifact_id": "file-elsewhere", "type": "file", "status": "ready", "session": s, "title": "Elsewhere",
             "url": "https://files.example/x.bin", "mime_type": "application/octet-stream", "file_name": "x.bin"},
        ]
    if kind == "release":
        return [
            {"artifact_id": "rel-ready", "type": "release", "status": "ready", "session": s,
             "title": "Pod 2.4: artifact cards in the Slint desktop client, and the keyboard to reach them",
             "version": "2.4.0", "build": "1234", "commit": "4560a8ed", "repository": "clarp",
             "content": "## What's new\n\n- Every artifact type embedded\n- **J/K** reach the cards", "source_url": "https://github.com/example/clarp/releases/2.4.0"},
            {"artifact_id": "rel-failed", "type": "release", "status": "failed", "session": s, "title": "Nightly", "commit": "deadbeef"},
            {"artifact_id": "rel-active", "type": "release", "status": "active", "session": s, "title": "Rolling out"},
        ]
    if kind == "directory":
        return [
            {"artifact_id": "dir-out", "type": "directory", "status": "ready", "session": s, "title": "The build's output",
             "root": "workspace", "relative_path": "build/out"},
            {"artifact_id": "dir-home", "type": "directory", "status": "ready", "session": s, "title": "Downloads", "root": "home",
             "relative_path": "Downloads"},
            {"artifact_id": "dir-escape", "type": "directory", "status": "ready", "session": s, "title": "Somewhere it should not go",
             "root": "workspace", "relative_path": "../../etc"},
            {"artifact_id": "dir-link", "type": "directory", "status": "ready", "session": s, "title": "A link out of the folder",
             "root": "workspace", "relative_path": "build/outside"},
        ]
    if kind == "workflow_run":
        run = lambda n: f"https://github.com/example/clarp/actions/runs/{n}"
        return [
            {"artifact_id": "wf-ci", "type": "workflow_run", "status": "active", "session": s,
             "title": "CI for the artifact cards branch: build, unit tests, every headless check, and the release bundle",
             "provider": "github", "run_id": "901", "run_url": run(901), "workflow_name": "CI",
             "current_step": "Run the headless checks (artifacts, transcript, composer, panes)", "total_steps": 8, "completed_steps": 3},
            {"artifact_id": "wf-queued", "type": "workflow_run", "status": "active", "session": s, "title": "Nightly",
             "provider": "github", "run_id": "902", "run_url": run(902), "workflow_name": "Nightly"},
            {"artifact_id": "wf-done", "type": "workflow_run", "status": "completed", "conclusion": "success", "session": s,
             "title": "Lint", "provider": "github", "run_id": "903", "run_url": run(903), "workflow_name": "Lint",
             "total_steps": 4, "completed_steps": 4},
            {"artifact_id": "wf-failed", "type": "workflow_run", "status": "completed", "conclusion": "failure", "session": s,
             "title": "Deploy", "provider": "github", "run_id": "904", "run_url": run(904), "workflow_name": "Deploy",
             "current_step": "Push the image", "total_steps": 5, "completed_steps": 2},
        ]
    raise KeyError(kind)


def artifact_chat(session, kinds, now_ms):
    """A chat where each artifact is made while its own reply is written:
    an ask, then a reply 30 s later, the artifact 10 s into it. The last
    reply carries the last artifact, so the chat ends on a card."""
    made = [a for kind in kinds for a in artifact_fixtures(kind, session, now_ms)]
    base = now_ms - 3 * 3_600_000
    rows = []
    for index, artifact in enumerate(made):
        at = base + index * 60_000
        artifact.setdefault("created_at", at + 10_000)
        artifact.setdefault("updated_at", at + 10_000)
        rows.append({"id": f"ask-{index}", "role": "user", "text": f"Make the {artifact['type'].replace('_', ' ')} please",
                     "timestamp": iso_at(at)})
        rows.append({"id": f"made-{artifact['artifact_id']}", "role": "assistant",
                     "text": f"Here it is: **{artifact.get('title') or artifact.get('file_name', '')}**.",
                     "timestamp": iso_at(at + 30_000)})
    return rows, made


WS_GUID = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


def ws_frame(opcode, data):
    """A server frame (unmasked, final)."""
    import struct
    head = bytes([0x80 | opcode])
    if len(data) < 126:
        head += bytes([len(data)])
    elif len(data) < 65536:
        head += bytes([126]) + struct.pack(">H", len(data))
    else:
        head += bytes([127]) + struct.pack(">Q", len(data))
    return head + data


def ws_read(rfile):
    """A client frame: (opcode, payload), or None at the end."""
    import struct
    head = rfile.read(2)
    if len(head) < 2:
        return None
    opcode, size = head[0] & 0x0F, head[1] & 0x7F
    if size == 126:
        size = struct.unpack(">H", rfile.read(2))[0]
    elif size == 127:
        size = struct.unpack(">Q", rfile.read(8))[0]
    mask = rfile.read(4) if head[1] & 0x80 else b""
    data = rfile.read(size)
    if mask:
        data = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
    return opcode, data


def serve_terminal(handler, session):
    """The agent's terminal: refused as /__control/terminal says, else each
    binary frame echoed back as `echo:<keys>`, each size recorded, and a
    Ctrl-D (0x04) ending it with a normal close, as the CLI exiting would."""
    import base64
    import struct
    handler.close_connection = True
    refusal = dict(terminal_refusal)
    if not any(a["session"] == session for a in agents):
        refusal = {"status": 404, "body": "no such agent"}
    if refusal.get("status"):
        body = refusal.get("body", "")
        kind = "text/plain"
        if isinstance(body, dict):
            body, kind = json.dumps(body), "application/json"
        data = body.encode()
        handler.send_response(int(refusal["status"]))
        handler.send_header("Content-Type", kind)
        handler.send_header("Content-Length", str(len(data)))
        handler.send_header("Connection", "close")
        handler.end_headers()
        # The body after the headers, as a Host writing them apart sends it.
        handler.wfile.flush()
        time.sleep(0.05)
        handler.wfile.write(data)
        return
    key = handler.headers.get("Sec-WebSocket-Key", "").strip().encode()
    if handler.headers.get("Upgrade", "").lower() != "websocket" or not key:
        return handler.reply_bytes(426, b"upgrade required (websocket)", "text/plain")
    accept = base64.b64encode(hashlib.sha1(key + WS_GUID).digest()).decode()
    handler.wfile.write((
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
        f"Sec-WebSocket-Accept: {accept}\r\n\r\n").encode())
    if refusal.get("close_reason"):
        reason = refusal["close_reason"].encode()
        handler.wfile.write(ws_frame(0x8, struct.pack(">H", 1008) + reason))
        return
    path = f"/terminal/{session}"
    while True:
        frame = ws_read(handler.rfile)
        if frame is None:
            return
        opcode, data = frame
        if opcode == 0x1:
            record({"method": "WS", "path": path, "text": json.loads(data.decode())})
        elif opcode == 0x2:
            record({"method": "WS", "path": path, "keys": data.decode("utf-8", "replace")})
            if b"\x04" in data:
                handler.wfile.write(ws_frame(0x8, struct.pack(">H", 1000)))
                return
            handler.wfile.write(ws_frame(0x2, b"echo:" + data))
        elif opcode == 0x8:
            handler.wfile.write(ws_frame(0x8, data[:2]))
            return
        elif opcode == 0x9:
            handler.wfile.write(ws_frame(0xA, data))


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def authorized(self):
        return self.headers.get("Authorization") in (f"Bearer {TOKEN}", f"Bearer {PAIRED_TOKEN}")

    def reply_bytes(self, status, data, content_type):
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def reply_range(self, data, content_type):
        total = len(data)
        wanted = re.match(r"bytes=(\d+)-(\d*)$", self.headers.get("Range", ""))
        if not wanted:
            self.send_response(200)
            first, last = 0, total - 1
        else:
            first = int(wanted.group(1))
            last = min(int(wanted.group(2)) if wanted.group(2) else total - 1, total - 1)
            if first >= total:
                self.send_response(416)
                self.send_header("Content-Range", f"bytes */{total}")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            self.send_response(206)
            self.send_header("Content-Range", f"bytes {first}-{last}/{total}")
        self.send_header("Accept-Ranges", "bytes")
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(last - first + 1))
        self.end_headers()
        self.wfile.write(data[first:last + 1])

    def reply(self, status, body):
        data = json.dumps(body).encode()
        path = urlparse(self.path).path
        if self.command == "GET" and (path.startswith("/artifacts") or path in ("/attention", "/background-jobs")):
            record({"method": "RESPONSE", "path": path, "status": status, "bytes": len(data), "at": time.time()})
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def in_outage(self):
        # An outage looks like a dead Host: the connection closes unanswered.
        if time.time() < outage_until:
            self.close_connection = True
            return True
        return False

    def do_GET(self):
        url = urlparse(self.path)
        query = {k: v[0] for k, v in parse_qs(url.query, keep_blank_values=True).items()}
        if self.in_outage():
            return
        record({"method": "GET", "path": url.path, "query": query,
                "authorization": self.headers.get("Authorization", ""),
                "last_event_id": self.headers.get("Last-Event-ID", ""), "client": self.headers.get("X-Clarp-Client", ""),
                "range": self.headers.get("Range", ""), "at": time.time()})
        if not self.authorized():
            return self.reply(401, {"error": "unauthorized"})
        failure = failures.get(url.path)
        if failure and failure[1] > 0:
            failure[1] -= 1
            return self.reply(failure[0], {"error": "Gateway Timeout"})
        if url.path.startswith("/terminal/"):
            return serve_terminal(self, unquote(url.path[len("/terminal/"):]))
        if url.path == "/server-info":
            # As the real Host and contract/schemas/server-info.json have it:
            # feature flags under capabilities.features.
            features = ["live_items", "tool_explanation_setting"] if live_features else []
            if viewport["on"]:
                features += ["events_live_change", "events_chat_previews"]
            features.append("html_form_events")
            if notification_events_offered:
                features.append("notification_events")
            features.append("decision_undo")
            if turn_summaries:
                features.append("log_turn_summary")
            if turn_reasons:
                features.append("turn_end_reason")
            if stop_receipt_text:
                features.append("stop_receipt_text")
            if spoken_when_asked:
                features.append("spoken_when_asked")
            if coordination["on"]:
                features.append("hidden_coordination")
            if transit["on"]:
                features.append("agent_backend_transit")
            if audience_returns:
                features.append("turn_audience_returns")
            if stall_feature:
                features.append("stalled_turn")
            if availability_feature:
                features.append("agent_availability")
            if message_search["on"]:
                features.append("message_search")
            if message_search["on"] and message_search["positions"]:
                features.append("search_positions")
            if queue_steer["on"]:
                features.append("queue_steer")
            if send_while_working["on"]:
                features.append("send_while_busy")
            if chat_view.get("grows"):
                features.append("conversation_view_grows")
            if chat_view.get("helper"):
                features.append("helper_conversation")
            if chat_view["on"]:
                features.append("chat_view")
            if chat_view["fork"]:
                features.append("conversation_fork")
            if roster_rows["fields"]:
                features.append("roster_fields")
            if roster_rows["row"]:
                features.append("agent_row")
            if lanes["on"]:
                features.append("lane_settings")
                if lanes_auto["on"]:
                    features.append("lane_auto_limits")
                if lanes_pressure["on"]:
                    features.append("turn_pressure_admission")
                if lanes_pressure["live"]:
                    features.append("lanes_live")
            info = {"name": host_name, "clarp_version": "9.9.9", "default_cwd": "/tmp", "server_id": server_id,
                    "capabilities": {"version": 1, "features": features}}
            if managed := os.environ.get("CLARP_TEST_MANAGED_ORG"):
                info.update(host_mode="managed", managed_org_name=managed)
                features.append("host_mode_managed")
            info["previous_server_ids"] = previous_server_ids
            info["contract"] = {"host": 999, "min_ios": 1, "features": {"backend_agy_acp": 165}}
            if artifact_summary["on"]:
                features.append("artifact_summary_v1")
                # contract.features names the contract a feature landed in;
                # these are test numbers, the real one is booked at landing.
                info["contract"]["features"]["artifact_summary_v1"] = 990
            if "message_search" in features:
                info["contract"]["features"]["message_search"] = 196
            if "search_positions" in features:
                info["contract"]["features"]["search_positions"] = 218
            if message_search.get("contract") is not None:
                info["contract"] = message_search["contract"]
            if module_manifest["feature"]:
                features.append("module_manifest")
            if module_manifest["contract"] is not None:
                info["contract"]["features"]["module_manifest"] = module_manifest["contract"]
            if module_manifest["modules"] is not None:
                info["modules"] = list(module_manifest["modules"])
            return self.reply(200, info)
        if url.path == "/agents/snapshot":
            if snapshot_delay[1] > 0:
                snapshot_delay[1] -= 1
                time.sleep(snapshot_delay[0])
            with state_lock:
                if coordination["on"]:
                    for agent in agents:
                        agent["coordination_visibility"] = coordination_effective(agent["session"])
                        agent["coordination_override"] = coordination["overrides"].get(agent["session"])
                snapshot = {"agents": agents, "personas": personas,
                            "tool_explanations": tool_explanation_settings,
                            "available_mcp_servers": [{"name": "github", "description": "GitHub"}]}
                return self.reply(200, snapshot)
        if url.path.startswith("/agents/") and roster_rows["row"] and url.path.count("/") == 2:
            # One agent's row, exactly as the snapshot has it.
            session = unquote(url.path[len("/agents/"):])
            with state_lock:
                row = next((a for a in agents if a["session"] == session), None)
                if row is None:
                    return self.reply(404, {"error": "agent_not_found", "message": f"No agent session: {session}"})
                return self.reply(200, copy.deepcopy(row))
        if url.path == "/teams":
            with state_lock:
                return self.reply(200, {"teams": teams})
        if url.path == "/task-plan":
            return self.reply(200, {"plan": {"title": "Ship it", "items": [{"title": "Probe"}]}})
        if url.path == "/agent-heartbeat/status":
            return self.reply(200, {"enabled": True, "interval_minutes": 30})
        if url.path == "/identity/prompt-history":
            page = [{"turn_id": f"p{i}", "text": f"prompt {i}"} for i in range(1, 31)]
            before = query.get("before")
            start = next((i + 1 for i, p in enumerate(page) if p["turn_id"] == before), 0)
            chunk = page[start:start + int(query.get("limit", "20"))]
            more = start + len(chunk) < len(page)
            return self.reply(200, {"prompts": chunk, "page": {"has_more": more, "next_before": chunk[-1]["turn_id"] if more else ""}})
        if url.path == "/diagnostics/health":
            return self.reply(200, {"status": "ok"})
        if url.path == "/transcription-capabilities":
            return self.reply(200, {"providers": ["whisper"]})
        if url.path == "/tts/providers":
            return self.reply(200, {"provider": "elevenlabs", "fallback": "none"})
        if url.path == "/intentions":
            return self.reply(200, {"items": [], "uncaptured_activity": [], "updated_at": 1})
        if url.path == "/dashboards":
            return self.reply(200, {"dir": "/tmp/dashboards", "dashboards": []})
        if url.path == "/voices":
            return self.reply(200, {"bio": "Warm and clear", "voices": [{"id": "v1", "label": "Warm", "taken_by": "Mike"}, {"id": "v2"}]})
        if url.path == "/orchestrator/settings":
            return self.reply(200, {"settings": {"enabled": False}, "recent_decisions": [
                {"final_action": "route", "target_session": "rachel", "confidence": 0.87}]})
        if url.path.startswith("/teams/") and url.path.endswith("/messages"):
            team = url.path.split("/")[2]
            return self.reply(200, {"messages": team_messages.get(team, [])})
        if url.path == "/send-settings" and send_while_working["on"]:
            return self.reply(200, {"while_busy": send_while_working["value"]})
        if url.path == "/turn-queue":
            with state_lock:
                session = query.get("session", "")
                paused = any(a["session"] == session and a.get("queue_paused") for a in agents)
                busy = any(a["session"] == session and a.get("busy") for a in agents)
                items = [dict(i) for i in turn_queue.get(session, [])]
                if queue_steer["on"]:
                    for item in items:
                        item.setdefault("kind", "waiting")
                        item.setdefault("steerable", busy and item["kind"] == "waiting")
                return self.reply(200, {"items": items, "paused": paused})
        if url.path == "/attention":
            return self.reply(200, {"items": attention})
        if url.path == "/background-jobs":
            with state_lock:
                return self.reply(200, {"jobs": jobs})
        if url.path.startswith("/background-jobs/"):
            # One job's detail (server/lib/background_jobs.py detail()).
            job_id = url.path[len("/background-jobs/"):]
            with state_lock:
                job = next((j for j in jobs if j.get("job_id") == job_id), None)
                text = job_logs.get(job_id)
            if job is None:
                return self.reply(404, {"error": "job not found"})
            log = ({"available": True, "reason": "", "text": text, "size": len(text), "truncated": False} if text is not None
                   else {"available": False, "reason": "no_log", "text": "", "size": 0, "truncated": False})
            timeline = [{"event_id": 1, "observed_at": job.get("started_at") or int(time.time() * 1000),
                         "status": "running", "note": "", "change": "status"}]
            if job.get("status") not in ("running", "queued"):
                timeline.append({"event_id": 2, "observed_at": int(time.time() * 1000), "status": job.get("status"),
                                 "note": "", "change": "status"})
            return self.reply(200, {"job": job, "handle": job_id, "is_process": True, "owner_session": job.get("session", ""),
                                    "owner_agent_id": job.get("agent_id", ""), "helper_session": "",
                                    "progress": {"text": job.get("progress_text", ""), "at": None},
                                    "timeline": timeline, "log": log})
        if url.path == "/artifacts" and gallery is not None and query.get("order") == "created":
            with state_lock:
                return self.reply(200, gallery_artifact_page(query))
        if url.path == "/artifacts":
            if artifacts_delay:
                time.sleep(artifacts_delay)
            representation = query.get("representation", "")
            if representation == "summary-v1":
                if not artifact_summary["on"] or artifact_summary.get("refuse"):
                    return self.reply(400, {"error": "unsupported artifact representation"})
                capable = render_spec_level(self.headers.get("X-Clarp-Client"))
                with state_lock:
                    rows = [render_view(summary_row(represent(a, "flat-v1")), capable, False) for a in listed_artifacts(int(query.get("limit", "100")))]
                    return self.reply(200, {"artifacts": rows})
            if representation not in ("", "flat-v1") or (representation and not flat_supported):
                return self.reply(400, {"error": "unsupported artifact representation"})
            capable = render_spec_level(self.headers.get("X-Clarp-Client"))
            with state_lock:
                rows = [render_view(represent(a, representation), capable, False) for a in listed_artifacts(int(query.get("limit", "100")))]
                return self.reply(200, {"artifacts": rows})
        if url.path.startswith("/artifacts/") and url.path.count("/") == 2:
            # One artifact: a Host with summary lists honours exactly
            # representation=flat-v1 (only the duplicate `payload` left out);
            # an older item route (or `item_ignores_flat`) ignores it and
            # answers in full, as does any other value.
            artifact_id = unquote(url.path.split("/")[2])
            flat_item = (query.get("representation") == "flat-v1" and artifact_summary["on"]
                         and not artifact_summary.get("item_ignores_flat"))
            if artifact_summary["item_delay"]:
                time.sleep(artifact_summary["item_delay"])
            with state_lock:
                found = next((a for a in artifacts if a.get("artifact_id") == artifact_id), None)
                if found is None:
                    return self.reply(404, {"error": "artifact not found"})
                item = copy.deepcopy(represent(stored(found), "flat-v1" if flat_item else ""))
                item = render_view(item, render_spec_level(self.headers.get("X-Clarp-Client")), True)
                if artifact_summary["corrupt"].get(artifact_id, 0) > 0:
                    artifact_summary["corrupt"][artifact_id] -= 1
                    item["content"] = item.get("content", "") + "<!-- altered -->"
            return self.reply(200, {"artifact": item})
        if url.path.startswith("/artifacts/") and url.path.endswith("/events"):
            artifact_id = url.path.split("/")[2]
            with state_lock:
                if not interactive_form(artifact_id):
                    return self.reply(400, {"error": "interactive form not found"})
                after = int(query.get("after", "0"))
                rows = [row for row in form_events.get(artifact_id, []) if row["seq"] > after]
                through = form_events[artifact_id][-1]["seq"] if form_events.get(artifact_id) else 0
            return self.reply(200, {"artifact_id": artifact_id, "events": rows, "next_seq": rows[-1]["seq"] if rows else after,
                                    "snapshot_seq": through, "has_more": False})
        if url.path.startswith("/artifacts/") and url.path.endswith("/events-config"):
            artifact_id = url.path.split("/")[2]
            with state_lock:
                form = interactive_form(artifact_id)
                if not form:
                    return self.reply(400, {"error": "interactive form not found"})
                return self.reply(200, {"artifact_id": artifact_id, "version": form.get("version"),
                                        "draft_key": form_event_config.get(artifact_id)})
        if url.path == "/message-tool-details":
            return self.reply(200, {"tools": [{"name": "Bash", "input": {"command": "ls"}}], "display_cells": []})
        if url.path == "/agent-model-options":
            return self.reply(200, model_options)
        if url.path == "/agent-transit":
            state = transit["states"].get(query.get("transit_id", ""))
            return self.reply(200, state) if state else self.reply(404, {"error": "unknown transit"})
        if url.path == "/static/avatars/rachel.png":
            return self.reply_bytes(200, AVATAR_PNG, "image/png")
        if url.path.startswith("/static/avatars/") and (AVATAR_DIR / url.path.rsplit("/", 1)[1]).is_file():
            return self.reply_bytes(200, (AVATAR_DIR / url.path.rsplit("/", 1)[1]).read_bytes(), "image/png")
        if url.path == "/fixtures/tone.pcm":
            import math
            import struct
            samples = [int(8000 * math.sin(i / 8)) for i in range(4800)]
            return self.reply_bytes(200, struct.pack("<%dh" % len(samples), *samples), "application/octet-stream")
        if url.path in ("/fixtures/clip.mp3", "/fixtures/clip.m4a"):
            name = url.path.rsplit("/", 1)[1]
            data = (pathlib.Path(__file__).parent / "fixtures" / name).read_bytes()
            return self.reply_bytes(200, data, "audio/mpeg" if name.endswith(".mp3") else "audio/mp4")
        if url.path.startswith("/clips/") and url.path.endswith("/complete.mp3"):
            if "/404/" in url.path:
                return self.reply(404, {"error": "clip expired"})
            return self.reply_bytes(200, b"ID3fixture-audio", "audio/mpeg")
        if url.path == "/clips/recoverable":
            events = [{"type": "audio", "clip_id": 50, "session": query.get("session"), "url": "/clips/50/complete.mp3",
                       "complete_url": "/clips/50/complete.mp3", "trace_id": "recovered"}] if query.get("session") == "mike" else []
            return self.reply(200, {"events": events})
        if url.path == "/media/pdf1":
            return self.reply_bytes(200, b"%PDF-1.4 fixture contract", "application/pdf")
        if url.path == "/media/csv1":
            return self.reply_bytes(200, b"region,q3\nNordics,150\n", "text/csv")
        if url.path in ("/media/all-hosts-primary-first", "/media/all-hosts-peer-first"):
            if server_id == "fake-host-2":
                return self.reply_bytes(200, solid_png(420, 240, (40, 120, 200, 255)), "image/png")
            return self.reply_bytes(200, solid_png(280, 240, (200, 80, 40, 255)), "image/png")
        if url.path in ("/media/img-chart", "/media/img-a", "/media/img-b", "/media/img-c"):
            colours = {"/media/img-chart": (200, 80, 40, 255), "/media/img-a": (40, 120, 200, 255),
                       "/media/img-b": (60, 180, 90, 255), "/media/img-c": (220, 190, 40, 255)}
            return self.reply_bytes(200, solid_png(400, 240, colours[url.path]), "image/png")
        if url.path.startswith("/media/screenshot-"):
            # A 4K screenshot (the frame-budget check's memory stage).
            global SCREENSHOT_PNG
            if SCREENSHOT_PNG is None:
                SCREENSHOT_PNG = solid_png(3840, 2160, (70, 90, 120, 255))
            return self.reply_bytes(200, SCREENSHOT_PNG, "image/png")
        if url.path == "/media/img-slow":
            # An image that takes its time: the message must not grow when it lands.
            time.sleep(1.5)
            return self.reply_bytes(200, solid_png(300, 300, (150, 60, 200, 255)), "image/png")
        if url.path == "/media/playback-moved":
            # Moved to another origin (this Host by another name): the app
            # must not follow it with its token.
            self.send_response(302)
            self.send_header("Location", f"http://localhost:{self.server.server_address[1]}/media/playback-stolen")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if url.path == "/media/playback-here":
            self.send_response(302)
            self.send_header("Location", "/media/playback-video")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if url.path == "/media/playback-audio":
            if not os.environ.get("CLARP_TEST_AUDIO"):
                return self.reply(404, {"error": "no playback audio fixture"})
            return self.reply_range(pathlib.Path(os.environ["CLARP_TEST_AUDIO"]).read_bytes(), "audio/mpeg")
        if url.path == "/media/playback-video":
            # The playback check's synthetic clip (check.sh makes it), served
            # in the parts a player asks for, as the Host serves media.
            return self.reply_range(pathlib.Path(os.environ["CLARP_TEST_VIDEO"]).read_bytes(), "video/mp4")
        if url.path == "/media/vid1":
            return self.reply_bytes(200, b"\x00\x00\x00\x18ftypmp42fixture-video", "video/mp4")
        if url.path == "/media/thumb-slow":
            # A poster that takes its time: the card must not grow when it lands.
            time.sleep(1.5)
            return self.reply_bytes(200, solid_png(320, 180, (40, 160, 90, 255)), "image/png")
        if url.path == "/media/aud1":
            data = (pathlib.Path(__file__).parent / "fixtures" / "clip.mp3").read_bytes()
            return self.reply_bytes(200, data, "audio/mpeg")
        if url.path == "/media/gone":
            return self.reply(404, {"error": "media expired"})
        if gallery is not None and url.path == "/media":
            with state_lock:
                return self.reply(200, gallery_media_page(query))
        if gallery is not None and any(a.get("url") == url.path for a in gallery["media"]):
            return self.reply_bytes(200, MEDIA_PNG, "image/png")
        if url.path == "/media/files/m1":
            return self.reply_bytes(200, MEDIA_PNG, "image/png")
        if url.path == "/media":
            return self.reply(200, {"assets": [
                {"asset_id": "m1", "mime_type": "image/png", "url": "/media/files/m1", "session": query.get("session")},
                {"asset_id": "doc1", "mime_type": "application/pdf", "url": "/media/files/doc1"}]})
        if url.path == "/agent-conversations":
            if rooms_gone:
                return self.reply(404, {"error": "not found"})
            return self.reply(200, {"conversations": [
                {"conversation_id": "pair:a1:a2", "title": "Rachel & Mike", "latest_revision": pair_revision},
                {"conversation_id": "team-standup", "title": "not a pair", "latest_revision": 9}]})
        if url.path == "/past-sessions":
            if query.get("cwd") == "/broken":
                return self.reply(500, {"error": "history unreadable"})
            if query.get("cwd") == "/slow":
                # Lets an earlier request's reply land first.
                time.sleep(0.5)
            sessions = [{"session_id": "old-1", "title": "Earlier work", "cwd": query.get("cwd", "")}]
            if query.get("scope") == "all":
                sessions.append({"session_id": "old-2", "title": "Other project", "cwd": "/elsewhere"})
            return self.reply(200, {"sessions": sessions})
        if url.path == "/launch-directories":
            q = query.get("q", "")
            if q == "slow":
                time.sleep(0.4)
            return self.reply(200, {"home": "/home/fake", "matches": [
                {"path": f"/home/fake/{q or 'src'}", "label": q or "src"}]})
        if url.path == "/dirs":
            return self.reply(200, {"matches": [query.get("path", "") + "/one", query.get("path", "") + "/two"]})
        if url.path == "/favorite-paths":
            return self.reply(200, {"paths": ["/home/fake/src", "/home/fake/notes"][: int(query.get("limit", "5"))]})
        if url.path == "/log":
            session = query.get("session", "")
            if query.get("before") and older_delay:
                time.sleep(older_delay)
            with state_lock:
                rows = turns.get(session, [])
                echo = hidden_after = None
                mode = query.get("coordination")
                if coordination["on"] and mode:
                    read = query.get("coordination_read")
                    current = "show" if mode == "show" else coordination_effective(session)
                    if read and read != current:
                        return self.reply(200, {"conversation_id": "", "turns": [], "latest_revision": 0, "has_more": False,
                                                "replace_required": True, "coordination": {"hidden": current == "hide", "source": "global", "visibility": current}})
                    rows, echo, hidden_after = coordination_rows(session, rows, mode)
                after = int(query.get("after_revision", "-1"))
                chosen = [t for t in rows if t["revision"] > after] if after >= 0 else rows
                latest = max([t["revision"] for t in rows] or [0])
                cid = next((a["conversation_id"] for a in agents if a["session"] == session), "")
                # Pages of `limit` rows, newest first; `before` is the oldest
                # row the client holds.
                more = False
                if after < 0:
                    before = query.get("before")
                    if before:
                        end = next((i for i, t in enumerate(rows) if t["id"] == before), len(rows))
                        chosen = rows[:end]
                    limit = int(query.get("limit", "0") or 0)
                    if limit and len(chosen) > limit:
                        chosen, more = chosen[-limit:], True
                elif page_deltas:
                    # A backlog of newer rows beyond the limit: the oldest
                    # first, and more (as the Host pages a delta).
                    limit = int(query.get("limit", "0") or 0)
                    if limit and len(chosen) > limit:
                        chosen, more = chosen[:limit], True
            answer = {"conversation_id": cid, "turns": chosen, "latest_revision": latest, "has_more": more, "missing": False}
            if echo is not None:
                answer["coordination"] = echo
                if hidden_after and not query.get("before"):
                    answer["hidden_after"] = hidden_after
            return self.reply(200, answer)
        if url.path == "/search":
            if not message_search["on"]:
                return self.reply(404, {"error": "not found"})
            return self.reply(*search_answer(query))
        if url.path == "/live":
            session = query.get("session", "")
            with state_lock:
                if not any(a["session"] == session for a in agents):
                    return self.reply(404, {"error": "unknown session"})
                return self.reply(200, live_snapshot(session))
        if url.path == "/tool-explanations/settings":
            return self.reply(200, tool_explanation_settings)
        if url.path == "/notification-settings":
            with state_lock:
                return self.reply(200, notification_settings)
        if url.path == "/coordination-settings":
            return self.reply(200, {"coordination_visibility": coordination["visibility"]})
        if url.path == "/lane-settings":
            if not lanes["on"]:
                return self.reply(404, {"error": "not found"})
            record({"method": "GET", "path": url.path})
            return self.reply(200, lane_settings_answer())
        if url.path == "/events":
            inbox = queue.Queue()
            # `live=` (blank) asks for status ops only; no parameter, none.
            params = parse_qs(url.query, keep_blank_values=True)
            live = params.get("live", [None])[0]
            visible = params.get("visible", [None])[0]
            stream_id = None
            # Subscribed before the 200 goes out: a client counts itself
            # connected once it has the headers, and an event broadcast then
            # must already reach this inbox (it is not kept for later).
            with state_lock:
                global stream_counter
                subscribers.append(inbox)
                live_filters[id(inbox)] = None if live is None else {n for n in live.split(",") if n}
                if viewport["on"] and params.get("live_change", [""])[0] == "1":
                    stream_counter += 1
                    stream_id = f"stream-{stream_counter}"
                    viewport_streams[stream_id] = inbox
                    if params.get("chat_previews", [""])[0] == "1" and visible is not None:
                        shown = {n for n in visible.split(",") if n}
                        live_filters[id(inbox)] = (live_filters[id(inbox)] or set()) & shown
                        viewport_full[id(inbox)] = set(live_filters[id(inbox)])
                    opening = [
                        f"data: {json.dumps({'type': 'stream', 'stream_id': stream_id})}\n\n".encode(),
                        # The replay (none kept here) ends with the plain nudge.
                        f"data: {json.dumps({'type': 'agent-roster'})}\n\n".encode(),
                    ]
                    if viewport["hold"]:
                        viewport_held.append((inbox, opening))
                    else:
                        for chunk in opening:
                            inbox.put(chunk)
            try:
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Cache-Control", "no-cache")
                self.end_headers()
                self.wfile.write(b": connected\n\n")
                self.wfile.flush()
                while True:
                    try:
                        chunk = inbox.get(timeout=5)
                    except queue.Empty:
                        chunk = b": ping\n\n"
                    if chunk is CLOSE:
                        self.close_connection = True
                        return
                    self.wfile.write(chunk)
                    self.wfile.flush()
            except (BrokenPipeError, ConnectionResetError):
                pass
            finally:
                with state_lock:
                    subscribers.remove(inbox)
                    live_filters.pop(id(inbox), None)
                    viewport_full.pop(id(inbox), None)
                    if stream_id is not None:
                        viewport_streams.pop(stream_id, None)
            return
        return self.reply(404, {"error": "not found"})

    def render_spec_submit(self, artifact, body):
        """POST /artifacts/<id>/submit for a render_spec (render_spec.admit,
        in its order): the client first, a repeat's receipt, then the form's
        state, version, intent and required answers."""
        def refuse(status, code, path=""):
            return self.reply(status, {"error": {"code": code, "path": path, "message": RENDER_SPEC_REASONS.get(code, code)}})
        payload = artifact.get("render_payload") or RENDER_SPEC_PAYLOAD
        if render_spec_level(self.headers.get("X-Clarp-Client")) < payload["catalog_version"]:
            return refuse(403, "client_contract")
        artifact_id = artifact["artifact_id"]
        answers = body.get("answers") or {}
        with state_lock:
            held = render_spec_submissions.get(artifact_id)
            if held is not None:
                if held["submission_id"] == body.get("submission_id") and held["answers"] == answers:
                    return self.reply(200, {"submission_id": held["submission_id"], "artifact_id": artifact_id,
                                            "version": held["version"], "accepted": True, "delivery_status": held["delivery_status"]})
                return refuse(409, "already_answered")
            if artifact.get("status") not in ("ready", "active"):
                return refuse(409, "not_open")
            if body.get("version") != payload["version"]:
                return refuse(409, "version_mismatch", "/version")
            # A button form has no submit: every button sends intent "button".
            if answers.get("intent") != (payload["submit"]["intent"] if "submit" in payload else "button"):
                return refuse(400, "intent_mismatch", "/answers/intent")
            state = answers.get("state") or {}
            action = payload["answer_schema"]["properties"].get("action", {})
            if "submit" not in payload and state.get("action") not in action.get("enum", []):
                return refuse(400, "state_value", "/answers/state/action")
            for key in payload["answer_schema"].get("required", []):
                if key not in state:
                    return refuse(400, "missing_key", "/answers/state/" + key)
            now_ms = int(time.time() * 1000)
            render_spec_submissions[artifact_id] = {
                "submission_id": body.get("submission_id"), "version": body.get("version"), "answers": answers,
                "accepted_at": now_ms, "delivery_status": "pending"}
            artifact["status"] = "completed"
            artifact["updated_at"] = max(now_ms, int(artifact.get("updated_at") or 0) + 1)
        announce([artifact_id], artifact.get("session", ""))
        return self.reply(200, {"submission_id": body.get("submission_id"), "artifact_id": artifact_id,
                                "version": body.get("version"), "accepted": True, "delivery_status": "pending"})

    def do_POST(self):
        global outage_until
        url = urlparse(self.path)
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length)
        if url.path == "/transcribe":
            # Raw WAV; the id travels in a header and comes back.
            if self.in_outage():
                return
            record({"method": "POST", "path": url.path, "body": {
                "size": len(raw), "content_type": self.headers.get("Content-Type", ""),
                "transcription_id": self.headers.get("X-Transcription-ID", ""),
                "hands_free": self.headers.get("X-Hands-Free", ""), "riff": raw[:4].decode("latin1")}})
            return self.reply(200, {"text": "  dictated words  ", "trace_id": "trace-dictation",
                                    "transcription_id": self.headers.get("X-Transcription-ID", ""), "hands_free": False})
        if url.path == "/upload":
            # Raw file bytes; metadata travels in headers.
            if self.in_outage():
                return
            name = unquote(self.headers.get("X-File-Name", "file"))
            record({"method": "POST", "path": url.path, "body": {
                "name": name, "size": len(raw),
                "content_type": self.headers.get("Content-Type", ""),
                "session": self.headers.get("X-Session", ""),
                "upload_id": self.headers.get("X-Upload-ID", "")}})
            if name.startswith("fail"):
                return self.reply(500, {"error": "upload refused"})
            return self.reply(200, {"path": f"/srv/uploads/{name}", "name": name})
        body = json.loads(raw or b"{}")
        if url.path.startswith("/events/") and url.path.endswith("/live"):
            # POST /events/{stream_id}/live: both whole sets; the change takes
            # effect at the live-changed event sent on that stream.
            if self.in_outage():
                return
            stream_id = unquote(url.path[len("/events/"):-len("/live")])
            record({"method": "POST", "path": "/events/{id}/live", "stream_id": stream_id, "body": body})
            with state_lock:
                inbox = viewport_streams.get(stream_id)
                if inbox is None or viewport["refuse"]:
                    return self.reply(404, {"error": "no such stream"})
                followed, shown = list(body.get("live", [])), list(body.get("visible", []))
                full = set(followed) & set(shown)
                live_filters[id(inbox)] = full
                viewport_full[id(inbox)] = set(full)
                inbox.put(f"data: {json.dumps({'type': 'live-changed', 'live': followed, 'visible': shown})}\n\n".encode())
            return self.reply(200, {"live": followed, "visible": shown})
        if url.path == "/__control/viewport":
            # Test control: the two stream features (read from /server-info on
            # connecting), and whether POST /events/{id}/live is refused.
            # `hold` keeps each new stream's opening (its `stream` event and
            # nudge) until a call without it sends them.
            viewport["on"] = bool(body.get("on", True))
            viewport["refuse"] = bool(body.get("refuse", False))
            viewport["hold"] = bool(body.get("hold", False))
            if not viewport["hold"]:
                with state_lock:
                    for inbox, opening in viewport_held:
                        if inbox in subscribers:
                            for chunk in opening:
                                inbox.put(chunk)
                    viewport_held.clear()
            return self.reply(200, {"ok": True})
        if url.path == "/__control/preview":
            # Test control: a background chat's coalesced preview, unnumbered,
            # to every stream; the row takes the same fields.
            session, fields = body["session"], body.get("fields", {})
            with state_lock:
                agent = next((a for a in agents if a["session"] == session), {})
                agent.update(fields)
                payload = {"type": "agent-roster", "kind": "preview", "session": session,
                           "agent_id": agent.get("agent_id", ""), "fields": fields}
                for subscriber in list(subscribers):
                    subscriber.put(f"data: {json.dumps(payload)}\n\n".encode())
            return self.reply(200, {"ok": True})
        if url.path == "/__control/render-spec-clients":
            # Test control: the Host's per-client render_spec minimums.
            global render_spec_min, render_spec_v2_min
            render_spec_min = dict(body.get("minimums", {}))
            render_spec_v2_min = dict(body.get("v2_minimums", {}))
            return self.reply(200, {"ok": True})
        if url.path == "/__control/render-spec-reset":
            # Test control: forget the accepted answers and reopen the forms.
            reopen_render_specs()
            return self.reply(200, {"ok": True})
        if url.path == "/__control/artifact-summary":
            # Test control: the summary-v1 list and its markers (see
            # `artifact_summary`); the keys given replace the current ones.
            with state_lock:
                artifact_summary.update(body)
            return self.reply(200, {"ok": True})
        if url.path == "/__control/terminal":
            # Test control: how the next terminals are refused ({} opens them).
            terminal_refusal.clear()
            terminal_refusal.update(body)
            return self.reply(200, {"ok": True})
        if url.path == "/__control/server-id":
            # Test control: this Host answers as another instance.
            global server_id
            server_id = body["server_id"]
            previous_server_ids[:] = body.get("previous_server_ids", [])
            return self.reply(200, {"ok": True})
        if url.path == "/__control/fail":
            # Test control: the next `count` GETs to `path` answer `status`.
            failures[body["path"]] = [int(body.get("status", 504)), int(body.get("count", 1)), body.get("response")]
            return self.reply(200, {"ok": True})
        if url.path == "/__control/form-events":
            # Test control: the next `lose_receipts` accepted event batches
            # are stored but answered 503, as if the reply never arrived.
            global form_event_lost_receipts
            form_event_lost_receipts = int(body.get("lose_receipts", 0))
            return self.reply(200, {"ok": True})
        if url.path == "/__control/outage":
            # Test control, outside the protocol: drop every stream and refuse
            # requests for `seconds`.
            outage_until = time.time() + float(body.get("seconds", 1))
            with state_lock:
                for subscriber in list(subscribers):
                    subscriber.put(CLOSE)
            return self.reply(200, {"ok": True})
        global create_mode, next_create_response, pending_agents, stop_response
        if url.path == "/__control/stop":
            # Test control: what every following POST /stop answers.
            stop_response = body.get("respond", {"ok": True})
            return self.reply(200, {"ok": True})
        if url.path == "/__control/create":
            create_mode = body.get("mode", create_mode)
            next_create_response = body.get("respond")
            return self.reply(200, {"ok": True})
        if url.path == "/__control/catalog":
            # Test control: the model catalog /agent-model-options answers.
            global model_options
            model_options = body
            return self.reply(200, {"ok": True})
        if url.path == "/__control/personas":
            # Test control: the personas the snapshot lists, then a roster event.
            global personas
            with state_lock:
                personas = body.get("personas", [])
            broadcast({"type": "agent-roster", "session": "", "kind": "updated"})
            return self.reply(200, {"ok": True})
        if url.path == "/__control/add-agent":
            # Test control: one more idle agent in the roster, announced.
            session = body["session"]
            row = {"agent_id": session + "-id", "session": session, "persona": body.get("persona", session),
                   "backend": "claude", "latest_state": "idle", "alive": True, "last_activity": 500,
                   "conversation_id": "c-" + session, "head_revision": 0}
            with state_lock:
                turns.setdefault(session, [])
                agents.append(row)
            # "announce": false adds it silently, as a Host whose event the
            # desktop missed: only a snapshot finds it.
            if body.get("announce", True):
                broadcast({"type": "agent-roster", "session": session, "kind": "created"})
            return self.reply(200, {"ok": True})
        if url.path == "/__control/fill":
            # Test control: replace a chat's history with `count` rows, under
            # `conversation_id` (default: unchanged), and announce it.
            session, count = body["session"], int(body["count"])
            global revision
            with state_lock:
                rows = []
                for i in range(count):
                    revision += 1
                    rows.append({"id": f"{session}-{i}", "role": "user" if i % 2 == 0 else "assistant",
                                 "text": f"{body.get('prefix', 'Row')} {i}", "revision": revision,
                                 "timestamp": "2026-09-15T08:00:00Z"})
                turns[session] = rows
                for agent in agents:
                    if agent["session"] == session:
                        agent["head_revision"] = revision
                        if body.get("conversation_id"):
                            agent["conversation_id"] = body["conversation_id"]
            broadcast({"type": "transcript-updated", "session": session})
            return self.reply(200, {"ok": True})
        if url.path == "/__control/turns":
            # Test control: replace a chat's history with `turns` as given
            # (tool calls, activity rows), and announce it.
            session = body["session"]
            with state_lock:
                rows = []
                for turn in body["turns"]:
                    revision += 1
                    rows.append({"revision": revision, "timestamp": "2026-09-29T10:00:00Z", **turn})
                turns[session] = rows
                for agent in agents:
                    if agent["session"] == session:
                        agent["head_revision"] = revision
            broadcast({"type": "transcript-updated", "session": session})
            return self.reply(200, {"ok": True})
        if url.path == "/__control/rich":
            # Test control: replace a chat's history with `count` rows of
            # varied height (wrapped prose, code, tables, lists, tool calls,
            # user bubbles), deterministic by index, and announce it.
            # `stamp_step`: seconds between rows' stamps (default all alike),
            # so artifacts made at a time land on a row of their own.
            session, count = body["session"], int(body["count"])
            step = float(body.get("stamp_step", 0))
            with state_lock:
                rows = []
                for i in range(count):
                    revision += 1
                    stamp = iso_at(1_789_459_200_000 + int(i * step * 1000)) if step else "2026-09-15T08:00:00Z"
                    rows.append({"id": f"{session}-{i}", "revision": revision,
                                 "timestamp": stamp, **rich_turn(i)})
                turns[session] = rows
                for agent in agents:
                    if agent["session"] == session:
                        agent["head_revision"] = revision
            broadcast({"type": "transcript-updated", "session": session})
            return self.reply(200, {"ok": True})
        if url.path == "/__control/snapshot-delay":
            # Test control: the next `count` snapshots answer after `seconds`.
            snapshot_delay[:] = [float(body.get("seconds", 0)), int(body.get("count", 1))]
            return self.reply(200, {"ok": True})
        if url.path == "/__control/page-deltas":
            # Test control: deltas page their backlog by `limit`.
            global page_deltas
            page_deltas = bool(body.get("on", True))
            return self.reply(200, {"ok": True})
        if url.path == "/__control/older-delay":
            # Test control: older pages arrive after `seconds`.
            global older_delay
            older_delay = float(body.get("seconds", 0))
            return self.reply(200, {"ok": True})
        if url.path == "/__control/artifacts-delay":
            # Test control: each GET /artifacts answers after `seconds`.
            global artifacts_delay
            artifacts_delay = float(body.get("seconds", 0))
            return self.reply(200, {"ok": True})
        if url.path == "/__control/delivery":
            # Test control (F4): the Host's projection of a user send's
            # delivery state changes without a new revision; clients only get
            # the delivery-updated hint and re-read /log.
            session, cid = body["session"], body["client_msg_id"]
            with state_lock:
                for turn in turns.get(session, []):
                    if turn["id"] == "u-" + cid:
                        turn["delivery"] = {"state": body["state"], "rev": 1, "seq": 1,
                                            "for": {"client_msg_id": cid, "trace_id": ""}}
            agent_id = next((a["agent_id"] for a in agents if a["session"] == session), "")
            broadcast({"type": "delivery-updated", "agent_id": agent_id, "session": session,
                       "message_id": "u-" + cid})
            return self.reply(200, {"ok": True})
        if url.path == "/__control/send-delay":
            # Test control: each /send is filed and answered after `seconds`.
            global send_delay
            send_delay = float(body.get("seconds", 0))
            return self.reply(200, {"ok": True})
        if url.path == "/__control/upsert":
            # Test control: update turns by id (a streaming reply growing) or
            # append them, each with a new revision, and announce it.
            put_rows(body["session"], body["turns"])
            return self.reply(200, {"ok": True})
        if url.path == "/__control/publish-pending":
            with state_lock:
                agents.extend(pending_agents)
                pending_agents = []
            return self.reply(200, {"ok": True})
        if url.path == "/__control/roster-rows":
            # Test control: the roster_fields and agent_row features (read
            # at the next /server-info).
            roster_rows["fields"] = bool(body.get("fields", True))
            roster_rows["row"] = bool(body.get("row", True))
            return self.reply(200, {"ok": True})
        if url.path == "/__control/roster-event":
            # Test control: one agent's change ({session, kind, set, parent:
            # {session, set}}), then its agent-roster event as the Host sends it.
            roster_event(body)
            return self.reply(200, {"ok": True})
        if url.path == "/__control/roster-burst":
            # Test control: a busy stretch, `count` events `interval_ms` apart
            # (roster_burst_event says which), sent from a thread.
            count, interval = int(body.get("count", 60)), float(body.get("interval_ms", 100)) / 1000
            tag = str(body.get("tag", "burst"))
            def burst():
                for i in range(count):
                    roster_event(roster_burst_event(i, tag))
                    time.sleep(interval)
            threading.Thread(target=burst, daemon=True).start()
            return self.reply(200, {"ok": True})
        if url.path == "/__control/agent":
            # Test control: change an agent's fields, then announce it.
            with state_lock:
                for agent in agents:
                    if agent["session"] == body.get("session"):
                        agent.update(body.get("set", {}))
            broadcast({"type": "agent-roster", "session": body.get("session"), "kind": "updated"})
            return self.reply(200, {"ok": True})
        if url.path == "/__control/rooms-gone":
            global rooms_gone
            rooms_gone = bool(body.get("gone", True))
            return self.reply(200, {"ok": True})
        if url.path == "/__control/pair-message":
            # Test control: the pair room gains a message.
            global pair_revision
            with state_lock:
                pair_revision += 1
                turns["pair:a1:a2"].append({"id": f"p{pair_revision}", "role": "assistant", "text": body.get("text", "more"),
                                            "revision": pair_revision, "timestamp": "2026-09-29T09:31:00Z"})
            broadcast({"type": "transcript-updated", "session": "rachel"})
            return self.reply(200, {"ok": True})
        if url.path == "/__control/stall-feature":
            # Test control: the stalled_turn feature on or off (the client
            # reads it from /server-info when it connects).
            global stall_feature
            stall_feature = bool(body.get("on", True))
            return self.reply(200, {"ok": True})
        if url.path == "/__control/availability-feature":
            # Test control: the agent_availability feature on or off (the
            # client reads it from /server-info when it connects).
            global availability_feature
            availability_feature = bool(body.get("on", True))
            return self.reply(200, {"ok": True})
        if url.path == "/__control/modules":
            # Test control: module_manifest feature + top-level modules array
            # served by /server-info on connecting.
            if "feature" in body:
                module_manifest["feature"] = bool(body["feature"])
            if "contract" in body:
                module_manifest["contract"] = body["contract"]
            if "modules" in body:
                module_manifest["modules"] = list(body["modules"]) if body["modules"] is not None else None
            return self.reply(200, {"ok": True})
        if url.path == "/__control/live":
            # Test control: the live_items feature on or off (the client
            # reads it from /server-info when it connects).
            global live_features
            live_features = bool(body.get("on", True))
            return self.reply(200, {"ok": True})
        if url.path == "/__control/chat-view":
            # Test control: the chat_view and conversation_fork features (read
            # from /server-info on connecting), and whether writes are refused.
            for key in ("on", "fork", "refuse", "grows", "helper"):
                if key in body:
                    chat_view[key] = bool(body[key])
            return self.reply(200, {"ok": True})
        if url.path == "/agent-chat-view":
            record({"method": "POST", "path": url.path, "body": body})
            session, value = body.get("session", ""), body.get("chat_view")
            if chat_view["refuse"]:
                return self.reply(403, {"error": "agents_may_not"})
            if value not in ("conversation", "session"):
                return self.reply(400, {"error": "chat_view must be conversation or session"})
            with state_lock:
                for agent in agents:
                    if agent["session"] == session:
                        agent["chat_view"] = value
            broadcast({"type": "agent-roster", "kind": "chat_view", "session": session, "chat_view": value})
            return self.reply(200, {"ok": True, "session": session, "chat_view": value})
        if url.path == "/__control/lane-settings":
            # Test control: the lane_settings feature on or off (read from
            # /server-info on connecting), and what the lanes hold now.
            # "auto" turns lane_auto_limits on or off, "free" sets what the
            # machine has free (values may be null), "auto_settings" its settings.
            lanes["on"] = bool(body.get("on", lanes["on"]))
            lanes_auto["on"] = bool(body.get("auto", lanes_auto["on"]))
            if "free" in body:
                lanes_auto["free"].update(body["free"])
            if "auto_settings" in body:
                lanes_auto["settings"].update(body["auto_settings"])
            if "held" in body:
                lanes["held"] = body["held"]
            if "settings" in body:
                lanes["settings"].update(body["settings"])
            # "pressure" turns turn_pressure_admission on or off, "pressure_status"
            # sets what loads the machine (top-level keys of the answer).
            lanes_pressure["on"] = bool(body.get("pressure", lanes_pressure["on"]))
            lanes_pressure["live"] = bool(body.get("live", lanes_pressure["live"]))
            if "pressure_status" in body:
                lanes_pressure["status"].update(body["pressure_status"])
            return self.reply(200, {"ok": True})
        if url.path == "/lane-settings":
            if not lanes["on"]:
                return self.reply(404, {"error": "not found"})
            record({"method": "POST", "path": url.path, "body": body})
            status, answer = lane_settings_change(body)
            return self.reply(status, answer)
        if url.path == "/__control/coordination":
            # Test control: the hidden_coordination feature on or off (read
            # from /server-info on connecting).
            coordination["on"] = bool(body.get("on", True))
            return self.reply(200, {"ok": True})
        if url.path == "/coordination-settings":
            record({"method": "POST", "path": url.path, "body": body})
            coordination["visibility"] = body.get("coordination_visibility", "hide")
            broadcast({"type": "agent-roster", "kind": "coordination-changed"})
            return self.reply(200, {"coordination_visibility": coordination["visibility"]})
        if url.path == "/__control/transit":
            # Test control: the agent_backend_transit feature on or off (read
            # from /server-info on connecting), the next start's answer, the
            # next move's failure.
            transit["on"] = bool(body.get("on", transit["on"]))
            transit["respond"] = body.get("respond")
            transit["fail"] = body.get("fail")
            return self.reply(200, {"ok": True})
        if url.path == "/__control/audience-flip":
            # Test control: the turn_audience_returns feature on or off (read
            # from /server-info on connecting), or step `step` of the
            # sequence for turn `turn_id` (audience_step). Step 3 turns the
            # turn back to agents: refused without the feature.
            global audience_returns
            if "on" in body:
                audience_returns = bool(body["on"])
            if "step" in body:
                step = int(body["step"])
                if step == 3 and not audience_returns:
                    return self.reply(409, {"error": "turn_audience_returns is off"})
                audience_step(body.get("session", "rachel"), body["turn_id"], step)
            return self.reply(200, {"ok": True, "on": audience_returns})
        if url.path == "/agent-transit":
            record({"method": "POST", "path": url.path, "body": body})
            if transit["respond"]:
                answer, transit["respond"] = transit["respond"], None
                return self.reply(int(answer.get("status", 409)), answer.get("body", {}))
            request_id = body.get("request_id", "")
            if request_id in transit["by_request"]:
                return self.reply(202, {"transit_id": transit["by_request"][request_id]})
            transit["count"] += 1
            transit_id = f"t-{transit['count']}"
            transit["by_request"][request_id] = transit_id
            fail, transit["fail"] = transit["fail"], None
            threading.Thread(target=run_transit, daemon=True,
                             args=(transit_id, body.get("session", ""), body.get("backend", ""), body.get("model", ""), fail)).start()
            return self.reply(202, {"transit_id": transit_id})
        if url.path == "/agent-coordination":
            record({"method": "POST", "path": url.path, "body": body})
            session, visibility = body.get("session", ""), body.get("visibility", "default")
            if visibility == "default":
                coordination["overrides"].pop(session, None)
            else:
                coordination["overrides"][session] = visibility
            broadcast({"type": "agent-roster", "kind": "coordination-changed"})
            return self.reply(200, {"ok": True, "session": session, "coordination_visibility": coordination_effective(session),
                                    "coordination_override": coordination["overrides"].get(session)})
        if url.path == "/__control/spoken-when-asked":
            # Test control: the spoken_when_asked feature on or off (read from
            # /server-info on connecting).
            global spoken_when_asked
            spoken_when_asked = bool(body.get("on", True))
            return self.reply(200, {"ok": True})
        if url.path == "/__control/queue-steer":
            queue_steer["on"] = bool(body.get("on", True))
            return self.reply(200, {"ok": True})
        if url.path == "/__control/turn-queue":
            # Test control: a chat's waiting messages, as GET /turn-queue lists them.
            with state_lock:
                session = body.get("session", "")
                turn_queue[session] = [dict(i) for i in body.get("items", [])]
            if body.get("announce", True):
                broadcast({"type": "queue-updated", "session": session, "queue_depth": len(turn_queue[session])})
            return self.reply(200, {"ok": True})
        if url.path == "/__control/send-while-working":
            send_while_working["on"] = bool(body.get("on", True))
            send_while_working["fallback"] = body.get("fallback")
            return self.reply(200, {"ok": True})
        if url.path == "/__control/message-search":
            # Test control: message search on or off, partial, and a page cap
            # (read from /server-info on connecting).
            message_search.update({"on": bool(body.get("on", True)), "partial": bool(body.get("partial", False)),
                                   "page": int(body.get("page", 0)), "positions": bool(body.get("positions", False)),
                                   "contract": body.get("contract"), "unsolicited_positions": body.get("unsolicited_positions", False)})
            return self.reply(200, {"ok": True})
        if url.path == "/__control/stop-text":
            # Test control: the stop_receipt_text feature on or off (read from
            # /server-info on connecting).
            global stop_receipt_text
            stop_receipt_text = bool(body.get("on", True))
            return self.reply(200, {"ok": True})
        if url.path == "/__control/turn-reason":
            # Test control: the turn_end_reason feature on or off (read from
            # /server-info on connecting). Rows carry turn.reason as their
            # fixtures give it.
            global turn_reasons
            turn_reasons = bool(body.get("on", True))
            return self.reply(200, {"ok": True})
        if url.path == "/__control/turn-summary":
            # Test control: the log_turn_summary feature on or off (read from
            # /server-info on connecting). Rows carry trace_id, phase and turn
            # as their fixtures give them (docs/live-items.md §9).
            global turn_summaries
            turn_summaries = bool(body.get("on", True))
            return self.reply(200, {"ok": True})
        if url.path == "/__control/live-replay":
            # Test control: replay a recorded stream (contract/live/NAME.json)
            # for `session` up to step `through` (exclusive; all by default),
            # from where the last replay of it stopped. Events whose lseq is
            # in `skip` are not sent (a gap the client must notice).
            # The recording's times move by one offset so its turn starts
            # now, after the chat's rows, as on a real Host (the client
            # places the turn by its start among the rows' times).
            session, name = body.get("session", "rachel"), body["fixture"]
            steps = json.loads((LIVE_FIXTURES / f"{name}.json").read_text())["steps"]
            fixture, start, shift = live_cursor.get(session, (name, 0, 0))
            if fixture != name or body.get("restart"):
                start = 0
                with state_lock:
                    live_truth.pop(session, None)
            if start == 0:
                first = min((s.get("event", s.get("snapshot", {})).get("server_now_ms") or 0 for s in steps), default=0)
                shift = int(time.time() * 1000) - first if first else 0
            through = min(int(body.get("through", len(steps))), len(steps))
            for step in steps[start:through]:
                live_step(session, shifted(step, shift), set(body.get("skip", [])))
                if body.get("delay_ms"):
                    time.sleep(body["delay_ms"] / 1000)
            live_cursor[session] = (name, max(start, through), shift)
            return self.reply(200, {"ok": True, "next": max(start, through), "steps": len(steps)})
        if url.path == "/__control/live-load":
            # Test control: a turn the real Host recorded (tests/fixtures/NAME,
            # settled before the chat opens): GET /live answers its snapshot
            # and /log holds its rows as the Host sends them, each tool row
            # with tools[].id equal to the item's tool.call_id.
            # With `part` ("next", "done"), what the fixture records for later:
            # rows join /log first (the Host writes a tool's row when it
            # starts), then its live event goes out.
            # With `hold`, /log first holds only the prompt and the answer's
            # live row (kind "live", as while the turn runs); `part: "held"`
            # then lands the rest: the answer finalized in place, the tool
            # rows appended after whatever came since.
            session = body["session"]
            recorded = json.loads((pathlib.Path(__file__).parent / "fixtures" / body["fixture"]).read_text())
            part = body.get("part")
            if part == "held":
                with state_lock:
                    rows = turns.setdefault(session, [])
                    for turn in recorded["log"]["turns"]:
                        revision += 1
                        existing = next((t for t in rows if t["id"] == turn["id"]), None)
                        if existing is None:
                            rows.append({**turn, "revision": revision})
                        else:
                            existing.update({**turn, "revision": revision})
                    for agent in agents:
                        if agent["session"] == session:
                            agent["head_revision"] = revision
                broadcast({"type": "transcript-updated", "session": session})
                return self.reply(200, {"ok": True})
            if part:
                later = recorded["next"]
                with state_lock:
                    rows = turns.setdefault(session, [])
                    for turn in later.get("rows", []) if part == "next" else []:
                        revision += 1
                        rows.append({**turn, "revision": revision})
                    for agent in agents:
                        if agent["session"] == session:
                            agent["head_revision"] = revision
                    event = {**later["event" if part == "next" else part], "lseq": live_view(session).lseq + 1}
                broadcast({"type": "transcript-updated", "session": session})
                live_step(session, {"event": event})
                return self.reply(200, {"ok": True})
            with state_lock:
                view = live_truth[session] = LiveView()
                view.apply_snapshot(recorded["live"])
                rows = turns.setdefault(session, [])
                for turn in recorded["log"]["turns"]:
                    if body.get("hold") and turn["role"] != "user":
                        if not turn["id"].startswith("live-"):
                            continue
                        # Still running: no summary yet.
                        turn = {k: v for k, v in turn.items() if k != "turn"} | {"kind": "live"}
                    revision += 1
                    rows.append({**turn, "revision": revision})
                agent = next((a for a in agents if a["session"] == session), None)
                if agent is None:
                    agent = {"agent_id": body.get("agent_id", recorded["live"]["agent_id"]), "session": session, "persona": session.title(), "backend": "claude",
                             "latest_state": "idle", "alive": True, "last_activity": 4000,
                             "conversation_id": recorded["log"]["conversation_id"]}
                    agents.append(agent)
                agent["head_revision"] = revision
            broadcast({"type": "agent-roster", "session": session, "kind": "created"})
            return self.reply(200, {"ok": True})
        if url.path == "/__control/live-event":
            # Test control: one `live` event as given (its lseq follows the
            # session's truth unless set), sent and applied.
            session = body.get("session", "rachel")
            event = dict(body["event"])
            # The agent's own turn beside a fork's: what GET /live says next.
            for op in event.get("ops") or []:
                if op.get("op") == "main_turn":
                    main_turns[session] = op.get("main_turn")
            with state_lock:
                view = live_view(session)
                event.setdefault("epoch", view.epoch)
                event.setdefault("lseq", view.lseq + 1)
                event.setdefault("type", "live")
                event.setdefault("conv", "conv-1")
            live_step(session, {"event": event}, set(body.get("skip", [])))
            return self.reply(200, {"ok": True})
        if url.path == "/__control/release-chat-read":
            chat_read_release.set()
            return self.reply(200, {"ok": True})
        if url.path == "/__control/chat-read-receipt":
            # Deliver this receipt by HTTP alone so the check can delay its SSE echo.
            with state_lock:
                if body.get("hold"):
                    chat_read_release.clear()
                chat_read_receipts.append(body)
            return self.reply(200, {"ok": True})
        if url.path == "/__control/event":
            # The real Host commits focus before publishing it. A refresh
            # started by the next notification must see the same selection.
            if body.get("type") == "agent-focus":
                selected = body.get("session", "")
                with state_lock:
                    for row in agents:
                        row["focused"] = bool(selected) and row["session"] == selected
            broadcast(body)
            return self.reply(200, {"ok": True})
        if url.path == "/__control/attention":
            # Test control: replace the attention items and say so.
            with state_lock:
                attention[:] = body.get("items", [])
            broadcast({"type": "attention-updated"})
            return self.reply(200, {"ok": True})
        if url.path == "/__control/gallery":
            # Test control: the agent publications fixture (see `gallery`).
            global gallery
            with state_lock:
                gallery = {"media": body.get("media", []), "artifacts": body.get("artifacts", [])}
            return self.reply(200, {"ok": True})
        if url.path == "/__control/artifacts":
            # Test control: replace the artifact list and announce each
            # artifact that came or went.
            global artifacts
            with state_lock:
                gone = [a.get("artifact_id", "") for a in artifacts]
                artifacts = body.get("artifacts", [])
                ids = gone + [a.get("artifact_id", "") for a in artifacts]
            announce(ids, body.get("session", ""))
            return self.reply(200, {"ok": True})
        if url.path == "/__control/canonical-summary":
            # Test control: the artifacts become the canonical summary-v1
            # snapshot's rows (tests/fixtures/summary-v1, Host dfc489bb), as
            # its default list serves them (payload included), and summary
            # lists come on; every representation is derived from them.
            source = REPO / "desktop-rs" / "tests" / "fixtures" / "summary-v1" / "01-artifacts-default.body"
            with state_lock:
                artifacts = json.loads(source.read_bytes())["artifacts"]
                artifact_summary["on"] = True
            return self.reply(200, {"ok": True, "count": len(artifacts)})
        if url.path == "/__control/representation":
            # Test control: false makes /artifacts refuse flat-v1 (400), as
            # a Host that knows no such representation.
            global flat_supported
            flat_supported = bool(body.get("flat", True))
            return self.reply(200, {"ok": True})
        if url.path == "/__control/stream":
            # Test control: `seed` replaces the artifacts (silently) and
            # lists them as the Host does; then `seconds` of events
            # (run_stream) on a thread of their own.
            seed_stream(body)
            if body.get("seconds"):
                threading.Thread(target=run_stream, args=(body,), daemon=True).start()
            return self.reply(200, {"ok": True})
        if url.path == "/__control/state":
            # Test control: what the Host would list now, flat.
            return self.reply(200, host_state(int(body.get("limit", 50))))
        if url.path == "/__control/artifact-chat":
            # Test control: `session` (a new agent unless it exists) gets a
            # chat of one reply per fixture artifact of `types`; its
            # artifacts replace that chat's, the other chats' stay.
            session = body.get("session", "rachel")
            rows, made = artifact_chat(session, body.get("types", []), int(time.time() * 1000))
            # `turns` follow the artifacts' replies (images in messages).
            rows += [{"timestamp": iso_at(int(time.time() * 1000) - 60_000), **turn} for turn in body.get("turns", [])]
            # `suffix` keeps one chat's artifact (and decision) ids its own.
            for artifact in made:
                artifact["artifact_id"] += body.get("suffix", "")
                if isinstance(artifact.get("decision"), dict):
                    artifact["decision"]["decision_id"] += body.get("suffix", "")
            created = False
            with state_lock:
                for row in rows:
                    revision += 1
                    row["revision"] = revision
                turns[session] = rows
                gone = [a.get("artifact_id", "") for a in artifacts if a.get("session") == session]
                artifacts = [a for a in artifacts if a.get("session") != session] + made
                if not any(agent["session"] == session for agent in agents):
                    agents.append({"agent_id": session + "-id", "session": session, "persona": body.get("persona", session.title()),
                                   "cwd": body.get("cwd", ""),
                                   "backend": "claude", "latest_state": "idle", "alive": True, "last_activity": 3000,
                                   "conversation_id": "c-" + session, "head_revision": revision})
                    created = True
                for agent in agents:
                    if agent["session"] == session:
                        agent["head_revision"] = revision
            if created:
                broadcast({"type": "agent-roster", "session": session, "kind": "created"})
            broadcast({"type": "transcript-updated", "session": session})
            announce(gone + [a["artifact_id"] for a in made], session)
            return self.reply(200, {"ok": True, "artifacts": made})
        if url.path == "/__control/artifact-settle":
            # Test control: cards change height as the Host moves on: each
            # summary grows by `more`, each pending decision is approved.
            now_ms = int(time.time() * 1000)
            with state_lock:
                for artifact in artifacts:
                    if artifact.get("session") != body.get("session"):
                        continue
                    if artifact.get("summary"):
                        artifact["summary"] += " " + body.get("more", "")
                        artifact["updated_at"] = now_ms
                    plan = artifact.get("plan") or {}
                    if plan.get("status") == "active" and plan.get("items"):
                        # The step under way finishes (with its subtasks), the next begins.
                        flat = []
                        def walk(items):
                            for it in items:
                                flat.append(it)
                                walk(it.get("subtasks", []))
                        walk(plan["items"])
                        top = plan["items"]
                        current = next((it for it in top if it.get("status") == "in_progress"), None)
                        if current is not None:
                            current["status"] = "completed"
                            for sub in current.get("subtasks", []):
                                sub["status"] = "completed"
                            following = next((it for it in top if it.get("status") == "pending"), None)
                            if following is not None:
                                following["status"] = "in_progress"
                            else:
                                plan["status"] = "completed"
                                artifact["status"] = "completed"
                            plan["completed_count"] = sum(1 for it in flat if it.get("status") == "completed")
                            artifact["updated_at"] = now_ms
                    held = artifact.get("decision") or {}
                    if held.get("status") == "pending":
                        held.update({"status": "accepted", "resolved_choice": "accepted", "revision": held["revision"] + 1})
                        artifact["status"] = "completed"
                        artifact["updated_at"] = now_ms
                settled = [a.get("artifact_id", "") for a in artifacts if a.get("session") == body.get("session")]
            announce(settled, body.get("session", ""))
            return self.reply(200, {"ok": True})
        if url.path == "/__control/artifact-quiet-update":
            # Test control: change one artifact's fields in place (a later
            # updated_at) without announcing it: only a list shows it.
            with state_lock:
                for artifact in artifacts:
                    if artifact.get("artifact_id") == body.get("id"):
                        artifact.update(body.get("set", {}))
                        artifact["updated_at"] = artifact.get("updated_at", 0) + 1
            return self.reply(200, {"ok": True})
        if url.path == "/__control/artifact-update":
            # Test control: change one artifact's fields in place (a later
            # updated_at) and/or add `add` artifacts, then announce it.
            with state_lock:
                for artifact in artifacts:
                    if artifact.get("artifact_id") == body.get("id"):
                        artifact.update(body.get("set", {}))
                        artifact["updated_at"] = int(time.time() * 1000)
                for extra in body.get("add", []):
                    artifacts.append({"created_at": int(time.time() * 1000), "updated_at": int(time.time() * 1000), **extra})
            announce([body.get("id", "")] + [extra.get("artifact_id", "") for extra in body.get("add", [])], body.get("session", ""))
            return self.reply(200, {"ok": True})
        if url.path == "/__control/job-log":
            # Test control: the job's log grows by `append`.
            with state_lock:
                job_logs[body["job_id"]] = job_logs.get(body["job_id"], "") + body.get("append", "")
            return self.reply(200, {"ok": True})
        if url.path == "/__control/activity":
            # Test control: of the --roster agents, `working` work (the rest
            # idle) and `jobs` others each run one background job, spread
            # through the list; then the snapshot and the job list are
            # announced (the frame-budget check's busy fleet).
            global jobs
            filled = [a for a in agents if a["agent_id"].startswith("g")]
            working, running = int(body.get("working", 0)), int(body.get("jobs", 0))
            now = int(time.time() * 1000)
            with state_lock:
                for agent in filled:
                    agent["latest_state"], agent["status_text"] = "idle", ""
                step = max(1, len(filled) // max(1, working))
                for n, agent in enumerate(filled[::step][:working]):
                    agent.update(latest_state=("thinking", "tool")[n % 2], status_text="Running the tests")
                idle = [a for a in filled if a["latest_state"] == "idle"]
                step = max(1, len(idle) // max(1, running))
                jobs = [{"job_id": f"bg-{n}", "agent_id": a["agent_id"], "session": a["session"], "status": "running",
                         "kind": "watcher", "title": f"Watch build {n}", "started_at": now - 60_000,
                         "heartbeat_at": now, "updated_at": now, "generation": 1}
                        for n, a in enumerate(idle[::step][:running])]
            broadcast({"type": "agent-roster", "session": "", "kind": "updated"})
            broadcast({"type": "background-job-updated", "job": jobs[0] if jobs else {}})
            return self.reply(200, {"ok": True, "working": working, "jobs": len(jobs)})
        if url.path == "/__control/jobs":
            # Test control: replace the job list, then push an optional event.
            with state_lock:
                jobs = body.get("jobs", [])
            if body.get("event"):
                broadcast(body["event"])
            return self.reply(200, {"ok": True})
        if self.in_outage():
            return
        record({"method": "POST", "path": url.path, "body": body,
                "authorization": self.headers.get("Authorization", ""), "client": self.headers.get("X-Clarp-Client", "")})
        if url.path == "/pairing/exchange":
            # Unauthenticated by design: the one-time code is the credential.
            code = body.get("code")
            if code == "123456":
                return self.reply(200, {"device": {"id": "d1", "token": PAIRED_TOKEN}})
            if code == "000000":
                return self.reply(200, {"device": {"id": "d1"}})
            return self.reply(403, {"error": "pairing code expired"})
        if not self.authorized():
            return self.reply(401, {"error": "unauthorized"})
        if url.path == "/send-settings" and send_while_working["on"]:
            value = body.get("while_busy")
            if value not in ("steer", "after_turn", "take_over"):
                return self.reply(400, {"error": "while_busy must be steer, after_turn or take_over"})
            send_while_working["value"] = value
            broadcast({"type": "send-settings-updated", "while_busy": value})
            return self.reply(200, {"while_busy": value})
        if url.path.startswith("/artifacts/") and url.path.endswith("/events"):
            failure = failures.get(url.path)
            if failure and failure[1] > 0:
                failure[1] -= 1
                return self.reply(failure[0], {"error": "Service Unavailable"})
            try:
                receipt = append_form_events(url.path.split("/")[2], body)
            except ValueError as exc:
                return self.reply(409, {"error": str(exc)})
            if form_event_lost_receipts > 0:
                form_event_lost_receipts -= 1
                return self.reply(503, {"error": "the receipt was lost"})
            return self.reply(200, receipt)
        if url.path.startswith("/artifacts/") and url.path.endswith("/events-config"):
            artifact_id = url.path.split("/")[2]
            key = body.get("draft_key")
            if "draft_key" not in body or (key is not None and not re.fullmatch(r"[A-Za-z0-9_-]{1,80}", str(key))):
                return self.reply(400, {"error": "invalid draft_key"})
            with state_lock:
                form = interactive_form(artifact_id)
                if not form:
                    return self.reply(400, {"error": "interactive form not found"})
                form_event_config[artifact_id] = key
            return self.reply(200, {"artifact_id": artifact_id, "version": form.get("version"), "draft_key": key})
        if url.path == "/notification-settings":
            record({"method": "POST", "path": url.path, "body": body})
            known = {e["id"] for e in notification_settings["events"]}
            events = body.get("events") or {}
            if not isinstance(events, dict) or any(k not in known for k in events):
                return self.reply(400, {"error": "unknown event"})
            with state_lock:
                agent = body.get("agent")
                if agent:
                    agent_id = next((a["agent_id"] for a in agents if agent in (a["session"], a["agent_id"])), agent)
                    choices = notification_settings["agents"].setdefault(agent_id, {"muted": False, "events": {}})
                    for k, v in events.items():
                        if v is None:
                            choices["events"].pop(k, None)
                        else:
                            choices["events"][k] = bool(v)
                else:
                    for e in notification_settings["events"]:
                        if e["id"] in events:
                            e["on"] = bool(events[e["id"]])
                notification_settings["version"] += 1
                document = json.loads(json.dumps(notification_settings))
            broadcast({"type": "notification-settings-changed", **document})
            return self.reply(200, document)
        if url.path == "/chat-read":
            session = body.get("session", "")
            agent_id = next((a["agent_id"] for a in agents if a["session"] == session), "")
            receipt = {"session": session, "agent_id": agent_id, "at_ms": int(time.time() * 1000)}
            with state_lock:
                ordered = chat_read_receipts.pop(0) if chat_read_receipts else None
            if ordered is None:
                broadcast({"type": "chat-read", **receipt})
            else:
                if ordered.pop("hold", False) and not chat_read_release.wait(15):
                    return self.reply(503, {"error": "fixture did not release chat-read"})
                receipt.update(ordered)
            return self.reply(200, {"ok": True, **receipt})
        if url.path == "/tool-explanations/settings":
            for key in ("enabled", "detail_level"):
                if key in body:
                    tool_explanation_settings[key] = body[key]
            broadcast({"type": "tool-explanations-settings", **tool_explanation_settings})
            return self.reply(200, tool_explanation_settings)
        if url.path == "/tool-explanations":
            # First poll of an item is pending, the next is ready.
            rows = []
            for item in body.get("items", []):
                seen = explanation_polls.get(item["id"], 0)
                explanation_polls[item["id"]] = seen + 1
                summary = item.get("activity", {}).get("summary", "")
                rows.append({"id": item["id"], "status": "ready" if seen else "pending",
                             "text": "Explained: " + summary if seen else ""})
            return self.reply(200, {"items": rows})
        if url.path == "/tts/providers":
            return self.reply(200, {"provider": body["provider"], "fallback": body["fallback"]})
        if url.path == "/orchestrator/settings":
            return self.reply(200, {"settings": {"enabled": body["enabled"], "provider": body["provider"],
                                                 "timeout_ms": body["timeout_ms"]}, "recent_decisions": []})
        if url.path == "/teams":
            with state_lock:
                team_id = "t%d" % (len(teams) + 1)
                teams.append({"team_id": team_id, "name": body["name"], "color": body.get("color", ""), "member_agent_ids": []})
            return self.reply(201, {"team_id": team_id})
        if url.path.startswith("/teams/") and url.path.endswith("/members"):
            team = url.path.split("/")[2]
            with state_lock:
                for t in teams:
                    if t["team_id"] == team:
                        t["member_agent_ids"].append(body["agent_id"])
            return self.reply(200, {"ok": True})
        if url.path.startswith("/teams/"):
            team = url.path.split("/")[2]
            with state_lock:
                for t in teams:
                    if t["team_id"] == team:
                        t.update({"name": body.get("name", t["name"]), "leader": body.get("leader", "")})
            return self.reply(200, {"ok": True})
        if url.path.startswith("/turn-queue/") and (url.path.endswith("/steer") or url.path.endswith("/take-over")):
            # Steer now / take over (queue_steer): refused as /__control/fail
            # says (`code` names the refusal), else the item leaves the queue.
            item = url.path.split("/")[2]
            failure = failures.get(url.path)
            if failure and failure[1] > 0:
                failure[1] -= 1
                if len(failure) > 2 and failure[2] is not None:
                    return self.reply(failure[0], failure[2])
                words = {404: "not waiting", 409: "the running turn cannot be cut"}.get(failure[0], "refused")
                return self.reply(failure[0], {"error": words, "code": "turn_not_cuttable" if failure[0] == 409 else "not_waiting"})
            with state_lock:
                for session, items in turn_queue.items():
                    turn_queue[session] = [i for i in items if i["queue_id"] != item]
            for session in list(turn_queue):
                broadcast({"type": "queue-updated", "session": session, "queue_depth": len(turn_queue[session])})
            if url.path.endswith("/steer"):
                return self.reply(202, {"ok": True, "queued": False})
            return self.reply(202, {"ok": True, "taken_over": True})
        if url.path.startswith("/turn-queue/") and url.path.endswith("/send"):
            item = url.path.split("/")[2]
            # /__control/fail on this path: refused as the Host refuses a
            # Send now while a turn still runs (409), the queue reloaded.
            failure = failures.get(url.path)
            if failure and failure[1] > 0:
                failure[1] -= 1
                session = next((s for s, items in turn_queue.items() if any(i["queue_id"] == item for i in items)), "")
                broadcast({"type": "queue-updated", "session": session, "queue_depth": len(turn_queue.get(session, []))})
                return self.reply(failure[0], {"error": "agent is still working"})
            with state_lock:
                for session, items in turn_queue.items():
                    turn_queue[session] = [i for i in items if i["queue_id"] != item]
            return self.reply(200, {"ok": True})
        if url.path in ("/desktop-presence", "/application-activity"):
            return self.reply(200, {"ok": True})
        if url.path == "/preview":
            return self.reply(200, {"ok": True})
        if url.path == "/clips/ack":
            return self.reply(200, {"ok": True})
        if url.path == "/agent-assign":
            if body.get("mode") == "options":
                return self.reply(200, {"contacts": [{"name": "Paula", "available": True}]})
            if body.get("name") == "Nobody":
                return self.reply(409, {"error": "contact is busy"})
            return self.reply(200, {"ok": True, "session": body.get("session")})
        if url.path.startswith("/decisions/") and url.path.endswith("/undo"):
            # decision_undo: pending again while held, else too late.
            record({"method": "POST", "path": url.path, "body": body})
            decision = url.path.split("/")[2]
            with state_lock:
                held = held_answers.pop(decision, None)
                if held is None or held[0] != body.get("expected_revision"):
                    return self.reply(409, {"error": "too_late"})
                attention.append(held[1])
            broadcast({"type": "attention-updated"})
            return self.reply(200, {"undone": True, "artifact": {"decision": {"decision_id": decision, "revision": held[0] + 1, "status": "pending"}}})
        if url.path.startswith("/decisions/") and (url.path.endswith("/resolve") or url.path.endswith("/dismiss")):
            # A resolved decision leaves the attention list; an artifact's
            # decision takes the answer, unless the user saw an older one.
            decision = url.path.split("/")[2]
            owner = None
            with state_lock:
                if body.get("undo_ms"):
                    # Held for Undo: the item it was, at the answer's revision.
                    item = next((a for a in attention if a.get("id") == decision or a.get("decision_id") == decision), None)
                    if item is not None:
                        held_answers[decision] = ((body.get("expected_revision") or 0) + 1, item)
                attention[:] = [a for a in attention if a.get("id") != decision and a.get("decision_id") != decision]
                for artifact in artifacts:
                    held = artifact.get("decision") or {}
                    if held.get("decision_id") == decision:
                        owner = artifact
                if owner is not None:
                    held = owner["decision"]
                    # `_host_revision`: the Host moved on since the card was listed.
                    if body.get("expected_revision") != held.get("_host_revision", held.get("revision")):
                        return self.reply(409, {"error": "the decision changed since you saw it"})
                    if url.path.endswith("/dismiss"):
                        held["status"] = "cancelled"
                    elif "answer" in body:
                        answer = body["answer"]
                        label = next((o["label"] for o in held.get("options", []) if o["id"] == answer.get("option_id")), "")
                        held["status"] = "answered"
                        held["answer"] = {**answer, "label": label}
                    else:
                        held["status"] = body.get("choice")
                        held["resolved_choice"] = body.get("choice")
                    held["revision"] += 1
                    owner["status"] = "completed"
                    owner["updated_at"] = int(time.time() * 1000)
            if owner is not None:
                announce([owner.get("artifact_id", "")], owner.get("session", ""))
            answer = {"ok": True, "decision_id": decision, "status": body.get("choice")}
            if decision in held_answers:
                answer["artifact"] = {"decision": {"decision_id": decision, "revision": held_answers[decision][0],
                                                   "undoable": True, "undo_until": int(time.time() * 1000) + body["undo_ms"]}}
            return self.reply(200, answer)
        if url.path.startswith("/artifacts/") and url.path.endswith("/submit"):
            # A form's answers: a receipt echoing the submission, or 409
            # when the form changed since it was opened.
            artifact = url.path.split("/")[2]
            found = render_spec_artifact(artifact)
            if found is not None:
                return self.render_spec_submit(found, body)
            if artifact == "form-stale":
                return self.reply(409, {"error": "form version changed"})
            return self.reply(200, {"accepted": True, "submission_id": body.get("submission_id"),
                                    "artifact_id": artifact, "version": body.get("version")})
        if url.path == "/agent-archive":
            # Archive or restore: the agent's row moves and the roster says so.
            with state_lock:
                for agent in agents:
                    if agent["session"] == body.get("session"):
                        agent["archived_at"] = int(time.time()) if body.get("archived") else None
            broadcast({"type": "agent-roster", "session": body.get("session"), "kind": "updated"})
            return self.reply(200, {"ok": True})
        if url.path == "/stop":
            return self.reply(200, stop_response)
        if url.path == "/turn-retry":
            # docs/turn-errors.md: the failed turn's message sent again, as
            # the button asked (at a time, fresh, after compacting).
            if not body.get("session") or not body.get("message_id"):
                return self.reply(400, {"error": "session and message_id are required"})
            # A fresh retry is queued like a retry: its turn opens a fresh session by itself.
            status = "scheduled" if body.get("at_ms") else "compacting" if body.get("compact") else "queued"
            return self.reply(200, {"ok": True, "status": status})
        if url.path in ("/select", "/compact", "/agent-schedules/toggle", "/team-nudging") or url.path.startswith("/agent-"):
            return self.reply(200, {"ok": True})
        if url.path == "/agents":
            if next_create_response is not None:
                scripted, next_create_response = next_create_response, None
                return self.reply(scripted["status"], scripted["body"])
            name = body.get("name") or ("Pool" if body.get("auto_contact") else "Anon")
            session = name.lower() + "-new"
            row = {"agent_id": session + "-id", "session": session, "persona": name, "backend": body.get("backend", ""),
                   "cwd": body.get("cwd", ""), "latest_state": "idle", "alive": True, "last_activity": 9000,
                   "conversation_id": "c-" + session, "head_revision": 0}
            with state_lock:
                turns[session] = []
                if create_mode == "modern":
                    agents.append(row)
                else:
                    pending_agents.append(row)
            if create_mode == "modern":
                self.reply(201, {"session": session, "agent": row})
            else:
                self.reply(201, {"session": session})
            broadcast({"type": "agent-roster", "session": session, "kind": "created"})
            return
        if url.path == "/send":
            session = body["session"]
            if send_delay:
                time.sleep(send_delay)
            failure = failures.get(url.path)
            if failure and failure[1] > 0:
                failure[1] -= 1
                return self.reply(failure[0], {"error": "Internal Server Error"})
            if body.get("text") == "never-file":
                # Accepted but never filed: the client must time the send out.
                return self.reply(200, {"ok": True})
            with state_lock:
                revision += 1
                turns[session].append({"id": "u-" + body["client_msg_id"], "role": "user", "text": body["text"],
                                       "revision": revision, "timestamp": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())})
                revision += 1
                turns[session].append({"id": f"reply-{revision}", "role": "assistant", "text": "Echo: " + body["text"],
                                       "revision": revision, "timestamp": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())})
                for agent in agents:
                    if agent["session"] == session:
                        agent["head_revision"] = revision
            answer = {"ok": True}
            if send_while_working["on"] and body.get("while_busy"):
                answer["while_busy"] = body["while_busy"]
                if send_while_working["fallback"]:
                    answer["fallback"], send_while_working["fallback"] = send_while_working["fallback"], None
                    answer["while_busy"] = answer["fallback"].get("to", answer["while_busy"])
            self.reply(200, answer)
            broadcast({"type": "agent-state", "session": session, "kind": "thinking", "ts": int(time.time() * 1000)})
            broadcast({"type": "transcript-updated", "session": session})
            broadcast({"type": "user-notification", "session": session, "persona": "Rachel", "preview": "Echo"})
            return
        return self.reply(404, {"error": "not found"})


def do_DELETE(self):
    url = urlparse(self.path)
    length = int(self.headers.get("Content-Length", "0"))
    body = json.loads(self.rfile.read(length) or b"{}") if length else None
    record({"method": "DELETE", "path": url.path, "body": body})
    if not self.authorized():
        return self.reply(401, {"error": "unauthorized"})
    if url.path.startswith("/agents/"):
        session = url.path[len("/agents/"):]
        with state_lock:
            agents[:] = [a for a in agents if a["session"] != session]
        self.reply(200, {"ok": True})
        broadcast({"type": "agent-roster", "session": session, "kind": "deleted"})
        return
    if url.path.startswith("/background-jobs/"):
        # The run stops (only the run asked for, as the Host fences it).
        job_id = url.path[len("/background-jobs/"):]
        with state_lock:
            job = next((j for j in jobs if j.get("job_id") == job_id), None)
            expected = (body or {}).get("expected_generation")
            if job is not None and expected is not None and expected != job.get("generation", 1):
                return self.reply(409, {"ok": False, "error": "generation_mismatch", "changed": False, "job": job})
            changed = job is not None and job.get("status") in ("running", "queued")
            if changed:
                job["status"] = "cancelled"
                job["updated_at"] = int(time.time() * 1000)
        if changed:
            broadcast({"type": "background-job-updated", "job": dict(job)})
        return self.reply(200, {"ok": True, "changed": changed, "job": job})
    if url.path.startswith("/teams/") and "/members/" in url.path:
        _, _, team, _, agent = url.path.split("/")
        with state_lock:
            for t in teams:
                if t["team_id"] == team:
                    t["member_agent_ids"] = [a for a in t["member_agent_ids"] if a != agent]
        return self.reply(200, {"ok": True})
    if url.path.startswith("/teams/"):
        team = url.path.split("/")[2]
        with state_lock:
            teams[:] = [t for t in teams if t["team_id"] != team]
        return self.reply(200, {"ok": True})
    if url.path.startswith("/turn-queue/"):
        item = url.path.split("/")[2]
        with state_lock:
            for session, items in turn_queue.items():
                turn_queue[session] = [i for i in items if i["queue_id"] != item]
        return self.reply(200, {"ok": True})
    return self.reply(404, {"error": "not found"})


def do_PUT(self):
    url = urlparse(self.path)
    length = int(self.headers.get("Content-Length", "0"))
    body = json.loads(self.rfile.read(length) or b"{}")
    record({"method": "PUT", "path": url.path, "body": body})
    if not self.authorized():
        return self.reply(401, {"error": "unauthorized"})
    if url.path.startswith("/turn-queue/"):
        item = url.path.split("/")[2]
        with state_lock:
            for items in turn_queue.values():
                for i in items:
                    if i["queue_id"] == item:
                        i["text"] = body["text"]
        return self.reply(200, {"ok": True})
    return self.reply(404, {"error": "not found"})


Handler.do_DELETE = do_DELETE
Handler.do_PUT = do_PUT


class Server(ThreadingHTTPServer):
    daemon_threads = True

    def handle_error(self, request, client_address):
        # One tagged line per failure, so the runner output shows the cause.
        import sys
        import traceback
        kind, error, _ = sys.exc_info()
        if kind in (ConnectionResetError, BrokenPipeError):
            # A client closing a kept-alive or streaming connection on exit.
            sys.stderr.write(f"fake host: client {client_address[1]} went away ({kind.__name__})\n")
            return
        sys.stderr.write(f"FAKE_HOST_ERROR {client_address[1]} {kind.__name__}: {error} | "
                         + " / ".join(traceback.format_exc().strip().splitlines()[-3:]) + "\n")


def become_peer():
    """--peer: a second Host for the all-hosts check, with its own server id,
    name and agents: Nova and Tia, a Rachel that moved to the first fake Host
    (fake-host-1), and a Wanderer that moved to a Host never paired."""
    global server_id, host_name
    server_id, host_name = "fake-host-2", "Peer Host"
    moved_here = {"to": {"host": "Fake Host", "id": "fake-host-1"}, "at": "2026-11-22T09:00:00Z"}
    moved_away = {"to": {"host": "Gone Host", "id": "gone-host"}, "at": "2026-11-22T09:00:00Z"}
    agents[:] = [
        {"agent_id": "p-rachel", "session": "rachel", "persona": "Rachel (moved)", "backend": "claude", "latest_state": "idle",
         "alive": True, "last_activity": 3000, "conversation_id": "c-p-rachel", "head_revision": 1, "moved": moved_here},
        {"agent_id": "p-wanderer", "session": "wanderer", "persona": "Wanderer", "backend": "claude", "latest_state": "idle",
         "alive": True, "last_activity": 2500, "conversation_id": "c-wanderer", "head_revision": 1, "moved": moved_away},
        {"agent_id": "p-nova", "session": "nova", "persona": "Nova", "backend": "codex", "latest_state": "idle",
         "alive": True, "last_activity": 1500, "conversation_id": "c-nova", "head_revision": 2},
        {"agent_id": "p-tia", "session": "tia", "persona": "Tia", "backend": "claude", "latest_state": "idle",
         "alive": True, "last_activity": 1000, "conversation_id": "c-tia", "head_revision": 1},
    ]
    stamp = "2026-11-22T09:00:00Z"
    turns.clear()
    turns.update({
        "rachel": [{"id": "pr1", "role": "assistant", "text": "Rachel's old home", "revision": 1, "timestamp": stamp}],
        "wanderer": [{"id": "w1", "role": "assistant", "text": "Wandering", "revision": 1, "timestamp": stamp}],
        "nova": [{"id": "n1", "role": "user", "text": "Hi Nova", "revision": 1, "timestamp": stamp},
                 {"id": "n2", "role": "assistant", "text": "Nova here, on the peer Host", "revision": 2, "timestamp": stamp}],
        "tia": [{"id": "t1", "role": "assistant", "text": "Tia here", "revision": 1, "timestamp": stamp}],
    })
    attention[:] = []


def become_rich():
    """--rich: Rachel's chat holds a worked turn (tool rows of each kind, one
    failed, a plan) and a reply with a list, with a job and a decision waiting,
    for the screenshots translators review (tests/screens.sh)."""
    turns["rachel"] = [
        {"id": "r1", "role": "user", "revision": 1, "timestamp": "2026-11-27T09:58:00Z",
         "text": "The build fails on the laptop. Can you find out why and fix it?"},
        {"id": "r2", "role": "assistant", "revision": 2, "timestamp": "2026-11-27T10:02:00Z",
         "text": "The build failed because `parse_config` returned early on an empty file. I fixed it and the tests pass now.",
         "tools": [
             {"id": "t1", "name": "Read", "file_path": "src/config.rs", "status": "completed", "result": "fn parse_config() {}"},
             {"id": "t2", "name": "Grep", "summary": "parse_config", "status": "completed", "result": "src/config.rs:12"},
             {"id": "t3", "name": "Bash", "command": "cargo build", "status": "failed",
              "result": "error[E0308]: mismatched types\n --> src/config.rs:14:5"},
             {"id": "t4", "name": "Edit", "file_path": "src/config.rs", "status": "completed", "result": "1 line changed"},
             {"id": "t5", "name": "Bash", "command": "cargo test", "status": "completed",
              "result": "test config::empty_file ... ok\ntest result: ok. 12 passed"},
             {"id": "t6", "name": "WebSearch", "summary": "serde default empty file", "status": "completed", "result": "3 results"},
             {"id": "t7", "name": "TodoWrite", "summary": "Updated the plan", "status": "completed", "result": ""},
         ]},
        {"id": "r3", "role": "user", "revision": 3, "timestamp": "2026-11-27T10:03:00Z", "text": "Thanks. What changed?"},
        {"id": "r4", "role": "assistant", "revision": 4, "timestamp": "2026-11-27T10:03:30Z",
         "text": "## Changes\n\n- `parse_config` reads an empty file as the defaults\n- a test for the empty file\n\n"
                 "> Nothing else was touched."},
    ]
    agents[0].update(head_revision=4, last_message="The build failed because parse_config returned early.")
    agents[1]["last_message"] = "Build plan: run cargo test first."
    jobs.append({"job_id": "job-rich", "agent_id": "a1", "status": "running", "title": "Watch the laptop build", "kind": "watcher"})
    attention.append({"id": "d-rich", "session": "rachel", "kind": "decision"})


def main():
    global log_path
    parser = argparse.ArgumentParser()
    parser.add_argument("--port-file", required=True)
    parser.add_argument("--log", required=True)
    parser.add_argument("--roster", type=int, default=0)
    parser.add_argument("--peer", action="store_true")
    parser.add_argument("--without-notification-events", action="store_true")
    parser.add_argument("--timed-row", action="store_true", help="show an ongoing turn for elapsed-time layout review")
    parser.add_argument("--rich", action="store_true")
    args = parser.parse_args()
    global notification_events_offered
    notification_events_offered = not args.without_notification_events
    log_path = args.log
    if args.peer:
        become_peer()
    if args.timed_row:
        agents[1].update(busy=True, latest_state="thinking", turn_started_at=int(time.time() * 1000) - 399_000)
    if args.rich:
        become_rich()
    fill_roster(args.roster)
    server = Server(("127.0.0.1", 0), Handler)
    with open(args.port_file, "w") as handle:
        handle.write(str(server.server_address[1]))
    server.serve_forever()


if __name__ == "__main__":
    main()
