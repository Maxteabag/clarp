# Client protocol

This is the contract between the Clarp server and any client: the PWA in
`web/`, the native iOS app, or something you write yourself. It has two layers.

1. **Core conversation protocol.** How a client authenticates, discovers agents,
   loads a chat, stays in sync, sends, stops, and plays voice. Every client
   implements this layer and nothing here is optional.
2. **Extension surfaces.** Everything else the server exposes: pairing, push
   notifications, provider sign-in, artifacts, teams, transcription models,
   heartbeat settings, and so on. A client implements the ones
   its product needs. The native app implements most of them; the PWA
   implements none.

The wire constants (event type names, agent states, clip statuses) are defined
once in the Host (`server-rs/crates/clarp-protocol`) and mirrored in
`static/lib/protocol.js` and the web app's client models.

## Vocabulary

| Term | Meaning |
|---|---|
| **agent** | One persona bound to one working directory and one backend CLI (Claude, Codex, or Antigravity). Durable identity is `agent_id`. |
| **session** | The agent's user-facing name, e.g. `rachel`. Unique among live agents. Every core endpoint addresses agents by `session`. |
| **conversation** | The agent's chat as the user sees it. Identified by `conversation_id`, which stays the agent's for as long as the conversation lasts: a relaunch of its backend CLI or a conversation fork does not change it. It changes only for a genuinely new conversation (the agent is reset, or it is a new agent). The backend CLI's own session is `backend_session_id`; it can change under one conversation, and each `/log` row says which one produced it (`session_id`). |
| **message** | One row of the conversation as the server stores it. Identified by `message_id`; ordered by `revision`. |
| **turn** | The message shape `/log` returns. The word is historical; a turn is one message. |
| **revision** | A per-conversation monotonic counter. Every insert or update of a message bumps it. It is the only ordering key a client should rely on. |
| **clip** | One synthesized voice reply, identified by `clip_id`. |
| **focus** | The server-wide "current agent" used for hands-free voice routing. Shared by every client of one server. |
| **sub-agent** | A Clarp helper agent: an agent with `role: "helper"` and a `parent_agent_id`. It has its own chat and can be opened and steered. Counted from the parent's running children. |
| **background process** | A durable background job (`/background-jobs`) that is not merely a helper's mirror: a detached worker, a watcher, a CI wait. Inspect one with `GET /background-jobs/<job_id>`. |

The HTTP service and agent runtime have separate lifetimes. A planned HTTP
restart closes client connections, but the active backend turn continues in
`clarp-runtime`; clients reconnect SSE and resume reading the durable message
cursor. Interruption markers are reserved for a runtime or host failure that
actually terminated work.

## Authentication

The server reads `auth_token` from `config.toml`. When it is empty, every
request is accepted. When it is set, every request must carry one of:

- `Authorization: Bearer <token>` (preferred)
- cookie `claude_pwa_token=<token>` (for `EventSource`, `<img>`, `<audio>`)
- query parameter `?token=<token>` (first visit only; strip it from the URL)

The token is either the administrator token from `config.toml` or a paired
device credential from `POST /pairing/exchange`. A paired device may have
`limited` scope, which allows conversation reads and the core `POST`s
(`/send`, `/transcribe`, `/upload`, `/select`, `/focus`, `/clips/ack`, `/clog`,
`/location`, `/calendar/response`, `/remote-action`). Its `GET`s are a list too:
what an app needs to chat, speak and answer decisions (`/server-info`,
`/events`, `/live`, `/status`, `/agents/snapshot`, `/log`, the turn queue,
attention, artifacts and their catalogs, task plans and the goal ledger, clips,
media, audio, avatars, voices, the speech stream, the transcription models,
providers and retained audio, controller actions and their narration). Every other `GET`, a path no route serves included, and every
`PATCH`, `PUT` and `DELETE` are refused with `403 full device access required`;
so is an artifact's export. `/server-info` answers a limited device a fixed set
of keys, without `default_cwd`. Administrative routes and
Oracle require full scope. Host filesystem browsing (`/agent-file`,
`/agent-files`, `/dirs` and `/past-sessions` with any scope) also requires full
scope: a caller-selected root can contain configuration credentials, even
though the operation is read-only. So do an agent's interactive terminal
(`/terminal/<session>`) and `PATCH /schedules/<id>`.

A limited device may `POST /paired-devices/revoke` with its own `device_id`
(an app that finds it paired the wrong Host ends its own pairing); any other
`device_id` answers `403 full device access required`. Its token stops working
at once.

`GET /pairing/identity` needs no token: it answers exactly `{"server_id",
"name", "contract": {"host"}}`, so an app opening a pairing link can compare the
link's `server_id` before it spends the one-time code. Each source may read it
30 times a minute; more answer `429` with `Retry-After` (feature
`pairing_identity`).

Limited scope is an API permission boundary, not an agent sandbox. It still
allows sending work to agents that run with the host user's permissions.

`GET /` and the static assets are public so a browser can load the shell
before it has a token.

### Cross-origin reads (feature `cross_origin_read`)

The web app is served by one Host. Its all-Hosts list reads the user's other Hosts from its own
origin, which needs CORS on those Hosts. A Host allows it only for the origins on its
`[server] web_read_origins` list (exact `scheme://host[:port]`, the user's own web apps), and
only for two routes:

- `GET /server-info` (the Host's `server_id` and name, for the Host badge and the moved line)
- `GET /agents/snapshot` (the roster: names, activity, `moved`)

For a listed origin those two answer `Access-Control-Allow-Origin: <origin>` and
`Vary: Origin`, on success and on a refusal alike. `OPTIONS` on them is the preflight: 204 with
`Access-Control-Allow-Methods: GET`, `Access-Control-Allow-Headers: Authorization,
X-Clarp-Client` and `Access-Control-Max-Age: 600` when the origin is listed and nothing else is
asked; every other `OPTIONS` is 403 with no CORS header. No credentials mode: the Host never
sends `Access-Control-Allow-Credentials`, and takes such a request with the token in the
`Authorization` header only (a cookie or URL token gets 401). A cross-origin request is never
local, so the token is a paired device's (`POST /pairing/exchange`), with that device's scope.
Every other route and every write stays same-origin. With no list, nothing is allowed
cross-origin.

### Peers' chat lists (feature `peer_snapshot`)

A Host can keep a device token for each of its owner's other Hosts (`clarp-admin peers add`,
pairing by a one-time code made on the peer). `GET /peers/snapshot` (full scope only: a
limited device gets 403) answers `{peers: {<server_id>: {name, url, server_id, reachable, error,
snapshot}}, cache_seconds}`: the Host reads each peer's `GET /server-info` and `GET
/agents/snapshot?include_archived=0` server to server with that token (15 s per read, at most 16 MiB) and returns the peer's
snapshot as the peer gave it. Unreachable: `reachable: false`, `snapshot: null`, an `error` code. Only the peers'
own configured URLs are fetched, never one from the request; redirects are refused; tokens are
never returned. The web app's all-Hosts list reads this, so the browser needs no other Host's
token; opening a peer's chat opens `url` (that Host's own web app).

### Compressed answers (gzip)

A request with `Accept-Encoding` naming `gzip` (and not weighing it `q=0`) gets a whole JSON,
text or script answer of 1 KB or more gzipped, with `Content-Encoding: gzip`; every such answer
carries `Vary: Accept-Encoding`, gzipped or not. The decoded body is byte for byte the plain one.
The Python Host has always done so; the Rust Host does since issue 805, where a snapshot of about
310 agents went from about 1.25 MB to a fraction of it. Never gzipped: event streams (`/events`
and every other answer sent as it is made; `/events` only when asked with `gzip=1`, feature
`events_gzip` below), WebSocket upgrades, a request with `Range` and a
partial answer, media and files that are no text, answers without a body (`HEAD`, 204, 304) and
answers above 64 MiB. URLSession and OkHttp ask for gzip and decode it themselves; a client that
sets `Accept-Encoding` by hand must decode what it asked for. Through the connection relay the
Host is asked for gzip only where the relay passes the packed body through untouched
(`passthrough_encoding`). The relay in `relay/` says so on every request from contract 198, so
through it the Host packs every relayed answer it negotiates, as it would answer directly: JSON,
text and scripts of 1 KB or more for a phone that takes gzip (before, those went plain over the
Host's socket and the relay's edge compressed them), and `/events` only with `gzip=1`. The Host's
recorded request durations (diagnostics `requests`) include the packing.

### Unchanged lists: `ETag` and 304 (feature `list_etags`, Rust Host contract 181)

`GET /agents/snapshot` and `GET /artifacts` (any query) answer 200 with a weak `ETag`,
`W/"<32 hex signs>"`; one tag names the answer whether it is sent plain or gzipped. Send it back
in `If-None-Match` on the next fetch of the same URL. While the answer would be byte for byte the
same for the same caller, the Host answers `304 Not Modified` with the tag and no body, and the
client keeps what it holds. The tag is a digest of the answer as it is sent and of who reads it:
the owner (a paired device, the administrator without a turn), a device paired with limited
access, each agent by its turn, an agent's tool without a turn, and another Host each get tags of
their own, so a caller shown fewer agents (feature `bound_privacy`) or fewer fields never holds a
tag that matches the owner's answer. Compare a tag for equality only; it is no revision.

What a 304 saves is the transfer and the packing, not building the answer: the Host builds it to
know whether it changed. Both lists change with the clock as well as by events (agents' activity,
an artifact's state, a plan's `server_now` and `elapsed_ms`), so on a Host whose agents are
working a fetch seldom gets a 304; on a quiet Host most do. Both answers (and their 304s) say
`Cache-Control: private, no-cache`: a client may keep them for itself, and must ask the Host
before each use. An HTTP stack whose cache keeps the answer then sends `If-None-Match` by itself
and hands the app the kept body on a 304. That holds only where the cache keeps it: URLSession's
shared `URLCache` skips a response larger than about a twentieth of its disk size (a full snapshot
or artifact list of a large fleet can be), and OkHttp caches only with a `Cache` configured. An
app gets 304s once its client keeps the response. The iOS build that carries the list cache keeps
these two answers in a memory-only `URLCache` of 32 MB, so an answer of up to about 1.6 MB
(decoded) is revalidated by URLSession itself; a larger one is fetched whole. Any other app
that wants the saving keeps the body and its tag itself and sends `If-None-Match` explicitly. Every other route stays `no-store`. A Host without the feature sends no `ETag` and ignores `If-None-Match`.

### Changed list transfers

A Host advertising `list_delta` (contract 246) accepts `A-IM: pod-copy` on
authenticated GETs for `/agents/snapshot` and `/artifacts`. Send it on the
first read too. Keep the returned JSON bytes after HTTP decompression and
their weak ETag together. On the next read of that exact URL and credential
send the tag in `If-None-Match`. For artifacts also send `X-Pod-Base` with
the first 16 bytes of SHA-256 of the held JSON as 32 lowercase hex digits.
Two bodies can have different clock digits under one artifact tag.

* A 200 is an ordinary full response. Replace the base after successful decoding.
* A 304 keeps the held answer. It carries no patch.
* A 226 carries `IM: pod-copy`, the requested tag in `Delta-Base`, a new ETag
  and a binary body with `Cache-Control: no-store`. Apply HTTP decompression
  first. The first 32 bytes are SHA-256 of the complete new JSON. The remaining
  integers are unsigned base-128, low seven bits first with the high bit set
  on every nonfinal byte. The first integer is the result length. Each following
  record starts with twice its positive byte count plus a flag. Zero means
  take the next bytes literally. One means read one more integer, an absolute
  byte offset into the old JSON, and copy the indicated number of bytes.
  Append records in order. Reject overruns, extra input, a wrong digest or
  length, more than four bytes per integer, 16,384 records exceeded, a patch
  larger than 512 KiB or a result larger than 4 MiB.

The client verifies the base and result before publishing anything. On a bad
patch retry the GET once without the offer, base hash or validator. The Host
keeps up to 16 recent bases totalling at most 12 MiB per router, separated
by reader, device class, credentials and request path including query. A
cache miss or a patch too large to beat the negotiated full body returns the
normal answer. No write or stream uses this format.

### Mobile event streams

With `mobile_events` (contract 246), a client that watches **received bytes**
can set `X-Pod-Stream: mobile-v1` on `GET /events`. After 20 idle seconds the
Host sends an SSE comment (`:\n\n`). It has no id, application event or cursor
effect. Without this header clients keep the 10-second JSON heartbeat.
On a gzipped mobile stream the Host flushes up to eight immediately available
frames together, stopping after a batch reaches 64 KiB or a read would wait.
Filtering happens first. Event order and resume IDs are unchanged.
The iOS transport counts comments as activity for its 45-second watchdog.
Set neither option on clients that require JSON heartbeats.

### Mobile transcript pages

With `events_log_delta` (contract 247) a full device or an administrator
reading the gzipped mobile stream can add `rows=log` to a subscription with
`live`, `chat_previews=1` and `visible`. A device can change the open chat
on that same stream. The option fixes the read to `include_automated=0`,
`include_tool_details=0` and `coordination=auto`. Omit `rows_automated` and
`rows_coordination`. Other policies continue to use ordinary transcript reads.

On a live `transcript-updated` for a followed, visible chat, `rows` can then
be an **object** containing the complete `/log` answer after `rows_from`.
It includes the chat preview, the coordination decision and its gaps. The
existing `rows=1` form keeps its array. Each form has a separate cache entry.
The entire object is removed together for a reader denied those words.

Use the object once and only for the matching Host instance, agent, session
and conversation. The authoritative cursor must cover `rows_from`. Compare
the page's `latest_revision` with the cursor, since the SQLite read can be
newer than the wake-up's `head_revision`. Apply only later revisions under
the same coordination visibility. A visibility change, a different automation
setting or a history gap requires the usual `/log` read. In particular, a
stream frame alone must never retire an uncertain outbox item.

The Host sends the original event when a page is missing, partial, too large
(20 turns or 16 KiB for the complete JSON), would replace history, or takes
more than 200 ms. After reconnect use cursor recovery as usual. Replayed
events do not carry pages.

### Negotiated PCM on the Oracle socket

For the `/oracle/v2` WebSocket, `oracle_pcm16` (contract 246) accepts the
upgrade header `X-Pod-Audio: pcm16-v1`. Only a client offering it may
receive the following first text frame.

```json
{"type":"oracle_v2.transport","audio":"pcm16-v1"}
```

Only this acknowledgement on the current socket enables binary audio.
A relay or older Host that ignores the offer therefore keeps the JSON
protocol. Every reconnect negotiates again. Authentication, session
readiness and microphone holds still apply.

Each binary message holds one buffer of little-endian signed PCM16 at the
session's existing sample rate. The payload must be nonempty, even in
length and at most 196,608 bytes, the same size limit as 262,144 Base64
characters. Input represents only `session.input_audio.append`. Output
represents only `session.output_audio.delta`. Audio carrying any additional
metadata, control events and all classic or managed-media transports keep
their existing framing. A legacy audio text frame remains valid after the
offer. The provider connection never receives the mobile framing.

## Core conversation protocol

### 1. Bootstrap: `GET /agents/snapshot`

The one call a client makes to learn everything about the server's agents.
Call it on start, on every SSE (re)connect, and whenever an `agent-roster`
event arrives (on a Host with features `roster_fields` and `agent_row`, only for
the events that section names: the others carry their change, or name the one
row to read).

```json
{
  "agents": [
    {
      "agent_id": "…", "session": "rachel", "persona": "Rachel",
      "backend": "claude", "cwd": "/home/me/proj", "model": "", "effort": "",
      "voice_id": "…", "avatar_symbol": "", "avatar_url": "/avatars/<agent_id>?v=<hash>",
      "model_avatar_url": "/static/avatars/models/rachel.opus.png?v=<hash>",
      "mcp_servers": [], "heartbeat_enabled": false,
      "muted": false, "archived_at": null,

      "backend_session_id": "…", "conversation_id": "…",
      "head_revision": 812, "last_message_id": "…", "last_message": "…",

      "alive": true, "busy": false, "focused": true,
      "latest_state": "idle", "latest_state_ts": 1756800000000,
      "turn_started_at": 0, "last_activity": 1756800000000, "last_turn_end": 1756799000000,
      "status_text": null, "activity": { "…": "see agent-activity" },
      "compacting": false, "context_tokens": 12345, "context_window": 1000000,
      "last_compaction": null,
      "queued_turn_count": 0, "queued_turn_revision": 0, "queue_paused": false,
      "backend_quota": null,
      "background_jobs": {"count": 0, "sub_agents": 0},
      "parent_agent_id": null, "role": "agent", "helper_state": null,
      "child_count": 0, "running_children": 0,
      "team_ids": []
    }
  ],
  "focus": "<agent_id or null>",
  "roster": ["Rachel", "Mike", "…"],
  "personas": [ { "…": "saved contact definitions" } ],
  "available_mcp_servers": ["…"],
  "model_avatars": false
}
```

Rules:

- **Compaction says what it did (`compaction_outcome`, R148).** `POST /compact
  {"session": …}` is the only way the Host compacts an agent: it never does so
  by itself, on a timer, at a threshold or at launch. It answers at once
  (`{"ok": true, "status": "started"}`, `"already_compacting"`, or
  `{"ok": false, "error": "<reason in words>"}`; 409). When it cannot start
  at all it still answers in that shape: 503 with `"retryable": true` while
  the runtime is unreachable, 500 otherwise; `compacting` is true while it
  runs, and a send that arrives meanwhile waits and runs after it, in order.
  When it ends, `last_compaction` is `{"outcome", "before_tokens",
  "after_tokens", "after_is_estimate", "detail", "backend", "at"}` (`at` in
  ms; `null` until the agent's first compaction). `outcome` is decided from
  sizes, never from how long it took:
  - Codex: `compacted` needs both sizes, with `after_tokens` <
    `before_tokens`. `before_tokens` is the size Codex last reported for the
    thread (after a runtime restart: the newest token count in the last 64 KB
    of its rollout); `after_tokens` is Codex's own estimate of the new history
    (`after_is_estimate: true`). The compaction runs in the Host's app-server,
    the process that holds the thread.
  - Claude Code: `compacted` on Claude Code's own record of it, the
    `compact_boundary` it writes after `/compact`; `before_tokens` is that
    record's `preTokens`, and `after_tokens` stays `null` (the new size is
    known at the agent's next call, when `context_tokens` shows it; until
    then `context_tokens` is `null`). No record: `not_compacted`.
  - `not_compacted`: refused, failed, stopped, finished without replacing the
    history (Codex), or the conversation did not shrink. `unknown`: a size is missing or it did not finish in time;
    always for a backend that gives the Host no size (Antigravity, Grok).
    `detail` says why in words.
- **Archived agents are optional.** A plain `GET /agents/snapshot` carries
  every agent, archived ones too (`archived_at` set). On a Host that has run
  for a while most agents are archived helpers, and a client pays for them on
  every connect. A client that does not need them at connect asks for
  `GET /agents/snapshot?include_archived=0` (Hosts that advertise the feature
  `snapshot_without_archived`). Only the value `0` does this; `false`, `no`
  or anything else is the full list. `agents` then holds only agents that are
  not archived, and the extra key `archived_count` says how many were left
  out. Everything else is the same as in the full snapshot, and each
  remaining row is the row the full snapshot has. An older Host ignores the
  parameter and answers the full snapshot, so keep filtering on
  `archived_at`. The archived agents are read with `GET /agents/archived`,
  below. A client that opts in must expect:
  - `focus` can name an agent that is not in `agents`: archiving an agent
    does not clear the focus.
  - A row's `parent_agent_id` can name an agent that is not in `agents`: an
    archived agent can still have helpers that are not archived. The key
    `archived_parents` (Host contract 83) says which: it is the list of ids
    of archived agents that some row in `agents` names as its parent. A
    parent id that is neither in `agents` nor in `archived_parents` belongs
    to a deleted agent. So a client that hides a helper under an archived
    parent and shows a helper whose parent is gone can keep doing both
    without loading the archive. The list is empty when there is none, and
    the key is absent from a contract 82 Host, where the two cases cannot be
    told apart until the archive is read.
  - `child_count`, `running_children` and `background_jobs.sub_agents` count
    archived helpers too, and `roster` still holds the names of archived
    agents.
  What the Host leaves out for an archived agent is building its row: no
  transcript read, no message preview, no per-agent statement. It also does
  not check it for a stuck state on the way out, with one exception:
  archiving does not stop a turn, so an archived agent that still looks
  active is checked and repaired as before: its last state is a busy one, it
  has a live process, the turn dispatcher still holds its slot (a slot left
  behind by a turn that died is freed this way), or, on a Host whose turns
  run in a separate runtime process, that runtime holds queued work for it.
  An archived agent that is idle but whose bound session has lost its
  transcript is repaired when the archive is listed or the agent is restored.
- `head_revision` and `conversation_id` are the same values `/log` reports.
  If a client already holds a cached chat for this agent, it is current iff
  the cached `conversation_id` matches and the cached revision equals
  `head_revision`. Anything else means: fetch.
- `busy` means a turn is running. `latest_state` is one of the agent states
  below and is the value to render, not `busy`.
- The snapshot is read-only: calling it never changes server state, so it is
  safe to call as often as needed (the server reconciles stale state on the
  way out).
- `model_avatar_url` is the bundled portrait drawn for the model this agent
  runs on, empty when none is bundled for that persona and family. It is
  offered whether or not the user wants it; `model_avatars` is the Computer's
  preference, so a client can honour a toggle without refetching. The server
  leaves it empty for an agent with a portrait the user chose, so preferring
  it can never replace an uploaded or generated picture.
- `backend_quota` is `null` unless fresh provider evidence says this agent's
  backend cannot serve a new turn. Otherwise it is `{"state": "exhausted",
  "provider_id", "reason" (credits_depleted: the workspace must be refilled |
  usage_limit: wait for the reset), "window" (five_hour | seven_day | unknown), "resets_at"
  (ISO time or null when the provider gave none), "observed_at"}`. An agent never switches provider when its quota runs out (host contract
  26 removed the `fallback_backend` and `fallback_model` fields; older apps
  read them as absent). It is a warning to show before the user sends, never a
  reason to refuse the send: an account switch may still serve the turn.
  The Host refreshes usage every five minutes and sends `agent-roster` with
  `kind: "backend-quota"` when the picture changes.
  On a Rust Host from contract 167 (feature `backend_quota_near`) it can also be
  `{"state": "near", "provider_id", "reason": "usage_limit", "window"
  (five_hour | seven_day), "used_percentage" (0 to 100, below 100), "resets_at"
  (ISO time or null), "observed_at", "failover" (none | unknown)}`, the shape of
  `exhausted` with `used_percentage` and `failover`; and `exhausted` gains
  `used_percentage` too, the share of the window it names (0 to 100), null where
  that is not known (window `unknown`). On both, `resets_at` is UTC to the
  second (`2026-11-23T18:00:00Z`), whatever form the tool gave it in. The account
  this agent runs on is near a limit. It starts at 80% of the five-hour window
  (about an hour of steady work left; the same share as the five-hour
  `provider-limit` warning) and at 90% of the weekly window (80% of a week would
  leave a warning up for more than a day), names the most used window, and
  stands until that window resets or the tool is on another account (on a login
  the Host cannot name, only while the word of it is fresh); at 100% the
  row is `exhausted` instead. It is set only when no other seat of the tool would
  take the turn, since account switching would hide the limit: `failover: "none"`
  means the Host knows no seat would (it switches no accounts, or its seats
  reading shows no other seat below those shares for the model the agent runs,
  its own or the tool's default), `"unknown"` that it cannot know (`--accounts
  follow`, where another Host switches, or a seats reading that is old, failed,
  missing or does not say enough). A Rust Host gives no `near` where it cannot
  know (no new number; before this, it warned with `failover: "unknown"`): a
  warning is for a pool near its end, never for one seat while others may have
  room. Where it switches the seats itself and its reading of them is old or
  missing when a row would turn `near` or `exhausted`, it reads them itself, at
  most once a minute for the tool, and judges again when the reading is in (the
  apps are told by `agent-roster` as below); so `near` carries `failover:
  "none"` only. `exhausted` still stands with `failover: "unknown"` where it
  cannot know: a used-up account is never hidden. The Host looks again every five minutes, a second after a named
  window resets, and after each seats reading or switch made from the desk or
  its switcher (a switch by the owner's selector is seen at the next turn end or
  look), and sends `agent-roster` with `kind: "backend-quota"` when the warning
  appears, changes window or reset (to the minute), grows by a whole percent,
  changes `failover` for a model its agents run, or clears.
  Example: `{"state": "near", "provider_id": "claude", "reason": "usage_limit",
  "window": "five_hour", "used_percentage": 84.0, "resets_at":
  "2026-11-23T18:00:00Z", "observed_at": "2026-11-23T15:12:40Z", "failover":
  "none"}`.
  From contract 176 (feature `quota_pool`) a Rust Host judges `exhausted` by
  the switcher's own choice: the row is `null` while the Host's switcher would
  move a turn of the model the agent runs (its own or the tool's default) to
  another seat now, asked on the switcher's own reading of the seats (what the
  tool said of each seat, including a seat it calls unavailable, models it
  closes, a degraded seat and a seat that may run over its week), with the seat
  in use taken as used up. The seat in use is the one the last switch moved to.
  Otherwise `exhausted` gains `failover` (`none` | `unknown`, as on `near`), and
  where the switcher would move the turn nowhere, `resets_at` is the soonest
  moment a seat that could serve the agent's model regains room (the one in use
  among them), where that is sooner than the reset the tool named; `window` and
  `used_percentage` stay those of the account in use. When that moment comes the
  Host reads the seats again, and the row clears if the seat has room (until that
  reading, `resets_at` stays the moment that passed, never a later one). A seats
  reading that is old or failed never hides a used-up account: the row stands
  with `failover: "unknown"` and the account's own reset.
  By kind of Host: one that switches no accounts (`--accounts none`), or one
  with neither the owner's selector nor an automatic switcher lane for the tool,
  says `exhausted` as before with `failover: "none"`. One beside another Host
  (`--accounts follow`) cannot know the other's seats: `failover: "unknown"`, the
  row stands. One with the owner's selector and no automatic lane reads the seats
  when an app asks for a reading, when a seat a row waits on regains room, and,
  where its reading is old (ten minutes after it was made), when a row would turn
  `near` or `exhausted`; until that reading is in, the row says `exhausted` with
  `failover: "unknown"`, or no `near`. A tool with no pool this Host switches is
  one account and its whole pool, so its `failover` is `none` and `near` shows:
  a tool with neither the selector nor the automatic lane (Antigravity), one the
  owner's seat tool leaves out of its list while it lists another, and every
  tool on a Host without a seat tool.
  `GET /backend-usage` then gives each tool whose seats were read a `pool`
  beside its `windows` (`providers.<tool>.pool`): `{"seats" (in all),
  "with_room" (seats with room for a turn of no model in particular, as the
  switcher reads them), "used_up", "active_alias" (the seat in use, or null),
  "next_alias", "switched" (the last switch of the tool's seats this Host made, by
  its switcher or by hand: `{"from_alias", "to_alias", "at"}`, or null; a switch
  by the owner's selector alone shows as a new `active_alias`), "next_reset_at"
  (the soonest moment a used-up seat regains room,
  or null), "regains_room_at" (only where every seat is used up: when the first
  regains room; else null), "stale", "observed_at"}`, moments in UTC to the
  second. `next_alias` is the seat the Host's switcher would move to were the one
  in use used up (the owner's selector may choose otherwise), null where no
  other seat has room or the reading is stale. A seat that cannot be read is
  counted in neither number; on a `stale` reading (old, failed, or the switcher
  off) `with_room`, `used_up` and `next_alias` are null and `regains_room_at` is
  null, since an old reading says nothing of now. A tool with no seats read has
  no `pool`. The Quota keeper's push that a window of the account in use runs low
  is not sent while another seat would take the turn (its receipt is cancelled,
  "Another seat of the pool has room; the Host moves to it").
- `parent_agent_id` is the agent that created this one (a helper's parent,
  or a fork's source), else `null`. `role` is `agent`, `helper` or `janitor`.
  `helper_state` is `null` unless `role` is `helper`; then it is `running`,
  `reported` (its report reached the parent, or its own session sat idle
  past `[agents] helper_idle_after_minutes`, 30 by default), `ended-unreported`
  (Rust feature `helper_ended_unreported`, its last turn settled without a report
  and it has no queued or background work), `done` (the parent or the user
  accepted it), `failed` or `abandoned` (the parent was deleted or archived;
  helpers are flagged, never deleted with it). On a Rust Host a `reported`
  helper reads `running` while a turn of its runs (a progress message to its
  parent marks it reported while it works on) and `reported` again once that
  turn is over; an `agent-roster` event (`kind: helper-state`) is sent at
  each such change. `GET /agent-helper-state` answers the same. `done` stays
  `done` while the helper works. With feature `helper_state_below` (Rust
  Host contract 211, issue 936) a helper also reads `running` while some
  helper below it, at any depth, is a working seed: not archived, and at
  work by itself, either reading `running` by its own state (as above, a
  reported helper in a turn counts) or in a turn of its own that runs now
  whatever its own state says (a `done` or `ended-unreported` helper given
  more work keeps reading `done` or `ended-unreported` in its own row). It
  reads its own state again once the last seed below it stops: a `done` helper whose own helper still works reads `running`, then
  `done`. Its own state is not changed (what its parent accepted stays).
  The lift passes up every maker of a seed's line, archived makers and
  makers that are no helpers included: a seed below an archived helper
  still lifts the helpers above that archived one. An archived helper's own
  work is no seed: it lifts no helper above it. It keeps its own
  `helper_state` in its row and opens by its session. When a helper starts,
  stops, is archived or restored, each helper up its line that is not at
  work itself gets an `agent-roster` event (`kind: helper-state`) of its
  own, after the helper's, up to and including the first maker that is a
  seed itself. A turn of a helper that does not read `running` by its own
  state starting or ending is told the same way: a `helper-state` event
  about it (its own `fields` unchanged, its maker's `parent` fields
  moved), then the helpers above it. `child_count` counts the agents whose
  parent is this one and `running_children` those whose rows read
  `running` or that are helpers in a turn of their own now. Both count
  direct children only, archived ones included, as before this feature: a
  direct child that is archived and reads `running` is counted in its
  maker's `running_children` (and `background_jobs.sub_agents`,
  `latest_state` `background`) though it lifts no helper above it. Nest helpers under their parent; a done helper is archived
  after the grace period (`[agents] helper_archive_grace_hours`, 24 by
  default). `agent-roster` with `kind: "helper-state"` asks for a refetch; on
  a Host with feature `roster_fields` it carries the helper's and its
  parent's changed fields instead ([below](#one-agents-change-in-its-roster-event-and-one-agents-row-features-roster_fields-and-agent_row-rust-host-contracts-182-and-183)).
- `background_jobs` separates the two kinds of work that keep an agent busy
  after its turn ends. `sub_agents` is the number of its helper agents still
  `running` (the same number as `running_children`). `count` is the number
  of active background processes: jobs that are not the watcher job
  `clarp-sub-agent --clarp-agent` registers for a helper (kind `sub-agent`
  whose `detail` or `metadata.helper_session` names one of this agent's
  helpers), so a helper is never counted twice. Either makes `latest_state`
  `background`. Show the numbers from `background_jobs` (a badge);
  `status_text` does not repeat them. When the agent has set no status of
  its own it describes the activity instead: one running helper as
  "slice5-helper: running tests" (the helper's own status, else its latest
  activity summary), several as a roll-up such as "3 working, 1 waiting"
  (`working`, `waiting`, `idle` from each helper's latest state), and a
  process by its latest progress line or title ("CI: build 3/10", the most
  recently active job when there are several). Helpers and a process are
  joined with " · ". Only a process with neither title nor progress falls
  back to a bare "1 background process". Before Host contract 16 `count`
  included the mirror jobs and `sub_agents` counted jobs of kind
  `sub-agent`.
- There is no `/sessions` in this layer. The list of chats is
  `agents[].session` filtered by `archived_at == null`.

#### Archived agents: `GET /agents/archived`

The agents `include_archived=0` leaves out, a page at a time, for an archive
screen. `limit` is a whole number from 1 to 200 written in plain digits
without a leading zero (default 50); `cursor` is the `next_cursor` of the
previous page.

```json
{
  "agents": [ { "…": "the same row as in /agents/snapshot", "archived_at": 1756800000000 } ],
  "next_cursor": "<opaque, null on the last page>",
  "total": 1019
}
```

Rows are in the order most recently archived first. A request without a
cursor asks for a current listing: the Host builds every archived agent's
row and holds that listing for five minutes. A request with a cursor is cut
from the listing the Host holds at that moment, without building anything,
whichever client's first page built it. So the Host builds once per first
page, not once per page, however many clients page at the same time.

A cursor names a place in the order (the last agent of the page before), not
an offset and not a listing. A walk therefore goes on from the same place
when the held listing has been replaced by another client's first page, when
it has expired (the Host builds a new one for that page) and after a Host
restart. What a walk returns:

- A later page shows the listing the Host holds when the page is asked, and
  that listing can be up to five minutes old. Its rows are as they were when
  it was built: an agent restored since then is still returned, with the
  `archived_at` it had; an agent archived since then is not in it; an agent
  restored and archived again is still at its old place with its old
  `archived_at`. Only a first page, any client's, or the five minutes bring
  a current listing.
- No agent is returned twice.
- An agent that is archived for the whole walk is not missed.
- `total` is the number of agents in the listing that answered the page, so
  it can differ from one page to the next.

Start again without a cursor for a current listing.

What a first page costs the Host: it builds every archived agent's row,
which is the work `include_archived=0` saves a connect, and the Host builds
one snapshot or listing at a time, so every snapshot request, with or
without `include_archived=0`, waits while that build runs. Ask for a first
page when the user opens the archive, not on connect and not on a timer.

A `limit` that is not 1 to 200 written that way (`0`, `201`, `007`, `+5`,
`5.0`), or a cursor the Host did not issue, is
`400 {"error": "invalid archived agents query"}`; an empty value counts as
absent. A cursor is good for the Host build that issued it: after a Host
update it can be refused, so on a 400 start again without a cursor. A Host
without the feature answers 404; read the archived rows from the full
snapshot there.

### 2. Load a chat: `GET /log`

```
GET /log?session=rachel&limit=100
GET /log?session=rachel&limit=100&after_revision=812
GET /log?session=rachel&limit=100&before=<message_id>
GET /log?…&include_automated=0&include_tool_details=0
```

| Parameter | Meaning |
|---|---|
| `session` | required |
| `limit` | 1–5000, default 100 |
| *(none of the below)* | **Tail snapshot**: the newest `limit` messages in display order. |
| `after_revision=N` | **Delta**: every message whose `revision > N`, ascending by revision. Includes messages that changed, not only new ones. |
| `before=<message_id>` | **Older history**: the `limit` messages older than that message. An older page may hold again a row the newer page had: merge by `id` (rules below). |
| `include_automated=0` | Hide heartbeat, leader, and watcher traffic. |
| `include_tool_details=0` | Collapse tool cards to one summary card per message; fetch `/message-tool-details?session=&message_id=` on demand. |
| `coordination=auto\|hide\|show` | Feature `hidden_coordination`: leave coordination between agents out (`hide`), keep it (`show`), or follow the chat's setting (`auto`). Absent: every row, as before. |
| `view=conversation\|session` | Feature `chat_view`: `conversation` returns only the rows of the conversation view (before the page limit) and echoes `view`; `session`, or absent, returns every row as before. |
| `coordination_read=show\|hide` | With `coordination` on a delta: the `visibility` the client's cache was read under. When it differs from the answer's, the answer says `replace_required: true`. |

Response:

```json
{
  "conversation_id": "…",
  "turns": [
    {
      "id": "u-<client_msg_id>  |  <server id>",
      "role": "user | assistant",
      "text": "…",
      "timestamp": "2026-09-02T05:41:00.123Z",
      "revision": 812,
      "kind": null,
      "tool_name": null,
      "tools": [ … ],
      "display_cells": [ … ],
      "origin": "user | agent | heartbeat | leader_tick | watcher | schedule",
      "sender_agent_id": null, "sender_name": null, "sender_session": null,
      "reply_to_agent_id": null, "reply_to_name": null, "reply_to_session": null,
      "automation_kind": null,
      "audience": "user | agents",
      "read_into": { "trace_id": "…", "turn": 41, "at": "start | steer" }
    }
  ],
  "latest_revision": 812,
  "has_more": false,
  "replace_required": false,
  "missing": false,
  "latest_ts": "…", "cwd": "…", "file": "…", "includes_automated": true
}
```

Rules:

- **Identity is `id`.** Two turns with the same `id` are the same message; the
  one with the higher `revision` wins. Never match messages by text or position.
- **A user message's `id` is `u-` + the `client_msg_id` the client sent.** So
  the optimistic bubble the client paints and the durable row the server files
  have the same id, and confirmation is an id lookup.
- **Any other `id` is opaque.** The Host's own ids come in forms (`live-…` for
  a row a turn streamed into, and for the first block of a provider message the
  import stores under the same id; `blk-…` for that message's later blocks;
  `msg-…` for a line without a provider message id, which follows its position
  in the transcript), but a client never parses them: compare ids for equality
  only. A row of a provider message keeps its id when the transcript's lines
  shift; a positional `msg-` id changes with its line's position.
- **The spoken part is not the written body.** An assistant row's `text` keeps its voice
  markup. What it marks with `<speak>…</speak>` is the part said aloud (the Host makes it a clip
  where speech is set up). An app shows it as a separate spoken block, apart from the written
  body (iOS: unfolded and foldable, with replay; Android may draw a spoken summary row, for a
  long reply), or leaves it out (the desktop). The written body is the text outside the
  `<speak>` blocks, with the voice's own markup (`<vox>`, `<break>`, emotion tags) taken out. A
  row with nothing written has its spoken words as its answer.
- **A row's text comes before its tools.** An assistant row's `text` is what the agent wrote, and
  its `tools` (and `display_cells`) the calls its message made, in the order it made them: draw
  the text first, then the calls, while the turn runs and once it is settled alike. A message
  that wrote, called a tool and wrote again (Claude, text and `tool_use` blocks in one message)
  is one row on the Rust Host: its `text` holds all its words, the blocks joined by a blank line,
  and its `tools` its calls. Where between the words a call stood is not kept, so it is drawn
  after them; the live turn shows the message's item before its call's item too. A row imported
  from a transcript is split at the message's blocks (`blk-…` rows, above), so there the rows
  stand in the order the agent wrote them.
- **The other agents a row names are the roster's.** The other agents a row
  names (`sender_name` and `sender_session` by `sender_agent_id`,
  `reply_to_name` and `reply_to_session` by `reply_to_agent_id`) are the
  roster's at the moment of reading. They change without the row's revision
  moving: a follower learns of a rename or a removal from the roster's events,
  not from the row. A removed or archived agent is named as it was last, until
  a new agent is created under the removed one's session name: the new agent
  takes over its id, and the old rows then carry the new name.
- **`latest_revision` is the cursor.** Store it with the conversation and pass
  it back as `after_revision` on the next delta. After a delta, set the cursor
  to the response's `latest_revision`, which never exceeds the rows actually
  returned (when `has_more` is true the server holds the cursor back so the
  next call continues the backlog).
- **A goal's check-in is the Host's own (Rust Host contract 163, feature
  `goal_wake_quiet`).** The message a durable goal wakes its agent with is an automated row:
  `automated` true, `automation_kind` `goal` and the text "Goal check-in" in place of the
  prompt, which only the agent's tool reads. Its queue item reads the same, and it cannot be
  reworded. What the agent answers in that turn is an ordinary reply. An agent's check-ins
  among its newest rows that were written before its Host showed them so are sent once more,
  at a newer revision, so a delta gives an app that holds one the row as it is now, to replace
  where it stands; one the app does not hold belongs where its timestamp puts it.
- **A turn on another model provider than its agent's is a failure of its own (Rust Host
  contract 170, feature `codex_own_provider`).** The kind `provider_mismatch`: see
  [Agent lifecycle](#8-agent-lifecycle). It is never tried again.
- **A turn ended from outside the Host is a failure of its own (Rust Host contract 190,
  feature `ended_from_outside`).** The Host stops a turn through its shim, never by a signal.
  When a signal from outside the Host (an operator's `kill`, a service manager) ends a turn's
  process and the Host was not asked to stop it, the turn fails with the kind
  `ended_from_outside` (`agent-state` `detail.reason`), and its reason is "The turn's process
  was ended from outside (SIGTERM)", naming the signal, in place of what the tool wrote as it
  was ended (Claude Code's "claude reported an error", an OpenCode turn's `interrupted`). Only a
  failure that says nothing more than that the process went is replaced, also a `connection` or
  `timeout` (what a killed tool prints as its pipes close): a kill is not retried as a network
  that dropped. One about the account (`usage_limit`, `auth`, …) keeps its kind, so its account
  switch still happens. It is never tried again, and it is not counted against the agent's backend. A
  Stop through the Host still ends the turn as `interrupted`. A turn on a kept lane (the chat
  lanes, the Codex goal lane) is not covered yet (issue 850).
- **A conversation too long for its model is a failure of its own (Rust Host contract 166,
  feature `prompt_too_long`).** Such a turn fails with the kind `prompt_too_long`, and its
  reason is "This conversation is too long for the model. Compact it or start a new one",
  with the tool's own words after it. It is never tried again and waits for no account.
  Before contract 166 it was `runner_exit`.
- **A turn's end says why it did not complete (Rust Host contract 162, feature
  `turn_end_reason`).** The row that closes a turn carries `turn` (`turn_id`, `status`,
  `started_at_ms`, `ended_at_ms`, `worked_ms`, `tool_count`). When `status` is not
  `completed`, `turn.reason` is the Host's own sentence of why it ended: the failure as its
  user is told it, who stopped it and why, what interrupted it, or that a newer message's
  turn replaced it. It is absent on a completed turn and on ends written before contract
  162. It adds no row: an automated turn that fails stays quiet in the chat.
  From Rust Host contract 191 (feature `failure_kind`), a turn whose `status` is `failed`
  also carries `turn.kind`: its failure's kind, the word `agent-state` `detail.reason` says
  (`ended_from_outside`, `usage_limit`, `auth`, `connection`, `prompt_too_long`, ...). The row
  that says why it failed (origin `system`, id `marker-<message id>`) carries the same word as
  `failure_kind`; its own `kind`, the sort of row, is unchanged. Key a style on these rather
  than on the words: a turn ended from outside the Host (`ended_from_outside`) is no failure of
  the agent's tool. They are absent where the Host keeps no kind (a turn that did not fail, a
  message that was never run) and on rows written before contract 191.
- **Pages read back with `before` can share rows; merge them by `id`.** A page holds each
  row once, with its newest version, at its place in the conversation. A row that was written
  again after its place (a tool call that ended after later rows were written, a row the Host
  updated) can come again on the older page read with `before`, with the same or a lower
  `revision`. Merge pages by `id` and keep the higher `revision`, as for any two copies of a
  row: a row two pages hold is one row, never shown or counted twice (issue 730).
- **`has_more`** on a tail snapshot or an older-history page means older
  messages exist before the first one returned. On a delta it means more
  changed messages exist after the last one returned; call again.
- **`replace_required: true`** on a delta means the server cannot express the
  change as a delta (the conversation was rebuilt or rewritten). Discard the
  cached chat and load a tail snapshot.
- **`conversation_id`** changing between two responses for the same session
  means a genuinely new conversation: the agent was reset, or it is a new agent.
  Discard the cached chat. A relaunch of the backend CLI or a conversation fork
  never changes it (Rust Host contract 153; before that, and on the Python Host, a
  relaunch could). A Host may keep the id across a reset and say so with
  `replace_required` instead; either way, drop the cache and reload the tail.
- **Every row carries `conversation_id` and `session_id` (Rust Host contract 153,
  feature `conversation_fork`).** `conversation_id` is the agent's, the same value as
  the response's. `session_id` is the backend session that produced the row: the agent's
  own, or its conversation fork's (below). It is absent where the Host does not know it
  (rows written before its tool named a session, rows brought from another Host).
- **Conversation forks (feature `conversation_fork`, Rust Host contract 153, issue 718).**
  In Conversation view, an agent the owner names in the Host's `[conversation_forks]
  agents` setting answers a message of the user's at once while its own session works on
  a turn whose audience is agents: the Host copies the agent's Claude Code session, and
  that copy (the fork) answers in the same chat. Apps draw nothing new unless both the
  feature is listed in `/server-info` and the agent's row in `/agents/snapshot` has
  `conversation_fork: true` (the setting allows that agent to fork).
  - `/log?session=X` returns the fork's rows in the main chat's order, as ordinary rows
    with `audience: "user"`; their `session_id` is the fork's, for every row of a turn the
    fork answered (the user's message included). The fork never appears as a chat or
    roster entry of its own.
  - `/live?session=X` while a fork's turn runs: `turn` and `items` are the fork's turn,
    which is what the user talks to. The agent's own turn is told beside it in
    `main_turn`: `{turn_id, audience, status, started_at_ms, tool_count, activity}`, where
    `activity` has only `state` and, for a tool, `tool.name` (no headline); `null` when the
    agent's own turn is not running. Without a fork's turn, `main_turn` is absent.
  - On the live event stream, changes of the agent's own turn go out as the op
    `{op: "main_turn", conv, main_turn}` (the same object, or `null` when it is no longer
    running or the fork's turn has ended); a reducer that does not know the op leaves it
    alone. The fork's turn and the agent's own are shown from two numberings of events: when
    one takes over from the other, the next event is numbered past what a client holds, so
    it fetches `/live` again. Neither turn is ended for the other.
  - `POST /stop` for the session stops the fork's turn when one runs, in one step, and
    leaves the agent's own turn and its queue as they are (`queue_paused: false`). To stop
    the agent's own turn then, send `target: "main"` in the body. A fork's turn the user
    stopped ends as `interrupted`. `clarp-admin stop` always stops the agent's own turn.
  - Further messages of the user's before the merge go to the same fork. The merge note,
    which tells the agent's own session what the fork was asked, said and did when its next
    turn begins, is the Host's alone: apps show nothing for it.
  - A fork that cannot start, or fails before it answers, loses no row: the user's message
    stays a normal queued message and runs as it would have without a fork. A Stop of a
    fork that has not begun to answer settles its message as stopped; it does not run later.
  - Never two sessions answer the user at once: a message of the user's that arrives while
    the fork's turn runs and the agent's own session is free waits, and the agent's own turn
    for it begins when the fork's turn ends, opening with the note.
  - Known limit: the fork takes the user's message when its first reply or tool call is read.
    If the agent's own turn ends in the moment between the fork's first action and that read
    (or while the Host is away), the message is given back and answered once by the agent's
    own session; the fork's first action (a relay, a note) may then have gone out as well.
- **`missing: true`** with an empty `turns` means the agent has no
  conversation yet. Render it as empty, not as an error.
- **Where a turn's working line goes (feature `live_read_rows`, Rust Host contract 185).** After
  the last row in the live turn's `read_rows` (the messages read into the running turn, oldest
  first; [Live items](live-items.md) §1.4). Where `read_rows` is absent, as before: after the
  turn's own message, before the first row written after the turn began. A message steered into
  a running turn is in `read_rows`, so the working line goes below it; a message that waits for
  the next turn is not, so the working line stays above it. A message read together with the
  turn's own at its start is in `read_rows` from the turn's first `turn` op, marked `start` in
  `read_rows_at` (feature `read_into_at`, Rust Host contract 195), and in no turn does it split
  the work.
- **A message read into another turn says so on its own row (feature `read_into`, Rust Host
  contract 189, issue 845).** A user row whose message was read into a turn other than its own
  (steered into the running turn, or read together with the turn's own message at its start)
  carries `read_into`, an object: `trace_id`, that turn's trace, and `turn`, its number on the
  Host. The trace is the id the live view gives the turn (`GET /live` `turn.turn_id`,
  [Live items](live-items.md) §1.4), which is the `trace_id` of the message the turn began for
  where that message has one. It is the trace and not a row id because that is how the live
  turn names a turn: it says only its `turn_id`. Match `read_into.trace_id` against `GET /live`
  `turn.turn_id`, which always works. Matching it against the `trace_id` of the turn's own
  message row works only where that message has a trace: a message sent without one has
  `trace_id` `""` on its row, while the turn's `turn_id` (and so `read_into.trace_id`) is
  `turn-<id>`. `turn` is the Host's own count of the agent's turns; no other field of a row
  carries it, so match by `trace_id`. The Host writes the row in the same write as the read that joined it, and
  `read_into` is on the row's first revision: a client that fetches `/log` on
  `transcript-updated` before the live `turn` op with `read_rows` arrives already knows the
  row belongs above the turn's working line. From Rust Host contract 195 (feature
  `read_into_at`, issue 859) the object also says how the message was read, as `at`: `start`,
  read together with the turn's own message in the prompt the turn started with (it waited
  behind that message, and the turn took it along), or `steer`, read into the turn as it ran. A
  message read at the start stands above all of the turn's work, as part of what the turn was
  asked: do not split the turn's work at it, neither while it runs nor in history. Splitting a
  turn's work at the user's messages is the client's own (the Host's rows only say how each was
  read): clients split only at messages read as a `steer`. The live turn marks its `read_rows` the same way (`read_rows_at`). Without
  `at` (an older Host), every read row splits as before. Absent on every other row: a message that started
  its own turn, one that waits (it has no row yet), and a message a conversation fork answered
  (the fork's turn is its own). A row keeps `read_into` however that turn ends, also when a
  newer message's turn replaces it (its end's `status` `replaced`): the message was read into
  it, and a row's content changes only with its revision. Rows written before contract 189 carry it too where the Host's
  log holds the join. Place a row whose `read_into.trace_id` is the running turn's `turn_id`
  above that turn's working line, as `read_rows` would. The field is absent, never null, on a
  row that was not read into another turn, so a client tells "not read into" from "an older
  Host" by the feature `read_into` in `/server-info`, not by the rows; without the feature,
  place the row by `read_rows` as before.
- **A message that waits enters the conversation where its turn starts (feature
  `waited_send_order`, Host contract 115).** A user row is written when the
  message reaches the agent: at once for a send that starts a turn or is steered into one; for
  a send that waits (the agent is busy and cannot take it), only by the write that starts its
  own turn. Rows are never moved or re-timed: a row's place is its place for good. Such a row
  carries `sent_at` (ISO, the same form as `timestamp`): the time it was sent; `timestamp` is
  when its turn started, or one millisecond after the row above it where that is later (the
  Rust Host, issue 798: every row is later than the row above it in the conversation, so a
  client that orders rows by `timestamp` draws them in the conversation's order even when the
  answer before it ended in the same millisecond; and the end of the turn before it, which
  gives that turn's last row a new `revision`, comes before it in a delta). `sent_at` is absent
  on every row that did not wait. While it waits the
  message is an item of `GET /turn-queue` (see Queue), not a row. A client may rely on this:
  an accepted message is either a queue item or a row, never both and never neither, because
  the write that starts its turn writes the row and takes the item out of the queue in one
  transaction. A local bubble whose `client_msg_id` is in neither was deleted.
- **Delivery state (feature `send_delivery_state`, Host contract 78).**
  A user row whose current `trace_id` has a launch
  receipt carries `delivery: {state, rev, seq, for: {client_msg_id,
  trace_id}}` with `state` one of `pending_launch` (saved, waiting for
  handoff; a display hint, never permission to retry), `stopped` (stopped
  by the user's Stop before handoff; a send the paused queue still holds is run
  by the resume and then reads `handed_over`) or `handed_over` (handoff recorded,
  outcome unconfirmed; not "started"). `handed_over` is recorded only once
  the prompt can have left: a steer the backend refused before sending
  anything leaves or puts the receipt back at `pending_launch` (new `rev`),
  and the send then runs from the queue (Host contract 103). Absent means unknown, and the whole
  block is omitted when the Host cannot observe the same F4-capable runtime
  process before and after its read. Every response carries
  `delivery_stop_generation` (the page's projection epoch) and
  `delivery_scope {server_id, agent_id, runtime_release, runtime_instance}`.
  Optional parameters, independent of `after_revision`:
  `delivery_since=<seq>&delivery_stop_generation=<G>&delivery_runtime_release=<R>&delivery_runtime_instance=<I>`
  returns `delivery_updates` `[{message_id, delivery}]`, `delivery_cursor`,
  `delivery_more` and `delivery_cursor_expired`; a cursor is valid only with
  the exact epoch and runtime scope it was taken under, so any runtime
  restart resets it. Receipts changed by an older runtime stay unknown. `delivery_since=0` (or `delivery_bootstrap=1`)
  starts a bootstrap pass that fixes `delivery_until` and the epoch on its
  first page and must be continued with
  `delivery_bootstrap=1&delivery_since=<cursor>&delivery_until=<B>&delivery_stop_generation=<G>`
  until `delivery_more` is false. Expired means: reload the chat and
  bootstrap again. A `/send` 200 carries no `delivery`: the client learns it
  only from `GET /log`; every 503 body is unchanged. The fields are served
  only when the Host can bind the answering runtime process to the runtime
  unit's main process with one bounded manager read per `/log` response
  (the runtime reports its pid, start time, boot, cgroup and invocation in an
  internal `attestation` status field); otherwise they are omitted.
- A growing assistant reply appears as one message whose `text` and `revision`
  change on successive deltas. Replace it in place.

Provenance. `origin` says what triggered the row. `sender_*` names the
**author** of an incoming `user` row written by another agent (`origin: agent`);
the assistant row that answers it keeps `sender_*` empty and carries the answered
agent in `reply_to_*`. Render that as a compact "Replying to …" marker, never as
the other agent's message: the current agent wrote it, and nothing forwarded it
onward unless the agent itself sent a message.

Coordination between agents (Host contract 108). `audience` says who a row is
for: `agents` when the turn it belongs to was started by another agent's
message, else `user`. Every row of that turn has it: the incoming prompt, the
live and final rows, and the thinking, tool and reply rows the transcript
import brings in. The user's own word (origin `user` or `oracle`) is never
coordination, whatever sender it names. Otherwise a message is another agent's
when its sender is another agent of this Host, or when it arrived as an agent's
(`origin: agent`) with no sender this Host knows (an agent of a peer Host); a
message an agent sends itself is not. A send made from an agent's own turn is
that agent's, whatever origin it claims, and so is a peer Host's (it names itself with `X-Clarp-Peer`, which only the Hosts' own peer senders set and the relay never forwards); addressed to itself it is the agent waking itself (`origin: automation`). A send that names a sender and no origin is an agent's message (`origin: agent`), as it always was. The mark is the flag, and the Host sets it: it reads it from the turn's
trace, never from a row's `origin`, and no sender can set or clear it. An agent
never hides anything by its own say-so. It can only show something, by an
explicit act addressed to the user: a note (`POST /agent-notes`), a decision
card or an artifact, each shown whatever turn made it. A coordination turn the
user steps into (a message of theirs steered into it while it runs) is `user`
from then on: its rows get new revisions, so a delta carries them again, and it
never goes back to `agents`, except on a Rust Host from contract 164 (feature
`turn_audience_returns`): a note that answers the user there gives the rest of the turn back
to the agents, and a later message of the user's makes it `user` again ([Live
items](live-items.md)). An agent's message steered into a turn the user
started is a row of its own trace and is the only row marked. A turn that holds the user's own word is never `agents`, whatever arrives in it. `POST /send` refuses (409) a `trace_id` that already belongs to another message (an admission, a queued send, a turn or a row) unless the request is a retry of that very message: the same `client_msg_id`, sender and origin. Rows from before
contract 108 are `user`. An agent that cannot leave a note (its backend gives its turns no turn token) is never hidden: its coordination turns read `user`, whatever the setting, and a turn marked while it could leave no note stays shown after it moves to a backend that can. Until feature `hidden_coordination` is advertised

**Hidden coordination (feature `hidden_coordination`).** Under `coordination=hide`, or `auto`
on a chat whose effective setting is `hide`, the rows of a turn that is `agents` are left out
before the page limit: a page of N is N rows the user sees, and older pages page past them.
A note is never left out, and neither are the turns of an agent that cannot leave a note.
Nor is a relay of the user's words by the owner's front desk (a message from the verified own
turn of a session in `[agents] front_desk_sessions`): its turn reads `user`, and steered into a
turn that is `agents` it makes that turn `user` from then on, as the user's own message does.
Every answer to a request with `coordination` (the newest page, each older page, each delta)
echoes the policy it was read under: `coordination: {hidden, source, visibility}`, with
`source` one of `global`, `chat`, `request`, and on a Rust Host `helper` (a helper's own chat
with no choice of its own, which shows coordination whatever the Host's choice is). A visible row that follows rows left out carries
`hidden_before: {messages, exchanges, agents: [{agent_id, name}], capped}`. The count runs from
the previous visible row of the chat, not of the page, so a run is counted once, on the same
row, however the pages fall. A tail page or a delta carries `hidden_after` (same shape) for the
rows left out after the newest visible row. A count reads at most 100 messages (or 400 rows of
any kind) of its run, nearest its row (`hidden_after`: nearest the newest visible row), and
says `capped: true` when another message of the run lies beyond them: draw it as "100+
messages between agents". A run of exactly 100 messages is not capped. `messages`, `exchanges`
and `agents` are then what those first rows hold, not the whole run; a page never waits on
counting a long run. `capped` is `false` on a count that holds the whole run. Hidden rows still move the revision: a delta that holds only
hidden rows answers no rows and the new `latest_revision`. To show a hidden run, read the chat
again with `coordination=show` for that visit; its rows come with `audience: agents`.

Client rules: keep a cached transcript with the echo it was read under, and send its
`visibility` as `coordination_read` on deltas; `replace_required` then reloads it when the
setting changed, here or on another device (a change writes nothing to the conversation).
Start the same reload for an open chat when the agent's `coordination_visibility` in the
snapshot or an `agent-roster` event differs from what it was read under. A page read with
`coordination=show` for one visit is never written to the cache.

Live rows follow the same rule (both apps). Under an effective `hide`, a live turn whose
`audience` is `agents` (the `/live` `turn` op) is not drawn; the chat's working line may still
name the agent the turn works with. A live note, decision card or artifact is always drawn, and
a turn whose `audience` is `user` is drawn as before. When a `turn` op changes an open turn's
`audience` to `user` (the user stepped into it), draw it from then on.

**A chat list's preview is the written part.** `last_message` and `last_completed_message` are
the newest row the chat shows, on one line, cut at 80 characters, built from its written part,
the text outside its `<speak>` blocks (see "The spoken part is not the written body" under
`GET /log`); from its spoken words only where nothing is written. The push notification and the
`user-notification` event's `preview` keep the spoken form where there is one.

**What a chat list shows of it (feature `coordination_working_state`).** The snapshot follows
the same rule as `/log` with `coordination=auto`: in a chat whose effective
`coordination_visibility` is `hide`, `last_message`, `last_completed_message`,
`last_message_id` and the chat's place in the list come from the newest row that chat shows
(sought among its newest 200; none: an empty preview), never from a hidden coordination row.
Every agent row carries `working_audience` (`user`, `agents`, or `null` when idle) and
`working_with` (`{agent_id, name}` of the agent whose message started the running turn, or
`null`), so a client that connects mid-turn can say "Working with <Name>". The audience is the
one `/log` gives the turn's rows: a turn of an agent that cannot leave a note reads `user` (and
`working_with` is `null`), as its rows do; every working
`agent-state` carries the turn's `audience`, `sender_agent_id` and `sender_name`, not only the
first one. While such a chat runs a coordination turn, its row's `activity` and
`live_activity`, the `agent-activity` and `agent-state` events of that turn (its `detail` keeps
only `trace_id`, `phase` and the words) and the agents-working push say "Working with <Name>"
and carry no tool, input, label or reasoning title of that turn. A turn waiting for an account
still says so (`account_recovery` is kept). A parent's `status_text` that describes a running
helper follows the helper's setting the same way ("<helper>: Working with <Name>"). The agent's own `status_text` is not veiled: like a
note, it is what the agent chose to tell the user. Under `show` nothing is veiled.

A **note** is an agent's words to the user from its own turn:
`role: assistant`, `kind: "note"`, `origin: "note"`, no `sender_*`,
`audience: user`, carrying the calling turn's `trace_id`. Draw it as the
agent's reply. It is always shown and notifies on its own (`user-notification`
reason `agent-note`); it is not spoken.

Display cells. `display_cells` are backend-neutral activity rows that the
parser has already rendered:

```json
{"id": "…", "kind": "command | patch | exploration | web_search | subagents | …",
 "title": "…", "summary": "…", "status": "running | ok | error | recorded",
 "lines": [{"label": "Task", "text": "…", "kind": "detail | muted | status | output | …"}]}
```

When a turn has cells, `/log` keeps only its edit-shaped `tools` (`Edit`,
`MultiEdit`, `Write`), because the cells already carry the rest. With
`include_tool_details=0` each cell is cut down to `id`, `kind`, `title`,
`summary`, `status`, `ephemeral` and `detail_count`.

Sub-agent cells (`kind: "subagents"`) come from two backends:

- **Codex** (`codex_transcript.py`): one cell per `spawn_agent`,
  `send_input`, `wait_agent`, `resume_agent` and `close_agent` call or
  collab event. The title says what happened ("Spawned agent", "Finished
  waiting"), the summary names the agent (`nickname [role]`), and the lines
  carry the task, thread ids and each agent's status.
- **Claude** (`claude_transcript.py`): one cell per built-in `Agent` (formerly
  `Task`) tool call, in place of a tool card. `id` is the tool_use id and
  `summary` is the call's description. `status` is `running` until the call
  settles: a foreground call settles on its tool result, and a background one
  on the `<task-notification>` Claude writes when the sub-agent stops. Then
  `status` becomes `ok` (completed) or `error` (failed, killed or stopped).
  The title follows the status: "Running agent", "Agent finished",
  "Agent failed" or "Agent stopped". The lines are `Task` (the prompt,
  shortened), `Type`, `Mode` (`Foreground` or `Background`), `Result` or
  `Status`, `Usage` (tool calls and duration, foreground only) and
  `Transcript`. The cell also carries these fields:

  ```json
  {"ephemeral": true, "description": "Map the auth flow",
   "subagent_type": "Explore", "background": true, "agent_id": "a1dac2d0…",
   "transcript_path": "/home/…/.claude/projects/<project>/<parent-id>/subagents/agent-a1dac2d0….jsonl"}
  ```

  `ephemeral: true` means the sub-agent runs inside the parent's Claude
  process and dies with it, for example when Clarp restarts the session
  after a usage limit. Label these so they are not mistaken for detached
  Clarp helpers, which survive restarts. A cell whose parent died stays
  `running`, because no notification ever arrives. `transcript_path` is the
  sub-agent's own transcript, found through the `toolUseId` in its
  `.meta.json` or through its agent id, and is empty when the file does not
  exist. The Host does not import sub-agent transcripts as conversations.
  They appear only as these cells.

#### Conversation and session views

Rust Host feature `chat_view` (issue 702, contract 145). Every `/log` row carries `view`,
`conversation` or `session`, beside `audience`:

- `conversation`, in a turn the user sees (`audience` `user`): the user's own message (a user
  row of origin `user` or `oracle`); an agent's note (`kind` `note`: `POST /agent-notes`,
  `clarp-admin tell-user`); a row the Host writes for the user (origin `system`); a turn's
  final reply; an assistant text row that no known turn wrote (`trace_id` empty) whose `phase`
  is `final`.
- `session`: everything else: assistant text in between (commentary), tool rows, prompts the
  Host or another agent sent (schedules, wakes, delivered answers, another agent's message), and
  every row of a turn with `audience` `agents`.

A helper's chat (an agent whose `role` is `helper`) is the exception (feature
`helper_conversation`, contract 175; an older Host tags these turns `session`): a turn another
agent began is that chat's conversation, whichever agent sent the message (its parent, a peer, or
another agent's message read into a running turn). Its prompt (a user row of origin `agent`) is
`conversation`, and its answers anchor by the rules below exactly as a user's turn's do, with
`session_rows`; its tool rows and commentary stay `session`. The turn's `audience` stays `agents`,
and in a helper's chat `view=conversation` does not leave such turns out as coordination. A turn
the Host began by itself for the agents (a self-prompt, a scheduled wake, a goal's continuation)
is not one another agent began: its answers stay `session` in a helper's chat too. A chat is a
helper's from the first time it is read as one, and stays one when the agent's role changes
afterwards (a relaunch as an agent, a janitor), so a row that entered its Conversation view never
leaves it: in every read, also the whole log, and with the helper's default coordination
visibility (`show`, source `helper`) under a global `hide`. Agent turns from before the agent became a helper join its Conversation view then. A helper's chat that moved to
this Host keeps them too: a prompt it brought along (an imported user row of origin `agent`) is
`conversation` in it, and a chat that is or was a helper's says so in its row of
`GET /agents/snapshot` (`helper_chat: true`, present only then, for a helper's own chat as well; feature `helper_chat`, contract 177), which a move takes along, so it
stays a helper's chat on the new Host whatever the agent's role is.
Every other chat keeps agent turns out of the Conversation view as above, and `view=session` is
unchanged.

The conversation view only grows (feature `conversation_view_grows`, contract 174): a row that
has entered `view=conversation` never leaves it, so a client that reads only that view never has
to remove a row. A turn's **answers** enter it as the turn runs. An assistant text row (words,
no tool name, not a note) whose message called no tools is `session` while what it is can still
change, and enters once it can no longer: when the turn's next row is other words, when a
message is read into the running turn (steering: any message read into it, the user's, another
agent's or a relayed one, but not one the agent's conversation fork read), or when the turn
ends. If work comes next (a tool call, or a plan the tool changes; one it tells again with the
same steps, as Codex closes its plan after its last words, is no work), the words were said along
the way (`phase` `commentary`) and do not enter as an answer. Words whose own message called
tools announced work: they never enter as an answer, and whatever comes next, other words
included, makes them `commentary` in `/log` as the live turn shows them from when their tool
began (issue 836; rows written before keep the phase they have). While the turn runs, words
nothing has decided yet are `commentary` in `/log` too, as the live turn shows them (issue 858):
a reply such as "OK" before a tool call is never `final` in a chat read in the middle of the
turn. When they are decided (the next words, a message read into the turn, or the turn's end
make them an answer) the row is given again with a new revision and `phase` `final`; when work
comes next they stay `commentary`. A plan counts as work from contract
174 on: a Codex turn written before it whose words came before a plan and then more words has
the first words as an answer too. Each message the turn answers keeps
its answer, also one given before a follow-up was read into the turn; two replies with no work
between them are both answers. When the turn ends (settles; a turn a follow-up replaced has
none), what came after its last answer is settled: its newest words enter as the turn's last
anchor, also when work followed them (a turn that ended on words along the way shows those, with
`phase` `final`: the answer of its turn, as the live turn showed it at its end),
else its last note or user prompt; if nothing after the last answer was said, the last answer
counts that work. An anchor carries `session_rows`, how many of the turn's rows since the anchor
before it the conversation view leaves out (with the rows of a message that had no answer of its
own), so a client offers "Show work" there and opens that turn in the session view. A row is
given again, with a new revision, when it enters or its count grows: the row or the end that
decided it brings it, also to a delta (`after_revision`) and to a reader of `view=conversation`
alone, so a row a client holds as `session` arrives again as `conversation`; never the other
way round. The Rust Host derives the anchors and their revisions from its turn records, also for
turns written before contract 174: on a Host that lists `conversation_view_grows` for the first
time, turns already read gain answers whose revisions lie below a client's cursor, so a client
drops what it holds of a conversation view once, and reads it anew.

`GET /log?view=conversation` returns only `conversation` rows, filtered before the page limit,
for a snapshot, a delta and an older page alike, and echoes `view`. With `view=session`, or
without `view`, every row comes as before. The two combine with `coordination` and
`include_automated`.

The agent's choice is kept on the Host: every snapshot agent row carries `chat_view`
(`conversation` or `session`, default `session`). `POST /agent-chat-view {session, chat_view}`
stores it and answers `{ok: true, session, chat_view}`, and broadcasts `agent-roster` with
`kind: chat_view`, `session` and `chat_view`. An agent's own turn or a peer Host is refused
`403 agents_may_not`; another value is `400`. A client may still override the view locally.
In conversation view, the brief the Host adds to each of the agent's turns says that its final
reply and its posts reach the user and its text in between does not.

#### Moving an agent to another backend

Rust Host feature `agent_backend_transit` (issue 720, contract 158). An agent moves to another
tool (`claude`, `codex`, `agy`, `grok`, `opencode`, `agy-acp` with feature
`backend_agy_acp`, and `muse` with feature `agent_backend_transit_muse`, contract 229) and
keeps its conversation.

**What can be chosen.** `GET /agent-model-options?session=S` carries, on each tool's row
(`providers.<backend>`), `available` (bool) and, when false, `unavailable_reason`, one of
`not_installed` (the tool is missing on this Host), `signed_out` (no login file), `usage_limit`
(with `until_ms` when the Host knows the reset), `not_supported` (a tool an agent cannot be moved
to: `deepseek`; before contract 229 also `muse`) or `error` (with `unavailable_detail`). `until_ms` and
`unavailable_detail` are null otherwise. Each model has `default` (bool): the model the tool
runs when none is named (the owner's configured default where it is listed, else the first).
When the tool itself listed which models its login runs (the row's `source.kind` is
`cli_probe`, as Codex does), only those are listed: the bundled catalogue's other models, which
that login may not run, are left out, and `POST /agent-transit` refuses them as
`unknown_model`. A row whose tool was only seen running one model (`cli_cache`, Claude Code)
keeps the catalogue's models beside it.

**Start.** `POST /agent-transit {session, backend, model, effort?, request_id}` answers
`202 {transit_id}`. The same `request_id` for the same agent answers the same `transit_id`
and starts nothing. `model` is an id the tool's row lists (`""`: the tool's default). `effort`
absent keeps the agent's effort where the target takes it. Refusals, after which nothing has
started: `400 {error: "unknown_backend" | "unknown_model" | "same_backend_and_model"}`,
`400 {error: "backend_unavailable", reason, until_ms?, unavailable_detail?}`,
`400 {error: "invalid effort for backend", valid_efforts}`, `409 {error: "turn_running"}`,
`409 {error: "messages_waiting"}`, `409 {error: "transit_running"}`, `404` for no such agent.

From contract 202 (`agent_backend_transit_queue`), a change to another backend can start during
a turn or with messages waiting. The current turn may finish on the source. If it was parked
for an account and no attempt ever reached the tool, its same message can wait for the target
instead. The Host holds starts from the mailbox until Transit ends. On success it releases the
mailbox to the chosen backend. On a failed carry it releases it to the source. The ordinary
ordering and the user's Stop pause still apply. The two busy refusals remain for a same-backend
model or effort change. A Host restart before cutover abandons the pending switch and leaves
the mailbox with its source.

With `agent_backend_transit_account_wait` (contract 203), a turn already parked for provider
capacity can switch without waiting for the source account. Its recorded work is carried,
and the same turn continues on the target before the mailbox starts. A failed carry leaves
the turn waiting on the source account.

With `agent_backend_transit_checkpoint` (contract 204), a quiet active Claude attempt can be
checkpointed. The Host verifies the complete held spool and the native transcript for
absence of provider work, then requires the source exit receipt before starting an attempt
on the target. An attempt that has emitted output or used a tool waits for its ordinary
handoff boundary.

With `agent_backend_transit_recorded_checkpoint` (contract 205), finalized output and
completed Claude Read, Glob and Grep results can be checkpointed too. The actor must have
committed the whole held spool to the Host journal, with progress matching the native
transcript. Pending results, incomplete output, and other tools defer to the ordinary
handoff boundary.

**Progress.** The event `agent-transit` `{agent_id, session, transit_id, backend, model, phase,
error, previous_backend, previous_model, carried}`; `phase` is `reading`, `translating`,
`registering`, `switching`, then `done` or `failed`; `error` is text on `failed`, else null.
On `done`, `carried` is `{turns, user, assistant, omitted, summary}` (`omitted`: the oldest
things said that did not fit the target's budget and were not carried as they were; `summary`:
who summarized them, `agent` or `model`, else null; `summary` since contract 161), else null.
On contract 202 and later, `reading` can include waiting for the current turn and a separate
summary reading. A change of the model
alone (same backend) goes straight to `switching` and `done`, with `carried` null.
`GET /agent-transit?session=S&transit_id=T` answers the same object at its latest phase; an
unknown id answers 404. The Host keeps these in memory: after a restart it has forgotten the
finished ones. While a change runs, the agent's snapshot row carries `transit` `{transit_id,
phase, backend, model}`, null otherwise; an `agent-roster` with `kind: agent-transit` is sent
when one begins and when it ends.

**Same store (Rust Host contract 165, feature `backend_agy_acp`).** A move between `agy` and
`agy-acp`, one program with one store of conversations, keeps the tool's own conversation and
carries nothing (only this pair: `deepseek` and `opencode` move as any two tools do): no
summary turn, no record at the head. `reading` and the carrying phases pass at once, `carried`
on `done` is all zeros, and the row reads "Now on <Backend> · <Model>. The same conversation
goes on." The agent's next turn continues that conversation natively (`session/resume` over
ACP, `--conversation` on `agy`). Should the tool no longer have it, that turn finds out: `agy`
by its store (the conversation's file is gone), `agy-acp` by agy's own answer that it does not
know it, which fails that turn ("Antigravity no longer has this conversation") and marks the
conversation. The next turn then begins a new conversation that opens with the Host's record of
the old one, as any move to a tool without a writer does.

**Result.** On `done` the agent's row carries the new `backend`, `model` and `effort`, and the
tool's session changes inside the Host. An agent set to no model (`""`) shows the model that answered last;
after a move it shows none until the new tool's first answer, not the old tool's. `conversation_id` stays: an app keeps its cached chat.
Persona, voice, goals, jobs and history stay. The Host writes one row into the conversation,
`role` `system`, `origin` `system`, `kind` `agent-transit`, in the conversation view:
"Now on <Backend> · <Model>. The conversation came along." (with ", its oldest N turns as a
summary." when some did not fit and were summarized, ", except its oldest N turns." when they
were left out, "its oldest turn" for one), "Now on <Model>." for a model change, or on failure
"Couldn't move to <Backend>: <reason>. Still on <Old backend> · <Old model>." The reason
is in a person's words ("the conversation couldn't be imported into OpenCode", "a turn
started"); what the tool itself said is in the event's `error` and the Host's log. On failure
nothing else changes.

What is carried: the user's words and the agent's answers of each turn of the current
conversation (since the agent was last started again), in order, from the Host's own record,
with the tools the agent used and what they gave back (feature `agent_backend_transit_tools`,
contract 161; a Host without it carries only the text). Claude, Codex, Grok and Muse Code get
a native session written where the tool keeps its sessions; the agent's next turn resumes it.
Claude gets each call as a `tool_use` block and its result as a `tool_result` block, Codex as a
`function_call` and `function_call_output`, Muse Code as its committed call and result
records, Grok as a quoted block after the answer's text
(`[Tool call: <name>]`, `Input:`, `Result:` with each line quoted, `[End of tool call]`).
Antigravity (the Host never opens its database) and OpenCode (whose free models refuse turns
on a session handed to its import) get none: the agent's next turn there begins a new
conversation that opens with the Host's record of the old one, its calls as the same quoted
blocks (its most recent 60,000 bytes for Antigravity, which takes it on its command line).
A call's input and result are each cut past 8 KB, with
a line that says how many bytes were. The Host's record keeps the first 4,000 characters of a
result; for a call made in Claude the whole result is read from Claude Code's own transcript,
and otherwise a shortened one says that the rest was not carried. Attachments come as what the
user's message holds of them, the absolute path of each file, which the agent can open with
its own file tool; a picture a tool returned is named (with its file where the call names one),
never inlined. Not carried: thinking (it holds for the model that thought it; Claude signs its
own), the old tool's compaction summaries, system and developer prompts, and sub-agent
sessions.

How much is carried (contract 161): about 60% of what the target's model takes in, reckoned at
three characters a token (Claude 200,000 tokens, or 1,000,000 for a `[1m]` model; Codex
272,000; Grok 256,000; Antigravity 1,000,000; OpenCode and Muse Code 128,000; a model's `context_tokens` in
the catalogue wins, and for Codex the `model_context_window` its own `config.toml` sets, in the
active profile or at the top, for the model it runs, or for the tool's default). What does not fit is replaced by one summary at the head of what is
carried, written by the agent itself just before the move: one more turn on its old tool,
filed as nobody's message (`origin` trigger `transit-summary`, hidden like any automated turn),
that only reads (the Host's own tools refuse it helpers, jobs and new agents, and Claude Code
refuses it file edits) and is never carried as a turn. Where the agent cannot (its turn fails,
or takes more than four minutes and is stopped), a cheap model writes it from the Host's
record: Claude's Haiku, else Codex. Failing both, the newest part goes under a note that the
older turns were left out. The head says which it is.

`clarp-admin agent transit --session S --backend B [--model M] [--effort E]` starts a change,
waits until it is done or failed, and prints its last state (exit 1 when it failed).

#### Pair conversations: `GET /agent-conversations`

Agent-to-agent exchanges are also readable as one conversation per pair,
independent of direction, retries or renames. Grouping uses stable agent IDs:
`conversation_id` is `pair:<lower agent_id>:<higher agent_id>`.

```
GET /agent-conversations
→ {"conversations": [{"conversation_id": "pair:…:…", "agent_ids": ["…", "…"],
    "participants": [{"agent_id", "session", "name", "avatar_url", "archived"}],
    "title": "C++ Agent & Hugo", "message_count": 4, "latest_revision": 812,
    "latest_activity": 1788750466681,
    "latest_message": {"message_id", "text", "timestamp", "sender_agent_id",
                       "sender_name", "delivery", "revision"}}]}
GET /log?session=pair:…:…&limit=100[&after_revision=N|&before=<message_id>]
```

The pair `/log` shares the ordinary response shape and revision clock. Each turn
carries `sender_*` = the author. A delivered prompt is `role: user`,
`delivery: "sent"`, with `recipient_agent_id`. The recipient's answer is
`role: assistant`, `delivery: "private"`, with `reply_to_*` naming the agent it
answers; it lived only in that agent's own chat. Private user chats with either
agent are never included, and the projection never moves or relays transcript
rows. Sending into a pair conversation is not supported.

### Find a message in any chat: `GET /search` (feature `message_search`, Rust Host contract 196)

`GET /search?q=<words>[&session=<one agent>][&limit=N][&before=<cursor>]` finds the rows of
every conversation the caller may read that have all of the words in `q`, newest first. A Host
that lists `message_search` in `GET /server-info` has it; an older Host answers 404, and a
client then searches only what it has loaded.

- `q`: the words as typed. Each is matched as the start of a word of the row, without case and
  without accents (`pa` finds "på", `møte` finds "møtet", `oslo` finds "Oslofjorden"); `ø` and
  `æ` are letters of their own. Every word must be in the row. Quotes and the search engine's
  own operators are read as plain words. A `q` with no letter or digit is refused, 400 `q is
  required` or `nothing to search for in q`.
- `session`: only that agent's conversation (its session or its id). An agent the Host does not
  have finds nothing.
- `limit`: hits per page, 20 by default, at most 100.
- `before`: the `next_before` of the page before, an opaque string. A cursor that is not one is refused, 400.
- `positions=1` (feature `search_positions`, Rust Host contract 218): with `session`, the answer
  also says where every matching row of that chat stands (below). Without `session` it is
  refused, 400 `positions needs session`; a value other than `1`/`true`/`0`/`false`, 400.

```json
{
  "q": "oslo",
  "hits": [
    {
      "session": "ada-1234", "agent_id": "…", "name": "Ada",
      "message_id": "…", "role": "user",
      "timestamp": "2026-11-25T10:02:03.000Z", "revision": 52428800,
      "snippet": "…Shall we meet in Oslo on Friday?",
      "parts": [{"text": "…Shall we meet in ", "match": false},
                {"text": "Oslo", "match": true},
                {"text": " on Friday?", "match": false}]
    }
  ],
  "next_before": "1807402480000000",
  "partial": false
}
```

- `message_id` is the row's `id` in `GET /log` of that `session`: open the chat and scroll to
  it (page back with `before` until it is loaded).
- `role` is `user` or `assistant` (an agent's note is `assistant`). The rows searched are what
  a person or an agent said: messages, replies and notes, also those an agent brought from
  another Host. Tool cards and the Host's notices are not searched. A reply still being written
  is found once it has settled, within a few seconds.
- `snippet` is the matching stretch of the row, `…` where it was cut; `parts` is the same text
  in pieces, each matched word its own piece with `match: true`. Draw `parts`: no offsets to
  count.
- `next_before` is `null` on the last page.
- `partial: true`: the Host is still reading older history into its index (after an update
  that brings search, or after its index was thrown away). What it has read is answered; older
  rows of an agent may be missing. Ask again later for the rest.

**One chat's matches, for a search bar in the chat** (feature `search_positions`, Rust Host
contract 218). A search with `session` also answers `total`, the number of rows of that chat
that match (0 for an agent the Host does not have or that moved to another Host). A `session`
the reader may not read is refused as before, 403 `bound_conversation`, with no count. With
`positions=1` it also answers where each one stands:

```json
{
  "q": "oslo", "hits": [ … ], "next_before": "…", "partial": false,
  "total": 7,
  "positions": [
    {"message_id": "…", "revision": 52428800, "timestamp": "2026-11-25T10:02:03.000Z"}
  ],
  "positions_truncated": false
}
```

- `positions` lists every matching row of that chat in chat order, oldest first, at most 2000;
  beyond that the newest 2000 are kept and `positions_truncated` is `true` (`total` still counts
  them all). `message_id` is the row's `id` in `GET /log`; `revision` and `timestamp` are the
  hit's own, as in `hits`.
- Chat order is the order of the rows' `timestamp`s, and of rows of one millisecond their
  `revision`s. `/log` writes rows as they happen, so this is nearly always its order. Where a
  row's `timestamp` is not when it entered the conversation, it is placed by its `timestamp`,
  and a client that needs `/log`'s exact place reads it there. The 2000-row cap uses the
  same timestamp and revision order.
- `hits`, `next_before` and `partial` are the page as without `positions`; `partial: true` also
  means `total` and `positions` may miss older rows.
- On a Host without the feature: page `GET /search?q&session=S&limit=100` through `next_before`
  and sort the returned hits by timestamp, then revision, for the same order.

The index is kept by the Host as rows change, in a file of its own beside its data
(`search.db`); it is never built by reading the logs at a request. A row whose words change
(a revision) is found by its new words only. A removed agent, an agent moved to another Host,
and a conversation that began again are never found again, from the moment they are.

Who finds what is decided at each request, as `GET /log` decides it (feature `bound_privacy`):
the words of an agent bound to a provider of its own are not searched for a reader who may not
read them (another agent, another Host, a tool that cannot say whose turn it is), and a
`session` that names such an agent is refused, 403 `bound_conversation`. A device paired with
limited access searches as it reads `/log`. From Rust Host contract 216 (`agent_token_api`),
the local agents' tools token (`CLARP_TOOL_TOKEN`) can search and read `/log` with the
same privacy checks. `X-Clarp-Turn` identifies the reader. On older Hosts, an agent
searches with `clarp-admin search WORDS... [--session S] [--limit N] [--before CURSOR]`
(`--positions` with `--session` from contract 218).

### 3. Stay in sync: `GET /events` (SSE)

The Rust Host advertises `agent_state` (feature number 156) in
`GET /server-info` for the existing `agent-state` and `agent-activity`
events below. Both event types are part of the base protocol, including on
older Hosts that omit the feature advertisement.

With `stalled_turn`, the agent row, `activity` and `live_activity` in the
snapshot and the entering and clearing `agent-activity` events expose
`stalled_since` and `stalled_action`. From Rust Host contract 157,
`stalled_since` is the positive Unix millisecond timestamp of the tool's
last output, or of its start if it has never printed. A stall is still detected
only after the silence threshold while a user or Oracle message waits.
The fields are null when the tool is unstalled.

A turn that waits for this machine's network (a Rust Host, issue 752: its tool lost its
connection to the provider and the Host finds no network) is shown as a turn that waits for an
account, in other words: `agent-activity` `state` `limited` with `summary` "Waiting for the
network", `agent-state` `detail.account_recovery` `"waiting"` with `detail.message` "Waiting for
the network", and `live_activity` `limited` with that `headline`. Show the words as sent; do not
read `limited` alone as a usage limit. From Rust Host contract 188 (feature `waits_for`,
issue 834) each of the three also says what a `limited` turn waits for, as a word to key on:
`waits_for` `"network"` here, `"quota"` for an account wait (the only usage limit). Key on the
feature: without it, and on any state
that is not `limited`, there is no `waits_for`, and `limited` is treated as before. The network
wait itself has no contract number (see [compatibility](compatibility.md)).

No turn is held for the machine's pressure on a Rust Host from contract 194 (feature
`lanes_live`; the owner's decision of 25 Nov 2026). Rust Hosts of contracts 186 to 193
(`turn_pressure_admission`) held the turns nobody waited on while the machine was under
pressure, and those of 188 to 193 showed such a turn `limited` with "Waiting for the machine
(io 45%)" and `waits_for` `"machine"`. A Host from 194 never sends either.

A turn that waits for an account on a Rust Host from contract 176 (feature `quota_pool`) shows the
reset of the tool's pool, not only of the account that ran out: while another seat of the pool
would take the turn (the Host is moving to it), its words carry no reset ("Waiting for a claude
account with available usage"); where no seat has room, the reset is the moment the first seat
regains room, where that is sooner ("... · resets 18:27"). The same reset is the one a turn that
waited in vain fails with ("Usage limit reached · resets 18:27"). These are the words of
`agent-state` `detail.message` (with `detail.account_recovery: "waiting"`), of `agent-activity`
`summary` (phase `account_recovery`) and of `live_activity.headline` (state `limited`). On a Host
with the owner's selector a failed turn asks it at once, so a wait with no reset is short; on one
with only the automatic switcher lane the wait lasts until the switcher's next check, which can be
minutes after idle runs. Which reset is shown is judged for the tool's default model.

One `text/event-stream` per client. Every event is a JSON object with a
`type` field and, when the server recorded it durably, an SSE `id:` line.

Connection rules:

- Send `Last-Event-ID` (browsers do this automatically). The server replays
  every durable event after that id before going live, paging until caught up,
  so a reconnect loses nothing. Without it the server replays the last few
  minutes. On a stream opened with `compact=1` (feature `compact_resume`, below)
  the replay is compacted and told first, and without `Last-Event-ID` there is
  none; a stream without it is replayed as described here.
- After the replay the server always sends `{"type": "agent-roster"}`. Treat
  it as "call `/agents/snapshot` now".
- The server sends a `heartbeat` event (`event: heartbeat`) every few seconds when nothing else happens. If nothing arrives
  for 25 s, reconnect with exponential backoff (250 ms to 5 s).
- The server closes the stream when a client falls too far behind. Reconnect;
  the replay fills the gap. A stream opened with `compact=1` (feature `compact_resume`) is
  not closed: it is sent the catch-up below on the same stream and goes on. A
  stream without it is closed, as always.

Event types and payloads:

| `type` | Fields | Client action |
|---|---|---|
| `transcript-updated` | `agent_id`, `session`, `backend_session_id`; `head_revision` and `conversation_id` (feature `roster_fields`: as the agent's snapshot row has them); `rows_from`, and to a `rows=1` connection `rows` and `rows_latest` (feature `events_rows`, below) | The conversation changed. Fetch a delta for that session; with feature `roster_fields`, not when the cache already holds `head_revision` of that `conversation_id`; with `rows`, not when the cache holds `rows_from` or more of that `conversation_id` (merge `rows`). The server rate-limits this per session to about 4/s; it is a wake-up, not the data. |
| `agent-state` | `agent_id`, `session`, `kind`; the state watcher adds `persona`, `ts`, `detail`, `status_text`; a dispatch adds `trace_id`, `client_msg_id`, `queue_started`, `queue_remaining`, and `audience` ("agents" for a turn another agent's message started, else "user"; contract 108) with `sender_agent_id` and `sender_name` for such a turn when the sender is an agent of this Host, so an app can say whom the agent is working with; a janitor cancel adds `origin` | Patch the agent's `latest_state`. `kind` is an agent state (below). `thinking` starts a turn; `done`, `idle`, `stopped`, `interrupted` end one. |
| `agent-activity` | `agent_id`, `session`, `persona`, `kind`, `phase`, `status`, `tool`, `action`, `summary`, `file_path`, `ts`, `state`, `call_id`, `started_at_ms`, `turn_started_ms`, `stop_actor`, `stop_actor_verified`, `stop_reason`, `repair_actor`, `repair_actor_verified`, `repair_reason`, `released_trace` | A tool call or phase change inside a turn. Show it as a transient activity row until the next delta lands. `status` ∈ running, ok, error, recorded. `state` is the status-line state of [live-items.md](live-items.md) §1.3 (`responding` while text streams; a finished tool is `thinking` with `phase: tool_finished`); `call_id` is the provider tool call id, `started_at_ms` the tool's start, `turn_started_ms` the open turn's start. Contract 61: an interrupted state from a Stop that recorded its actor adds `stop_actor`, `stop_actor_verified` and `stop_reason`; a `slot_repair` audit state adds `repair_actor`, `repair_actor_verified`, `repair_reason` and `released_trace`. They are absent otherwise, and absent means unknown. |
| `agent-roster` | `kind` ∈ created, relaunched, forked, deleted, persona-created, persona-updated, persona-deleted, portrait-selected, backend-quota, contact-assigned, agent-renamed, janitor-changed, janitor-attention, stale-work, voice-changed, voice-profile, coordination-changed, agent-moved, chat_view, agent-transit (absent on the reconnect nudge); optional `session`, `persona`, `voice_id`, `backend`, `name`, `voice_profile` (feature `voice_profile`), `coordination_visibility` (with `coordination-changed`: the new effective value, for that `session` or, without one, the Host's; a Rust Host follows a change of the Host's value with one event for each chat without a choice of its own that does not follow it, a helper's own chat, carrying that chat's value, so apply the events in order), `chat_view` (with `chat_view`: that `session`'s new chat view, feature `chat_view`), `agent_id`, `fields` and `parent` (feature `roster_fields`: the changed fields of the agent's snapshot row, and with `helper-state` its maker's) | Refetch the snapshot; with feature `roster_fields`, patch the rows with `fields` and `parent` instead, and with feature `agent_row` read the one row where the kind allows it (see [the roster's events](#one-agents-change-in-its-roster-event-and-one-agents-row-features-roster_fields-and-agent_row-rust-host-contracts-182-and-183)). `created`, `relaunched`, `forked` for a session you have cached means that session's conversation is new: discard the cache. |
| `agent-focus` | `session`, `agent_id` | Server-wide focus moved (someone called `/select`, or hands-free routing picked an agent). Update `focused` flags. A client may follow focus or ignore it; the PWA follows, the native app follows only in hands-free mode. |
| `agent-transit` | `agent_id`, `session`, `transit_id`, `backend`, `model`, `phase` ∈ reading, translating, registering, switching, done, failed, `error` (text on failed, else null), `previous_backend`, `previous_model`, `carried` (on done; its `summary` since contract 161) | Rust feature `agent_backend_transit` (contract 158): how a move of the agent to another backend goes. Show progress, then the result; see [Moving an agent to another backend](#moving-an-agent-to-another-backend). |
| `queue-updated` | `agent_id`, `session`, `queue_depth`, `queue_paused`, `queue_started`, `queue_revision`, optional `client_msg_id`, `queue_change`, `text`, `origin`, `sender`, `read_together` | The agent's pending-turn queue changed (a send while busy was queued, started, or the queue was paused by `/stop`). `queue_change` (Host contract 115, feature `waited_send_order`): `edited` (with the item's new `text`) or `deleted`, for the item `client_msg_id`. An event that names an item (edited, deleted, a retired goal wake) also carries its `origin` and `sender` as `GET /turn-queue` does (R182). `read_together` (Rust Host contract 169, feature `queued_read_together`), on the event a message joined the queue with: as on its `GET /turn-queue` item. |
| `delivery-updated` | `agent_id`, `session`, `message_id` | F4 (feature `send_delivery_state`, Host contract 78): a user send's delivery state may have changed. An invalidation hint only, carrying NO state: clients re-read `GET /log` (`delivery_since`) and merge from there, and never merge the hint itself into history or cursors. Replay emits only these three fields (plus `type`, `event_id`, `ts`): any older stored `delivery` field is dropped, and a stored event whose identity is missing or invalid is left out of replay entirely (stored history is not rewritten; replay continues past it). |
| `user-notification` | `notification_id`, `agent_id`, `session`, `persona`, `done_ts`, `source_message_id`, `cause_message_id`, `origin`, `push`, `badge`, `unread`, `muted`, `preview`, `reason` | The server decided this completed turn deserves the user's attention. Badge and mark unread from this event only; never infer it from state changes. An agent's note (`POST /agent-notes`) notifies with `reason` `agent-note` (`agent-note-muted` when muted), `origin: note`, `source_message_id` the note's row, empty `cause_message_id` (contract 108). |
| `audio` | `clip_id`, `url`, `name`, `session`, `agent_id`, `persona`, `trace_id`, `streamable`, `delivery`, `stream_url`, `playlist_url`, `complete_url`, `audio_format`, `preview`; a cross-agent clip adds `herald`; a cached phrase adds `voice_id`, `phrase_key`, `cached_phrase`; a replayed clip adds `voice_id`, `replay`; a message replay adds `ts`; a clip of a listen-first opening turn adds `call_id` and `opening` (ring id, token, epoch, kind and admission id; see agent-rings.md) | A voice clip is ready. See §6. |
| `tts-error` | `session`, `agent_id`, `persona`, `message`, `error`, and with the speech_outcome feature `reason`, `provider`, `trace_id` | A reply was not spoken; tell the user instead of playing silence. With speech_outcome: once per turn and reason, `trace_id` names the turn whose reply it is (write the line under that reply), `reason` is an open set (below). |
| `server-version` | `version` | Server restarted on a new version; reload the client when it differs from the last one seen. |
| `remote-action` | `action` ∈ record, record-toggle, stop-agent, controller-event; `ts`; a controller event adds `controller_event_id`, `button`, `controller_event`, `duration_ms`, `age_ms`, `queued` and optionally `controller_id` | A live shortcut/controller asked the client to act. These input events are never replayed after reconnect. |
| `provider-limit` | `schema_version`, `provider_limit_event_id`, `episode_id`, `provider_instance_id`, `provider_id`, `window_id`, `kind`, `threshold_id`, `used_percentage`, `resets_at`, `observed_at`, `freshness`, `source`, `dedupe_key` | A provider usage window crossed a threshold, hit its limit, or recovered. `schema_version` precedes `type` on the wire. Extension surface; ignore if not implemented. From Rust Host contract 176 (feature `quota_pool`) a `hard_limit` is not sent while another seat of the tool's pool would take the turn (the Host moves to it), and when sent it carries `failover` (`none` or `unknown`) and `pool_regains_at` (ISO, UTC to the second: when the first seat of the pool regains room, where none has; else null). `resets_at` stays the window's own. A `hard_limit` not sent for that reason is held and sent, with those fields, if the pool then has no seat for the turn while the limit lasts and the tool is still on the seat it is of; a switch away from that seat lets it go. A `warning` follows the rule of the agents' `near` rows (no new number): it is sent, with `failover: "none"`, only where no other seat of the pool would take the turn from an account near its limit; while one would, or where that cannot be known (a seats reading that is old, failed or missing, `--accounts follow`), it is held, and sent once it is known that none would while the tool is still on that seat and the window has not reset; a switch away from that seat lets it go, and it is never sent on not knowing. `recovered` and `unknown` are sent as before. |
| `artifact-updated` | `session`, `agent_id`, `artifact_id` | An artifact was published or resolved; refetch `/artifacts/<id>`. Extension surface. |
| `media-changed` | `session`, `agent_id`, `asset_id`, `change` ∈ created, deleted, favorite; `favorite` (only with change favorite); `at` (ms) | A chat's gallery changed (feature `media_manage`): re-read or patch `GET /media`; on `deleted` drop cached bytes of the image. Extension surface. |
| `attention-updated` | `attention_count` | The number of items awaiting the user changed. Extension surface. |
| `background-job-updated` | `change_revision`, `observed_at`, `job_id`, `session`, `agent_id`, `status`, `job` | A durable background job changed; `job` is the full row. Extension surface. |
| `location-request` | `session` | An agent asked for the user's location; show the one-tap share prompt for that session. Extension surface. |
| `oracle-handoff` | `handoff_id`, `parent_handoff_id`, `host_id`, `principal`, `generation`, `revision`, `direction`, `mode`, `state`, `reason`, `oracle_call`, `agent`, `oracle`, `issued_at`, `server_now`, `ttl_ms`, `expires_at` | An Oracle call is being put through to an agent's hands-free session or back to Oracle. Apply the fence and phase rules in [oracle-handoff.md](oracle-handoff.md); act only for your own `principal`. Extension surface. |
| `group-call` | `call_id`, `host_id`, `principal`, `state`, `reason`, `revision`, `started_at`, `ended_at`, `floor`, `participants`, `change`, `server_now` | A group call changed (started, a participant added, removed, held, resumed or given the floor, or the call ended). Apply only for your own `principal` and a `revision` newer than the one held; `GET /calls` is the snapshot. See [group-calls.md](group-calls.md). Extension surface. |
| `agent-ring` | `ring_id`, `session`, `agent_id`, `persona`, `reason`, `opening_line`, `opening_audio_url`, `state`, `created_at`, `expires_at`, `ended_at`, `answered_by`, `call_id`, `server_now`, `conversation_mode` (agent-live rings only, and only to a Live-capable client: an iPhone's VoIP registration or an Android phone's push row declares `agent_live_v1`); a listen_first ring also `opening_mode` and `opening` (state and epoch) | An agent is calling the user (`state: ringing`), or the call was `answered`, `declined`, `missed` or `cancelled`. Show an incoming call while ringing; answer with `POST /calls/ring/answer`. `GET /calls/ring` is the snapshot. A listen_first ring lets the user speak first (feature `agent_ring_listen_first`). See [agent-rings.md](agent-rings.md). Extension surface. |
| `send-settings-updated` | `while_busy` | The owner changed what Send does while the agent works (feature `send_while_busy`, Rust Host contract 208): `steer`, `after_turn` or `take_over`. Send it with the user's sends from now on. |
| `lane-settings-updated` | `codex_chat_lane`, `claude_chat_lane`, `muse_chat_lane`, `opencode_chat_lane`, `most`, `memory_mb`, `idle_minutes`; contracts 186 to 193 also carried `pressure_cpu_percent`, `pressure_io_percent`, `pressure_memory_percent` | The owner changed the settings of lanes on this Host (feature `lane_settings`, Rust Host contract 178). Read `GET /lane-settings` again, for what the lanes hold as well. See [the owner's settings of lanes](#the-owners-settings-of-lanes-lane-settings-feature-lane_settings-rust-host-contract-178). |
| `controller-actions-updated` | `revision` | The controller custom actions or their gesture mappings changed. Refetch `GET /controller-actions` when `revision` is newer than the one held. Ephemeral. See [controller-actions.md](controller-actions.md). |
| `calendar-request` | `request_id`, `session`, `title`, `start`, `end`, `time_zone`, `location`, `notes`, `url`, `all_day`, `calendar` | An agent asked the app to write an Apple Calendar event. Extension surface. |
| `goal-updated` | `agent_id`, `session`, `goal` | The agent's standing objective changed; `goal` is the new goal or null. Extension surface. |
| `heartbeat` | `ts` | Sent as `event: heartbeat` (no `id:`) after about 10 s without other events. The stream is alive; nothing to do. EventSource clients listen with `addEventListener("heartbeat", …)`; others ignore it as an unknown type. |
| `live` | `agent_id`, `session`, `conv`, `epoch`, `lseq`, `server_now_ms`, `ops` | Only with `GET /events?live=…` and feature `live_items`: item ops for the open turn. Never replayed, no `id:`; recover a gap with `GET /live?session=`. See [live-items.md](live-items.md). |
| `orchestrator-decision` | `decision_id`, `trace_id`, `action`, `kind`, `target_session`, `confidence`, `reason` | Hands-free routing picked (or declined to pick) an agent for an utterance. Informational. |

`controller-event` is the simulation/relay form of a physical controller
input. `POST /remote-action` with `action=controller-event` also carries
`controller_event_id`, `button` (`primary` or `secondary`),
`controller_event`, `duration_ms`, `age_ms`, `queued`, and optionally
`controller_id`. Controller events are live input, never durable state: the
Host deliberately excludes every `remote-action` from SSE reconnect replay.
Clients must additionally reject `queued=true` or `age_ms>0` to prevent an old
press from acting after a Bluetooth reconnect.

Valid `controller_event` values are `down`, `up`, `single-click`,
`double-click`, `hold`, four `swipe-*` directions, and the reserved
`rotate-clockwise` / `rotate-counterclockwise` pair. Phone-direct Flic Duo
integration supports the button and swipe events. Flic officially requires a
Hub for Hold & Twist, so rotation remains a separately negotiated experimental
input rather than a production-critical command.

#### Who archived an agent (feature `archive_by_anyone`, Rust Host contract 200)

Any agent may put any agent away or take it back: `clarp-admin agent archive --session S
[--restore]`, run from the agent's own verified turn (or a job its turn started), on
`/tools/run`. Before this contract an agent could do it only for itself and its own helpers.
Without a verified turn it is refused (exit 4, "verified turn identity required"), as before;
an unknown session is refused with exit 1, "no such agent". The owner still uses
`POST /agent-archive` with his token.

An agent that is away says who put it there, as `archived_by`:

- `{"kind": "agent", "session": "...", "agent_id": "..."}`: an agent, from its own turn.
- `{"kind": "owner"}`: the owner's `POST /agent-archive`, from a paired device, or from an app
  of his on the Host's machine (the Host's token with `X-Clarp-Client`, or the web app's cookie).
- `{"kind": "host-token"}`: a `POST /agent-archive` with the Host's token from no app (a
  script, or `clarp-admin` with that token).
- `{"kind": "host"}`: the Host itself (a helper's grace period ended, a janitor's rule).

It is on the agent's row in `GET /agents/snapshot` and `GET /agents/archived`, in
`GET /agent-helper-state`, and on the answers to `POST /agent-archive` and
`clarp-admin agent archive`. It is `null` while the agent is not away, and on an agent put
away before this contract. The `agent-roster` event of kind `archive-changed` carries
`archived` (whether the agent is away now) and, while it is, `archived_by`; it is sent too when
an agent that is away is put away again by someone else. Read a `kind` you do not know as
"someone". An agent that moves
to another Host keeps it. The Host writes one line to its log for each archive and restore:
`clarp-host: agent archived|restored: <session> (<agent_id>) by <session> (<agent_id>)|owner|host-token|host at <ISO time>`.
An older Host sends no `archived_by`: show nothing about who.

#### Host-side chat snooze (feature `chat_snooze`, Rust Host contract 234)

A chat's snooze deadline lives on the Host so every app shares the same snoozed state:

- `POST /agent-snooze` with `{"session": "<session or agent_id>", "snoozed_until": <epoch_ms | null>}`
  (owner or full device; limited devices receive 403) sets or clears the chat's snooze deadline
  and answers `{"ok": true, "session", "agent_id", "snoozed_until"}`. A timestamp at or before
  now clears the snooze immediately; a non-integer or non-positive number is refused with 400.
- Snapshot and single-agent rows (`GET /agents/snapshot`, `GET /agents/{session}`,
  `GET /agents/archived`) carry `"snoozed_until": <epoch_ms>` while the deadline is in the
  future, and omit it once cleared or expired.
- Setting, clearing, expiry, or a new message from the agent broadcasts an SSE `agent-roster`
  event:
  `{"type": "agent-roster", "kind": "snooze-changed", "session", "agent_id", "snoozed_until", "fields": {"snoozed_until": <epoch_ms | null>}}`.
- The Host clears `snoozed_until` automatically when `now >= snoozed_until` or when a new
  message from the agent arrives for the user.

#### A gzipped stream (feature `events_gzip`, Rust Host contract 198)

`GET /events?gzip=1` from a client that sends `Accept-Encoding: gzip` is answered with
`Content-Encoding: gzip`: the whole stream is one gzip stream, flushed (a sync flush) after every
event and heartbeat, so each event can be decoded the moment its bytes arrive and nothing waits for
the next one. The events, their order, their `id:` lines and the replay are those of the plain
stream; only the bytes on the wire differ. What the events repeat (their keys, the agents' names
and ids, a reply's words in its `upsert` and again in its `done`) is sent once and referred back to
within the 32 KB window. Measured with the apps' way of listening (`server-rs/tools/build
wire-read`, issue 879), the stream of one short answer went from 19.2 KB to 3.6 KB (the same 49
events).

Without `gzip=1` the stream is never packed, whatever `Accept-Encoding` says: an older app's HTTP
stack asks for gzip by itself and is sent the plain stream it has always read. Send `gzip=1` only
where the stack decodes gzip as the body arrives: URLSession (`bytes(for:)`), OkHttp with its own
`Accept-Encoding` (not set by hand) and reqwest with its `gzip` feature all do, through the relay
and directly, with no event later than on a plain connection beside it (issue 879). A client that
sets `Accept-Encoding` by hand decodes the stream itself.

Through the connection relay the stream is gzipped only where the relay says it hands a packed
answer to the phone untouched (`passthrough_encoding` on each request it passes; the relay in
`relay/` says so from contract 198): it then passes each part on as the Host flushes it. Through a
relay that does not say so, the Host is asked for no encoding and the stream comes plain. A Host
without the feature ignores `gzip=1` too. So read `Content-Encoding` rather than assuming.

What it costs the Host: each gzipped connection keeps its own compressor, about 264 KB of memory
for as long as it is open (the window and the compressor's tables), and the CPU to pack each
event. Ten phones with the stream open hold about 2 MB.

No event carries a credential (a device or administrator token, a key, a pairing code or secret,
a signed address): checked for issue 879 across every event the Host publishes. The listen-first
opening's token is in the answer to `POST /calls/ring/answer` and in requests, never in an event,
and the signed addresses of agents' pictures go only into push payloads. So no secret shares a
compression window with words an agent read, which would let a watcher of the encrypted lengths
guess it. An event that ever carries one must stay out of the gzipped stream (or the field out of
the event), and its review must say so.

#### Rows carried in `transcript-updated` (feature `events_rows`, Rust Host contract 199)

A client that reads `/log` after each `transcript-updated` can have the event carry the rows
instead. The Host's `transcript-updated` events of one conversation follow one another: each
carries `rows_from`, the `head_revision` the one before it of the same conversation told (absent on
the first after the Host starts, and on the first of a new conversation). `GET /events?rows=1` then
adds, to that connection's events:

- `rows`: what `GET /log?session=&after_revision=<rows_from>&include_automated=1&include_tool_details=0`
  answers in `turns` as the event is sent (the same rows, fields and delivery state as `/log`);
- `rows_latest`: that answer's `latest_revision`.

It adds them only when the answer holds all of them (no `has_more`, at most 20 rows, no
`replace_required`, the event's `conversation_id`), they are at most 16 KB as JSON, and the store
answers within about 200 ms; otherwise the event goes as before, with `rows_from` alone. The rows
are read once for every connection that asks, and only for live events, not for the replay after a
reconnect.

A client that holds the event's `conversation_id` at revision `rows_from` or higher merges `rows`
by `id` and `revision` (the rules of `/log`) and then holds `rows_latest`; it reads nothing. One
that holds less than `rows_from` (it missed an event, or holds another conversation), one that was
sent no `rows`, and one that reads `/log` with other options (`view`, `coordination`,
`include_automated=0`, `include_tool_details` other than `0`) reads `/log` as before. A reader
that may not read the agent (bound privacy) is sent its `transcript-updated` without `rows` and
`rows_latest`, and `/log` refuses it (403 `bound_conversation`), as before.
The rows are read with `include_automated=1` and no `coordination`, which is not how the apps
read `/log` (they hide coordination and automated rows): with feature `events_rows_options` below,
the rows are read with the reader's own options.

A connection without `rows=1` gets `rows_from` on `transcript-updated` and nothing more. A Host
without the feature ignores `rows=1`: send it only where `GET /server-info` lists `events_rows`.

#### The carried rows read with the reader's options (feature `events_rows_options`, Rust Host contract 207)

`GET /events?rows=1&rows_automated=0|1&rows_coordination=auto` reads the carried rows as the
client reads `/log`: `rows` are what
`GET /log?session=&after_revision=<rows_from>&include_automated=<rows_automated>&include_tool_details=0`
answers, with `&coordination=auto` when `rows_coordination=auto` is asked. Both are optional;
without them the rows are as above (`include_automated=1`, no coordination). With
`rows_coordination=auto` the event also carries what that read says of coordination, under
`/log`'s names: `rows_coordination` (`hidden`, `source`, `visibility`, as `/log`'s
`coordination`) and `hidden_after` where it has one.

Every condition above stays (20 rows, 16 KB, about 200 ms, the same conversation, bound privacy).
And no rows are carried where `/log` would answer `replace_required`: on a connection with
`rows_coordination=auto`, when the chat's `visibility` differs from the one its last carried rows
of that chat were read under, the event goes without rows, and the client reads `/log` with its
`coordination_read` and is told to read the chat anew. A client that merges carried rows checks,
as on `/log`, that `rows_coordination.visibility` is the one its cache was read under; where it is
not, it reads `/log`. The rows are read once per event for each set of options connections ask
for (at most four), not once per connection.

Measured with the apps' real options (`rows_automated=0&rows_coordination=auto`, and `/log` read
the same way), the medians over six short answers per mode were 27.5 KB without stream gzip,
11.8 KB with gzip, and 4.4 KB with gzip and carried rows (`server-rs/tools/build wire-read`,
issue 928). The gzipped modes had 9 and 0
`/log` reads per answer, respectively. Event-stream bytes rose from 3.6 KB to 4.1 KB with
carried rows. Events arrived a median of 0.2 ms and p95 of 2.5 ms later than on the adjacent
plain stream.

#### A compacted catch-up, and no cut (feature `compact_resume`, Rust Host contract 201)

With many agents working, a phone that fell a few seconds behind was cut off, and its reconnect
was replayed every event the Host had kept since its last one: measured on 26 Nov 2026, 7 to 13
MB every one to four minutes with 105 agents, which made it fall behind again. A client that asks
with `GET /events?compact=1` (only where `GET /server-info` lists the feature) is caught up
instead:

- **A resume that missed events** (`Last-Event-ID`, and the Host gave out events after it, or no
  longer knows what came after it) is sent first
  `{"type": "agent-roster", "resync": true, "truncated": <bool>, "skipped": <n>}`, without an SSE
  `id:`, then what it missed, compacted (below), each event with its own `id:` in order, then the
  plain `{"type": "agent-roster"}`, then the live events. `truncated: true` when the Host no longer holds
  everything after that id (it is older than the oldest event kept, or from before the Host last
  started): read the snapshot and the open chats again. `skipped` counts the missed events that
  are not sent.
- **A connection that falls too far behind** is not closed: it is sent the same marker, then the
  compacted events it missed from the kept ones, then the plain `agent-roster`, then goes on live. `truncated: true` when the
  kept events no longer reach back to the last one it was sent. Its `live` item ops are not
  caught up: the next `live` event's `lseq` shows the gap, and `GET /live` fills it as always.
- **A catch-up starts with the marker and ends with the plain nudge, as every replay does**: the
  rule that a replay ends with the plain `agent-roster` holds for every stream; the marker only adds
  where it starts. After a catch-up that was not `truncated` the client already holds what changed,
  so it need not read the snapshot again on that nudge.
- **Compacted**: of the missed events, only the newest `transcript-updated` of each chat
  (also across a new conversation of it: its `conversation_id` and `head_revision` are the newest) and the newest
  `agent-activity` of each agent are sent; every other event (states, notifications, clips,
  decisions, queue, roster) is sent as before, in order.
- **A connection without `Last-Event-ID`** is sent no replay, only the plain `agent-roster`: it
  reads the snapshot anyway. A resume that missed nothing gets the plain `agent-roster` as before.

A stream opened without `compact=1` is exactly as before: every kept event after its
`Last-Event-ID` (or of the last few minutes, without one) is replayed, then the plain
`agent-roster`, which older apps take as the end of the replay, and it is closed when it falls too
far behind. The marker is never sent to it: an app that takes the first id-less `agent-roster` as
the end of the replay would end it at the marker. A Host without the feature ignores `compact=1`
and behaves the same way.
#### Change what an open stream follows (feature `events_live_change`, Rust Host contract 209)

`live=` is fixed when a stream opens. A client that opens a chat it does not follow yet need not
close the stream and open another (a reconnect, a replay, and through the relay a new tunnel):

1. Open the stream with `live_change=1` (beside `live=`, or without it). Its first event, before
   the replay, is `{"type": "stream", "stream_id": "<32 hex signs>"}`: a random id that belongs to
   the token the stream was opened with. It has no SSE `id:` and is never replayed. With
   `compact=1`, it precedes the catch-up marker.
2. `POST /events/{stream_id}/live` with `{"live": ["rachel", "mike"]}`, with that same token, sets
   what the stream follows, named as `live=` names it (sessions or agent ids, `"*"` for every one,
   `[]` for the status lines alone; blanks and repeats are dropped). It answers
   `{"ok": true, "stream_id", "live": [...]}`. Any other token, and a stream that has ended, get
   404 `stream not found`; a `live` that is not a list of texts gets 400.
3. The stream then sends `{"type": "live-changed", "live": [...]}` (no `id:`, never replayed) at
   the point the change takes effect: every `live` event before it follows the old set, every one
   after it the new set. Changes made faster than the stream takes them collapse: it takes the
   newest, with one `live-changed`.

A newly followed chat starts as it does when a stream opens ([live-items.md](live-items.md) §3,
rule 2): fetch `GET /live?session=` for it and apply its events with `lseq` above the snapshot's,
keeping those that arrive meanwhile. A chat no longer followed gets its status and turn ops only,
as every chat a stream does not follow; stop tracking its `lseq`. A reconnect (with
`Last-Event-ID`) opens a new stream with a new id and the `live=` of its address: send the change
again if it was made after the stream was opened. A stream opened without `live_change=1` has no
id and cannot be changed. A Host without the feature ignores `live_change=1`, sends no `stream`
event and answers the `POST` with 404 too: send it only where `GET /server-info` lists
`events_live_change`.

#### Chat previews on the event stream (feature `events_chat_previews`, Rust Host contract 212)

An app that lists many chats and shows one or two of them need not be sent every change of
every chat. Use it where `GET /server-info` lists both `events_chat_previews` and
`events_live_change`:

1. Open `GET /events?live_change=1&chat_previews=1&live=<follows>&visible=<chats on screen>`.
   `visible` names the conversation panes actually shown, by session or agent id (as `live`
   does, `*` for every one); it is empty on a chat-list-only screen. A chat is **shown whole**
   when it is both followed and on screen. Every other chat is **previewed**; an empty or absent
   `visible` previews every chat. `chat_previews=1` takes effect only with a `live` parameter at
   the opening: `live=` (empty) is a stream for the list alone. A stream opened without `live` is
   an ordinary stream (`events_live_change` as it is) for as long as it lasts, also after a change
   gives it chats to follow.
2. When the screen changes, `POST /events/{stream_id}/live` `{"live": [...], "visible": [...]}`
   with the opener's token. Send both complete sets. The answer is
   `{"ok": true, "stream_id", "live": [...], "visible": [...]}`, the sets as accepted. Another
   token, or a stream that ended, gets 404 first, whatever the body's `visible`. On the caller's
   stream with previews, a body without `visible` keeps the chats on screen the stream had,
   `"visible": []` clears them, and a `visible` that is not a list of texts, `null` included, gets
   400 and changes nothing. A stream without previews ignores `visible` entirely, malformed or
   `null` too: its answer and its `live-changed` carry `live` alone, as without the feature. The
   stream then sends `{"type": "live-changed", "live": [...], "visible": [...]}` where both take
   effect together. Changes faster than the stream takes them collapse:
   take the newest `live-changed`.
3. A chat shown whole is sent everything, as on a stream without previews. When a chat becomes
   shown whole (at its `live-changed`), read its `GET /live?session=` and its `/log` delta from
   the revision its own timeline holds, and buffer the `live` events that arrive meanwhile by
   `lseq`, as [live-items.md](live-items.md) §3 says of a newly followed chat.
4. Of a previewed chat the stream sends no `transcript-updated`, no `agent-activity`, no
   `agent-state` other than a dispatch's (the one that names `client_msg_id`: a send's receipt),
   and of its `live` events only those with `turn` ops, carrying those alone. In their place, at most
   once every 5 seconds per chat (the first about 250 ms after a quiet chat changes), it sends

   ```json
   {"type": "agent-roster", "kind": "preview", "agent_id": "...", "session": "...",
    "fields": {"busy": true, "latest_state": "tool", "latest_state_ts": 1795670000000,
               "status_text": null, "last_activity": 1795670000000,
               "conversation_id": "...", "head_revision": 41, "last_message_id": "...",
               "last_message": "..."}}
   ```

   `fields` are those of the chat's row in `GET /agents/snapshot` at the moment it is sent, with
   the same bounded text and hidden-coordination rule. `conversation_id`, `head_revision`,
   `last_message_id` and `last_message` are left out when none of them moved since the chat's
   last preview on this stream; a preview that would say nothing new is not sent. Patch the row;
   read no `/log`. Its `head_revision` is the list's: it does not move the stored timeline's
   cursor. Its title, persona and unread state are not in it: keep them from the roster's other
   events and from `user-notification`.
5. Everything else is sent for every chat as before: the roster's events (with `availability`),
   `user-notification`, decisions and artifacts, `queue-updated`, `delivery-updated`, clips and
   every other event.
6. A preview has no SSE `id:` and is never replayed. The replay on opening and a catch-up after
   a gap (`compact=1`) leave out what previews stand for (counted in the marker's `skipped`) and
   end with the plain `agent-roster`: read the snapshot then. A send's receipt (the dispatch's
   `agent-state` with `client_msg_id`) is replayed as every other event is. Read the history of a pane on
   screen as usual.

Previews change only what the stream sends. Which chats count as open on the owner's device for
their agents' lanes is decided by `live` alone, as on a stream without previews.

A reader that may not read an agent (bound privacy) is sent its preview blanked, as its row in
the snapshot is. A stream without `chat_previews=1` is unchanged. A Host without the feature
ignores `chat_previews=1` and `visible`, and answers the POST without `visible`.

Agent states (`kind` / `latest_state`): `thinking`, `tool`, `compacting` are
**busy**; `idle`, `done`, `stopped`, `interrupted`, `waiting`, `background`,
`spawned` are not. `waiting` means the agent needs the user (a permission
prompt); `interrupted` means a turn died and was not recovered; `background`
means an out-of-band job is running and the agent is otherwise idle.

### 4. Send a message: `POST /send`

```json
{
  "session": "rachel",
  "text": "…",
  "client_msg_id": "<uuid the client mints>",
  "trace_id": "<optional; from a preceding /transcribe>",
  "synthesize_audio": true,
  "hands_free": false,
  "queue_if_busy": false,
  "transcription_id": "<optional; the X-Transcription-ID the client sent to /transcribe>",
  "client": "<optional; the app's short name, e.g. desktop>"
}
```

Rules:

- **`client_msg_id` is the idempotency key.** Mint one per message, reuse it
  on retry, and paint the optimistic bubble with id `u-<client_msg_id>`. The
  server files the durable user row under that id and ignores a repeated
  request with the same id. Omit it only if you accept the server minting one
  from `trace_id`, in which case you cannot confirm delivery. The id is one per
  Host, not per agent: a send under an id another agent already holds is
  refused with 409 and the text body `client_msg_id is held by another
  agent`, with nothing written (Host contract 129). Mint a new id once and
  send again.
- If the agent is busy with a turn that is not a person's (another agent's
  message, a schedule, an automation or a goal's wake, a janitor; not the
  tool's compaction, and not a Codex native goal's turn, which a cut would
  pause), a user's or the Oracle's plain send (no
  `queue_if_busy`) never waits behind it. Where the turn's tool can take it
  now (Claude Code, agy-acp, a Codex, Muse or OpenCode turn on its chat lane), it is steered
  into that turn as below and nothing is cut (Rust Host contract 192, feature
  `owner_steers`; from issue 784 it reaches an OpenCode or DeepSeek turn on its chat lane too,
  with no new contract number): the send answers `queued: true`, its row gets `read_into`,
  and from its reading on the turn is the user's in the chat (the live turn's
  `audience` is `user`, and the rows it writes after the read are audience
  `user`), until the agent answers the user in a note, after which the rest
  is the agents' again. What it wrote for the other agent before the read
  stays the agents'. No `made-way` message is left. Where the tool cannot
  take it (contract 187, feature
  `owner_preempts`, issue 839): that turn is stopped at once, ending as
  stopped for a newer message, and the send runs next, ahead of everything
  that waits. Behind it the Host leaves the agent a message of origin
  `made-way` (`u-made-way-<turn>`) that quotes the cut message and asks the
  agent to take that work up again and, where another agent sent it, to
  answer that agent when it is done. That message is the Host's own: a chat
  read without automation (`include_automated=0`) leaves it out, as a
  heartbeat's, and where the cut turn was another agent's that the chat hides
  (audience `agents`), the note's turn is the agents' too. It runs after what already waits, and a
  Stop holds it like other background work. A heartbeat, a leader's tick,
  or a watcher come again by themselves and get no such message.
  A turn that carries the user's own words (the user's turn, a front desk's
  relay) is not cut: there the rules below hold. Where the owner lets the
  agent answer through a conversation fork (feature `conversation_fork`), the
  fork answers beside the running turn as before. A Host from contract 187
  before 192 cuts the turn whatever its tool; an older Host still lets the
  send wait or steers it as below.
- If the agent is busy, a user's send is steered into the running turn when
  its backend can take it. A Codex turn takes it at once, and its `/log` row
  follows at once. An OpenCode or DeepSeek turn on its chat lane (issue 784) takes it at once
  too, and its `/log` row follows when OpenCode reads it, at its next step after the running
  tool, answering it in the same turn; words still unread when that turn ends, or is stopped,
  run as a turn of their own, except words OpenCode begins by itself as the turn ends: the turn
  stays open for them, and they are read into it and answered there. A send that reaches the lane after
  its turn ended is refused there and runs as a turn of its own. A turn on its own server takes
  none. A Claude turn (Claude Code 2.1.321 or later) takes it while
  the turn has not ended: the follow-up is written to the running CLI, which
  reads it at its next boundary, after the running or next tool call, inside
  the same turn, or right after the turn's result, answering it in the same
  process. On a Rust Host with feature `agy_acp_steering` (contract 168) an
  `agy-acp` turn takes it the same way: Antigravity is given it inside the same
  turn, or right after the turn's answer in the same process, and it is answered
  there. The user's messages go in in the order they were said: a send is read
  into the turn only once none of the user's older sends still waits; from Rust
  Host contract 187 those older sends are offered to the turn first, oldest first,
  and where one of them cannot go in, the newer send waits with them. Only words go so: a send that names a file the user attached (a picture,
  a sound, a PDF), or that begins with `/`, waits for its own turn. Until the CLI reads it the send answers `queued: true` and is a
  queue item that can no longer be edited or deleted; its `/log` row appears
  when it is read, with a `queue-updated` event. A send that cannot be steered
  (another backend, a Claude or `agy-acp` turn that has already ended, a terminal session)
  waits for the running turn and runs as the next turn as soon as it ends; a
  `queue-updated` event follows, as for a send with `queue_if_busy`. A send
  that waits is a queue item until its turn starts and only then a `/log` row
  (Host contract 115, feature `waited_send_order`).
  A send of another origin (a schedule, an automation) waits in the
  same way: no send of theirs ends a running turn; only the user's Stop does,
  and, from contract 187, a person's send to a turn that is not a person's
  (above). A message
  from another agent (`origin: "agent"` with a `sender`) never preempts: it steers a steerable turn (Codex, or Muse or OpenCode on its chat lane) and otherwise
  queues as if `queue_if_busy` were true. `/stop` pauses the queue to
  hold its backlog. The user's next fresh message (a plain user or Oracle send,
  whether it starts a turn or is taken as a follow-up or a steer) ends the
  pause, and what the Stop held runs again in the queue's order: the user's own
  messages first, oldest first, then the rest. On an idle agent the fresh
  message starts at once and the held work follows it; on a busy agent the
  fresh message waits too and takes its place in that order, behind the user's
  older held messages. A Send Now of a held item, another
  agent's message, a goal wake or a schedule does not end it, and a Stop with
  nothing after it stays in force, across restarts too.
  A peer message, a queued user or Oracle send, and a goal wake the user
  resumed also run past it, but they go through the queue, so when nothing
  else is held each ends the pause as it starts (logged as
  `queuePauseEndedByDrain` with its origin). Every other `queue_if_busy`
  send, including an agent send that asks for the queue, waits for
  `/turn-queue/resume`.
- While a turn process of the agent is still running, no second one starts:
  every send waits until it exits, even after the Host recorded that turn as
  finished.
- On a Host with `text_turn_ack` (contract 214), a client can mark a typed
  chat message with `"input_kind": "text"`. It can mark spoken input with
  `"input_kind": "voice"`. This identifies how the user supplied the words.
  `synthesize_audio` controls how the reply is presented. Call, hands-free,
  routed speech, utterance and transcription markers take precedence. The
  optional acknowledgment applies only to explicitly marked text messages.
- `synthesize_audio: true` asks for the answer to be spoken: the agent's tool is
  told how to speak, and what it marks with `<speak>` becomes clips. Send it when
  the app's voice output is on. Without it, or with `false`, the answer is text
  only, whoever sent the message (Rust Host contract 171, feature
  `spoken_when_asked`; an older Host speaks a user's send that leaves the
  field out, so send it either way). A person's words in a call that is still
  on (with `call_id`, or the greeting with `call_opening`) are spoken unless the
  send says `false`. The user's messages read together, and a message of the
  user's that steers a running turn, follow the newest of them: each carries the
  app's setting when it was sent, so turning voice off takes effect with the
  next message. Another sender's message read into a turn can only ask for
  speech, and so can any message read into a call's turn, which stays spoken. A message that asks for speech, read into a turn whose tool was not
  told how to speak, tells it then, so its answer is written for the ear.
  Answers to forms (`POST /artifacts/<id>/submit`) take the same field with the
  same rule. The one exception: in hands-free dictation the router of spoken
  messages speaks its own short questions and confirmations ("Was that for
  Nadia?") whatever the send says, because the user started a voice
  conversation with it; the agent's answer still follows the flag.
- `hands_free: true` is for dictation: the server may route the text to a
  different agent (name routing or the orchestrator) and answers with the
  session it chose.
- `client` names the app that sent it (lowercase letters, digits and `-`, at
  most 32; anything else is ignored). The desktop app sends `"desktop"`: the
  reply to that message still badges and marks the chat unread, but is not
  pushed to the phone (reason `speak-desktop` / `text-reply-desktop`).
  Feature `desktop_send_quiet_push`.

Response `200`:

```json
{ "ok": true, "session": "rachel", "dispatch": "codex",
  "queued": false, "trace_id": "…",
  "orchestrator": { "action": "route | fallback | …", "decision_id": "…", "decision": {} } }
```

`dispatch` names the backend that took the turn (`claude`, `codex`, …);
`queued` is true when the turn waits behind a running one.

`queued: true` means the message has no turn of its own yet. It may still join the running
turn: a steer, or a message read together with the turn's own at its start. The live turn's
`read_rows` (Rust Host contract 185), `queue-updated` (`queue_started`) and the message's own
`/log` row's `read_into` (Rust Host contract 189, feature `read_into`) tell that later; the answer to the send never
changes.

Where the turn's trace sits on the state events:

- `agent-state` at a turn's start (`thinking`) and end (`done`, `failed`, …) carries it as
  `detail.trace_id`.
- `agent-state` that is the queue's notice that a waiting message's turn started carries it at
  the top level, `trace_id`, beside `client_msg_id` and `queue_started: true` (and
  `queue_remaining`); it has no `detail`.
- `agent-activity` carries no trace: it is the agent's current activity, and the newest event
  replaces the one before.

At a hand-over from one turn to the next queued one, the events of that moment may come in this
order: the queue's started notice for the new turn (top-level `trace_id` of the new turn), then
the previous turn's `agent-state` `done` (`detail.trace_id` of the previous turn) with its
`agent-activity`, then the new turn's `agent-state` `thinking` (`detail.trace_id` of the new
turn) with its `agent-activity`. A client tells the turns apart by these traces, never by the
kind alone: a `done` ends only the turn its trace names. The order is older than contract 189
and the apps follow it; it is documented, not changed.

A routed send (`hands_free: true`, or `POST /orchestrator/route-delegation`, which
answers the same way) replayed with the same `client_msg_id` answers what the first
answered: the same `orchestrator.action`, `session`, `dispatch`, `decision_id` and
`decision`, and the FIRST request's `trace_id`; the model is not asked again. A send
first answered before this answers `decision_id` and `decision` null and its own
`trace_id`, as before. Same fields, so no contract change.

`200` means accepted, not delivered. Delivery is proven when a `/log` response
contains a turn with id `u-<client_msg_id>`. A client that wants a delivery
indicator should treat a send as failed if that id has not appeared within
about 20 s, unless the answer said `queued: true`: such a send waits as an item
of `GET /turn-queue` (with the same `client_msg_id`) and becomes a `/log` row
only when its turn starts, however long that takes. Draw it as waiting, at the
end of the chat, while it is in the queue; drop it if it is in neither the queue
nor `/log` (it was deleted).

### 5. Stop: `POST /stop`

`{"session": "rachel"}`. Terminates the running turn, records an
`interrupted` state, pauses the queue (until the user's next fresh message or a
resume), and broadcasts `agent-state` and `queue-updated`. Response:
`{"ok": true, "terminated": n}`.

On the Rust Host (issue 747) the user's Stop lets the user's messages that were
already waiting run, oldest first, and they do not end the pause: after they ran,
the queue is still paused until the user's next fresh message or a resume. The
response's `queue_paused` is the queue as the Stop left it, and `GET /turn-queue`
says the same afterwards. The stopped turn's `interrupted` state is told once on
the event stream (one `agent-state` event per Stop). The messages the Stop lets go run next
read together, as they would without a Stop (feature `queued_read_together`): the first
that starts takes the others in at its start, although `paused` is `true`, because the
hold covers only what comes after them (issue 875). A message sent by hand past a hold
(`POST /turn-queue/<id>/send`), or one that takes over a turn after a Stop, reads in only
itself: what the hold keeps stays held.

**The Stop in one sentence** (Rust Host contract 184, feature `stop_receipt_text`, issue
811). The response adds `text`, one sentence for people: `"Stopped."`. It says only what
changed and stays true in the chat's history: it carries no count of the messages that
waited, which went stale once they had run (issue 868). The counts are in the fields
(`queue_paused`, `goals_paused`, and `GET /turn-queue`). Every app that learns of the Stop
without having sent it gets the same sentence as `stop_text`: on the agent's `activity` (the
snapshot's row and the `agent-activity` event) for as long as the Stop is its latest state,
and in the `detail` of the Stop's `agent-state` event. Show this line in place of the fields it is built from; `queue_paused`,
`goals_paused`, `stop_actor`, `stop_actor_verified` and `stop_reason` stay for apps that act on
them. A Host without the feature sends neither field.

Related: `GET /turn-queue?session=` lists queued turns; `POST /turn-queue/<id>/send`
releases one. Each item is `{id, text, enqueued_at, synthesize_audio, client_msg_id,
sent_at, kind}` (the last three from Host contract 115): `sent_at` is ISO,
`kind` is `waiting` (a send that met a busy agent) or `later` (its sender asked
it to wait). Each item also carries `status` (optional; `queued`, `claimed` or `started`): a
`started` item is already being read, by a steer into the running turn or by its own turn,
and is no longer waiting; it leaves the list once its row is written. A message steered into a
running turn is never lost: it counts as read only on the tool's own evidence that the turn
read it (Claude Code's replayed echo of it, or its session file after a restart; agy-acp's
echo; a Codex or Muse lane's user message for it; on an OpenCode lane, as an answer starts,
a message id that sorts at or before the answer's parent, and at the recheck the order OpenCode
stored it in, before the message its answer names, also through OpenCode's own compaction),
and otherwise it runs once as a turn of its own; a message that was read shares the fate of
the turn it was read into. Each item also says who it is from: `origin`, the stored value (an open set:
`user`, `oracle`, `agent`, `automation` for a goal wake or a schedule, `janitor`,
`heartbeat`, ...), and `sender`, `{agent_id, name}` when an agent sent it (`name` is `null`
once that agent is gone), else `null`. A user's send from another device is
`origin: user` with `sender: null`. An app that finds no `origin` is talking to an older
Host and draws only its own sends (R182, issue 491). `PUT /turn-queue/<id>` (`{"text"}`) edits and `DELETE /turn-queue/<id>`
deletes an item of either kind until its turn starts; after that both answer
404. Each sends `queue-updated` with the item's `client_msg_id`, `origin`, `sender` and
`queue_change`: `edited` (with the new `text`) or `deleted`. A goal wake the Host retires
sends `queue-updated` with its `client_msg_id`, `origin` and `sender` too.

**The app's audio setting where a message is changed or an answer is given** (Rust Host
contract 171, feature `spoken_when_asked`). `PUT /turn-queue/<id>` takes an optional
`synthesize_audio` (bool) beside `text`, and `POST /turn-queue/<id>/send` takes an optional
body `{"synthesize_audio": bool}` (an empty body is still accepted; a body that is not JSON
answers 400 `invalid JSON body`). The value sent replaces the item's own flag, so send the
app's current setting: the one the item was queued with is stale if voice was turned on or off
since. Absent or `null`, the item keeps its flag. A Send now that is refused because a turn
still runs (409) has already applied the flag, the item waits with it, and `queue-updated` is
sent. An item a turn gave back to the queue, whose row is already in the conversation, keeps
its own flag on a Send now. `POST /decisions/<id>/resolve` takes an optional `synthesize_audio` (bool):
the message the answer becomes for the agent is spoken only when it is `true`; absent or
`null`, it is not. Any of the three answers 400 `synthesize_audio must be a boolean` for another type.
Older Hosts ignore the field: on Send now and reword they use the item's flag, and on a
resolve the answer is not spoken.

**A waiting message is read into the running turn, or takes it over** (Rust Host contract
197, feature `queue_steer`, issue 867). Both act on one of the owner's waiting messages
(origin `user` or `oracle`) while a turn runs, and take no body. A message already being read
into the turn can do neither. Every refusal is `{"error": words, "code": code}`.

- `POST /turn-queue/<id>/steer` reads it into the running turn now, as a send of it would
  be: the user's older waiting messages go in first, oldest first. `202 {"ok": true,
  "session", "queued": false}`; its `/log` row then carries `read_into` with `at: "steer"`.
  `409` code `not_steerable` while the turn cannot take it now (none runs, its tool takes no
  steered words, not yet, or not any more): it waits on, untouched. `409` code
  `left_for_later` for a message its sender left for later (`kind: later`): it waits for a
  turn of its own; offer steer on `kind: waiting` items only.
- `POST /turn-queue/<id>/take-over` ends the running turn as stopped for a newer message,
  exactly as when the owner's message is said direct (`owner_preempts`), and runs that message
  next, at once, in the same conversation, so the model sees what the cut turn did. The queue
  is not held (a plain Stop holds it); what else waits goes on after it, and a cut turn's
  messages it had not begun to answer wait behind it. A Stop sent after the take-over holds
  the message with the rest. A take-over asked after a Stop, while the stopped turn is still
  ending, is the user's own request for that message: it runs when that turn is over, past the
  Stop's hold, as a Send now does, and what else waits stays as the Stop left it. Where the cut turn was not a person's (another agent's, a
  schedule's), the agent is left the same note to take that work up again. `202 {"ok": true,
  "session", "taken_over": true}`; `409` code `no_turn_running` when no turn runs (send the
  message instead); `409` code `turn_not_cuttable` while the turn is a Codex native goal's own
  or the tool's compaction (stop it instead).

Both answer `404` code `not_waiting` for an id that does not wait or is being read in, and
`409` code `not_the_owners` for another sender's message. `queue-updated` and the turn's end
follow as for a send or a Stop. Which to offer: the live turn's `steerable` ([Live
items](live-items.md) §1.4), also on `GET /turn-queue` as `steerable`: `true`, offer steer on
the owner's waiting messages; `false` while a turn runs, offer take-over. An older Host has
neither: offer nothing.

**What Send does while the agent works** (Rust Host contract 208, feature `send_while_busy`,
issue 920). One owner setting of the Host's, the same in every app:

- `GET /send-settings` answers `{"while_busy": "steer"}`. The value is `steer` (Steer now, the
  default), `after_turn` (After the turn) or `take_over` (Stop and send). A full device, the
  Host's token and a limited device may read it.
- `POST /send-settings` with `{"while_busy": "..."}` (the owner's token or a full device; a
  request with an agent's turn token is refused 403 `agents_may_not`) answers the setting and
  sends every client `{"type": "send-settings-updated", "while_busy": "..."}` when it changed.
  Another value, or none, is refused 400.

`POST /send` takes `while_busy` (one of the three; another value is refused 400). An app that
knows the feature sends the setting's value with every send, or the user's choice for that one
send. Without it a busy send behaves exactly as before. Only the user's own send said to the
agent acts on it (origin `user` or `oracle`, not `queue_if_busy`, not another agent's, a
schedule's or an automation's send, which wait as before whatever they name), and only while
a turn runs:

- `steer`: read into the running turn as above. Where the turn's tool cannot take words during
  this turn at all (a backend without steering, a Codex, Muse or OpenCode turn whose chat lane
  is off or that runs in a process of its own beside the lane, a terminal open on the agent's
  tool, a Claude Code or `agy-acp` turn whose result came), the turn is stopped and the send runs
  next, as a take-over. Where the tool will take words but not yet (its process or lane not
  ready), the send waits and is read in as soon as the turn says `steerable`; if the turn ends
  first it runs next. A send that names an attached file or begins with `/` waits for its
  own turn.
- `after_turn`: waits for the running turn and runs next, also where it could be read in, and
  also behind a turn that is not a person's. It stays a waiting message: the user can still
  steer it or have it take over (`POST /turn-queue/<id>/steer`, `/take-over`). Newer sends
  wait behind it in the user's message order.
- `take_over`: stops the running turn now and runs the send next, as `POST
  /turn-queue/<id>/take-over` does: the queue is not held, and a cut turn that was not a
  person's leaves the agent its note.

A turn that cannot be cut (a Codex native goal's own turn, the tool's compaction or summary for
a move, where `POST /turn-queue/<id>/take-over` refuses `turn_not_cuttable`) and cannot take the
send now is waited for, whatever was asked: `steer` or `take_over` answer `while_busy:
"after_turn"` with reason `turn_not_cuttable`. Where such a turn takes words now, `steer` reads
the send in as usual. Where a conversation fork answers the user beside
the agent's own turn (feature `conversation_fork`), `steer` keeps that; `after_turn` waits.

While backend Transit holds the queue, sends wait in ordinary queue order. The Host suspends
automatic steering and take-over at the source, including pending steering retries. A send
that arrives during the hold has no `while_busy` or `fallback` in its receipt.

The send's answer then carries `while_busy`, what the Host did (`steer`, `after_turn` or
`take_over`), and, where that is not what was asked, `fallback`:

```json
{"ok": true, "queued": true, "while_busy": "take_over",
 "fallback": {"from": "steer", "to": "take_over", "reason": "not_steerable",
              "text": "This agent can't take a message mid-turn: stopped and sent"}}
```

`reason` is `not_steerable` (the tool cannot take words in this turn), `not_words` (a file or
`/` command, `to: after_turn`) or `turn_not_cuttable` (the turn can neither take it now nor be stopped, `to: after_turn`, "This turn can't be stopped: your message waits for it");
show `text` for a reason you do not know. `while_busy: "steer"` with `queued: true` means it
waits to be read in. A send that found no turn running, or that is not the user's own,
carries neither field. An older Host has no `/send-settings` and ignores `while_busy`: keep the
behavior above and show no setting.

**The user's word goes first** (feature `queue_user_first`). An agent takes one
queued item each time a turn ends. An item that carries the user's own word is
taken before the others: a send whose origin the Host resolved as `user` or
`oracle` (a send made from an agent's own turn never is, whatever origin it
names); the Host's delivery of a card the user answered in the app, or that a
session in `[agents] decision_on_behalf_sessions` answered on the user's
behalf (not one that expired); and a message sent from the own turn (its
verified `X-Clarp-Turn`) of a session the owner named in `[agents]
front_desk_sessions`, the front desk that relays the user's words. Such a
relay keeps origin `agent` and its sender: it reads and notifies as an agent's
message; it goes first in line, and under hidden coordination it is never left out. A request that only
names a front desk, without that session's turn token, gets nothing. Among themselves such items keep the order they were sent; every
other item keeps its order behind them. An item already taken once (its launch
failed, or the release drain handed it over) is not overtaken. Nothing else
changes: a Stop's pause still holds what it held, the release drain's fence
still holds everything, and the user's items are first when the queue moves
again. `GET /turn-queue` lists `items` in the order the Host takes them, so a
user's item that arrives moves the others one place down; `revision` and the
`queue-updated` event's `queue_revision` change with it. Other agents' messages
still run: the user's items in front of them are only the few the user sent.

**The user's waiting messages are read together** (Rust Host contract 169, feature
`queued_read_together`). When a turn starts for a message of the user's (origin `user` or
`oracle`, said to the agent, not another agent's words) and more such messages wait directly
behind it, the turn takes all of them: its tool is given one prompt that says the user sent
these while the agent was busy and holds each message in the order sent, numbered `[1]`, `[2]`,
and so on, with nothing else added. Each of them leaves the queue as a started item
(`queue-updated` with `queue_started: true` and its `client_msg_id`) and is a `/log` row of
its own, in order after the first and before the answer, with its original `sent_at`. The
answer is one turn: its rows and its end are on the first message's turn. The run stops at the
first item that is not such a message (an agent's message, one left for later, one sent now,
one a Stop holds, one in a call), which keeps its own turn. A retry of the turn gives the tool
the same prompt again, and no takeover replaces such a turn. When the turn ends before its tool
did anything for them (wrote words of an answer or used a tool, in any attempt), by anyone's Stop but the user's own (an agent's, a routine's, a newer
message sent now) or because its process was lost, the messages it took after the first go back
to the head of the queue, in order (behind a message sent now): each is an item of
`GET /turn-queue` again, announced by `queue-updated`, while its `/log` row stays where it was,
and the turn that takes them again writes no second row; `PUT /turn-queue/<id>` refuses to
reword such an item (409), so its row and what the tool is given stay the same words. A turn that
had begun its work, and the user's own Stop, end them with the turn, as a message steered into it
ends. While a turn runs that cannot take such a message now (the tool cannot be steered,
as on Antigravity, or on Codex without its chat lane, or a steer was not possible), its `GET /turn-queue` item carries
`read_together: true`, as does the `queue-updated` event it joined the queue with: draw it as
queued, to be read with the user's other waiting messages when the turn is over. It is also
`true` while a turn waits for its next attempt: such a message heads the next turn, with the ones
behind it. The field is
`false` on every other item and absent on other events; an older Host sends neither, and takes
one item per turn.

**An agent that moved to another Host** (feature `agent_moved`). When another Host (the
Rust Host) has imported an agent and taken up its native session, it marks the agent moved:
`POST /agent-moved {"session", "moved_to": {"host", "id"}}`, and takes the move back with
`"moved_to": null` (an import rolled back, an agent that returns). Only a full device or the
administrator may: a request with an agent's turn token or a peer Host's header answers
`403 {"error": "agents_may_not"}`, a limited device `403`. Each answers
`{"ok", "session", "changed", "moved"}`; the same call again changes nothing (`changed: false`),
and a mark to another place while moved answers `409 {"error": "already_moved"}`.
Setting a mark answers `409 {"error": "runtime_not_ready"}` and sets nothing while the
runtime that owns turns does not report the `agent_moves` capability in its status (a
runtime of an older release would ignore the mark); taking a move back is always allowed.
While an agent is moved no turn of it starts here, by any door: `POST /send` (and every relay
through it: `clarp-admin prompt`, a parent steering a helper, a peer Host's request) and
`POST /turn-queue/{id}/send` answer `409 {"error": "agent_moved", "moved_to": {host, id},
"moved_at"}`, and the Host's own wakes (schedules and self-prompts, goal wakes, janitor wakes,
decision deliveries) are refused at the same admission. Compaction and the interactive
terminal are refused too. Items already queued stay queued, are not dispatched, and run in
their order when the move is taken back. A turn already running when the mark is set is not
cut. Snapshot rows carry `moved`: `{"to": {"host", "id"}, "at"}`, or `null`; an `agent-roster`
event with `kind: agent-moved` follows each change.

### 6. Voice

**In:** `POST /transcribe` with the audio body (`Content-Type` of the
recording, e.g. `audio/webm`), headers `X-Hands-Free: 1` for dictation,
`X-Transcription-ID: <uuid>` for idempotent retries, `X-Transcription-Model`
to pick a model. Response includes `text` and `trace_id`; it carries no
`transcription_id`. The transcription id is the client's own `X-Transcription-ID`
(the Host mints none when the header is left out). Pass `trace_id`, and that id
when you sent one, on the following `/send`.
When the engine cannot be handed the agent's language set (a set such as `no,en` goes only
to Google Chirp or ElevenLabs Scribe), the Host stays within what the owner chose for
transcription: its selected engine when that one takes the set, else its own engine when its
model declares the agent's languages (a model that declares none: unless it is a `.en`
model). An engine this recording already went to and that failed is not sent it again.
The response then adds `engine_fallback`:
`{"from", "to", "reason": "language_set", "languages"}` (`languages`: the codes the engine was
handed, or `"detected"`). Otherwise it answers `422`
`{"error": "language_set_unsupported", "message", "engine", "languages", "engines", "reasons"}`,
where `engines` are the engines that can take a set and `reasons` says in words why none of the
owner's engines could take over (the Host's own engine being off or unavailable is one such
reason, never a 500): show `message`, it says what to change. A
recording is never sent to a provider the owner did not choose for transcription.
An agent's engines are tried in order, each once, and never the same recording to one provider
twice: a provider the recording reached (it answered, or failed after the audio left) is not asked
again with another of its models. A refusal before any audio left (a language set the engine cannot
take, no key, an unknown model) does not use up its provider, so its next model may still try.

In a group call (feature `call_transcription_policy`), a clip captured for a
participant also sends `X-Clarp-Call-Id: <call_id>` and
`X-Transcription-Session: <that participant>`. The Host checks them before any
transcription and refuses with no transcript: 400 `bad call id`, 404 `unknown
call`, 403 `not your call` (another device or Host), 409 `call ended` (+
`call_id`, `reason`), 409 `not a call participant` (+ `session`). A valid one
answers with `stt`: `{language: {value, source}, engines: {value, source},
effective_engine, attempts: [{engine, outcome, language, ms|reason}],
language_adapted, requested_model}`, sources `agent | call_policy | device |
global`; `attempts[].language` is the language the Host handed at that
engine's boundary (`auto` = no constraint handed, not a detection; `null`, or
no `language` on a skip = the boundary was unobserved, never a statement that
the engine was or was not invoked). `attempts[].outcome` (`ok`, `error`, `skipped`) and a
skip's `reason` (such as `language_incompatible` or `provider_already_sent`) are open sets: a
client shows a value it does not know as plain words and keeps the answer. With a call policy
configured, when no
engine can take the call language the clip is refused, with no provider call:
409 `{"ok": false, "error": "no compatible engine", "language", "engines",
"attempts"}`. A stored call policy that can never work is refused the same
way for every call clip: 409 `{"ok": false, "error": "call policy invalid",
"call_policy_error", "language", "engines", "attempts": []}`. A configured
language set skips ElevenLabs Scribe, which would drop it. Multilingual or
unknown local engines never receive the code, so they are skipped when a call
policy is configured. Without a call policy,
in-call transcription is unchanged. The transcription settings take `call_languages` and
`call_engines`, refuse a combination that can never work, and read back
`call_policy_error`. A settings save writes only the keys it names (an
omitted key is left as stored); an explicit `null` for `engine` or
`turn_taking` is refused with 400. Without the header nothing changes. See
[group-calls.md](group-calls.md).

**Out:** an `audio` event announces a clip. Pick a source in this order:

1. `playlist_url` (HLS) when present: assign it to an `<audio>` element.
2. `stream_url` of the form `/clips/<id>/stream` (progressive HTTP): assign it.
3. `url` (`/audio/<file>.mp3`): the complete file, always playable.

Acknowledge playback with `POST /clips/ack` `{"clip_id": …, "status":
"queued | play-start | play-ok | play-fail", "error": "…", "trace_id": "…"}`.
`GET /clips/recoverable?session=` returns recent clips a client that was
suspended may still want to play.

**Oracle standby: `oracle_v2.standby`** (Host contract 110). An Oracle call
created over WebRTC with an API key may run with GPT-Live standby when the Host
sets `[openai] live_idle_timeout_s` (5 to 60; it ships at 0, off). The Host then
relays the provider's `session.paused` and `session.resumed` as one event on
the call's event stream:

```json
{"type": "oracle_v2.standby", "active": true}
```

`active: true` means the provider paused inference after that many seconds
without an input or output transcript; `active: false` means speech woke it and
it is ready again (the provider also says this at the first wake). The call stays
connected throughout and keeps its session: **keep sending microphone audio while
in standby**, because only speech wakes it (muting the microphone does not pause
it, and a muted call cannot wake). The first answer after a wake may take a little
longer. No other path sends this event: the default Oracle and the WebSocket
Oracle hold a WebSocket, and an agent Live call never uses standby. A client that
does not know the event ignores it; nothing else in the call changes.

`oracle_v2.usage` adds `active_seconds` and `paused_seconds` (numbers or null):
present only when the provider reports the breakdown; `voice_estimate_usd` then
prices active time at $0.05 and standby time at $0.02 a minute.

### 7. Focus: `POST /select`

`{"session": "rachel"}` makes that agent the server-wide focus (hands-free
routing target) and broadcasts `agent-focus`. Clients that follow focus must
apply the broadcast, not re-post `/select`, or two clients loop.

### 8. Agent lifecycle

- `GET /agents` — session-keyed map of live agents (a subset of the snapshot).
- `POST /agents` — create, relaunch, or fork: `{"name", "voice_id",
  "backend", "cwd", "model", "effort", "replace_sid" (to relaunch),
  "session" (an id asked for a new agent, honoured only when unused),
  "resume_session_id", "fork_session_id", "avatar_symbol", "personality",
  "parent", "role"}`. `parent` is the creating session or agent id and
  `role` is `agent` (default) or `helper`; a helper needs a parent, and a
  fork without `parent` records its source agent. Self-parenting and cycles
  answer 409 (`self_parent`, `parent_cycle`); an unknown parent 404.
  Answers `{"session", "persona", …}` and broadcasts `agent-roster`. A
  relaunch of an agent whose turn is running stops that turn first (its
  `agent-state` is `interrupted`, detail `source: "restart"`), so its answer
  never goes into the conversation the relaunch ends; unlike a Stop it holds
  nothing, and what waited behind the turn runs in the new conversation.
- **A Codex agent on a model provider of its own (Rust Host contract 170, feature
  `codex_own_provider`).** `POST /agents` also takes `codex_home` (an absolute directory) and
  `codex_provider` (the name its `config.toml` defines the provider under), both or neither,
  for a `codex` agent, and `cloud_speech` (bool). `POST /agent-provider` `{"session",
  "codex_home"?, "codex_provider"?, "cloud_speech"?}` changes them later: what it leaves out
  stays, empty or null `codex_home` and `codex_provider` let the binding go, null
  `cloud_speech` returns to the default. It answers `{"ok", "session", "backend",
  "codex_home", "codex_provider", "cloud_speech"}`, and 400 `invalid_codex_provider` (with a
  `message`) when half a binding is given, the agent is no Codex agent, or the home is no
  directory. Each turn of a bound agent runs with `CODEX_HOME` set to that home and
  `model_provider` set to that provider (exec, chat lane and goal lane alike). A turn whose
  home's `config.toml` does not set `model_provider = "<codex_provider>"` and define
  `[model_providers.<codex_provider>]` is refused before Codex starts; a turn whose Codex
  reports another provider for its thread is stopped at once. Both end the turn as the
  failure kind `provider_mismatch`, never tried again, with the reason "This agent's turn was
  stopped: it ran, or would have run, on another model provider than the one it is bound to.
  Check its Codex home and provider" and the Host's words of what it found below it. A bound agent
  takes any model name (its provider's deployments), runs on its `config.toml`'s model when
  it names none, takes its sessions (`resume_session_id`) from its own home, and cannot be
  moved to another tool (`POST /agent-transit` answers 409 `own_provider`). `cloud_speech`
  defaults to true, and to false for an agent with `codex_provider`; when false nothing the
  agent says reaches a speech provider in the cloud: its lines are not spoken, nothing is
  made in its voice, `POST /preview` for it answers 409, live calls and live rings for it
  answer 409 `cloud_speech_off`, the Oracle is told none of its words, and what is said to it is heard only by the Host's own engine (`POST /transcribe` and a call's clips answer 409 with a sentence where there is none; `GET /stt/stream` answers 409). The Host's own model calls leave a bound agent out: no janitor scope holds it, its tools are explained without a model, and the goal keeper (also of a bound helper), label checker, router and other agents of a call leave its words out. Pushes, questions and the Live Activity of a bound agent carry only a neutral line ("<name> answered", "<name> asks", "<name> is working"). An exec turn whose rollout in the agent's home names no provider within 3 seconds of its first item, or is not there at all within 30 seconds, is stopped, and one whose provider is still not verified when its process is gone (Codex may flush its rollout after the turn's end) fails closed as `provider_mismatch`, its answer not shown; this only detects, the launch settings are what prevent. What other agents read of a bound agent: see the next item (Rust Host contract 179, feature `bound_privacy`; before it, every agent read every word). The snapshot row
  carries `codex_home` and `codex_provider` when the agent is bound, `cloud_speech` (the
  value in effect) when it is bound or the choice was set, and `readers` (below).
- **Who reads a bound agent's words (Rust Host contract 179, feature `bound_privacy`).**
  Its words are read by its owner (a paired device, from any page it reads; the
  administrator's token presented without `X-Clarp-Turn`), by itself and by every agent
  bound to the same `codex_home` and `codex_provider`, and by the agents its owner lets in,
  listed as agent ids in `readers` on its snapshot row. Its forks and the helpers made with
  it as their parent (`POST /agents` with `parent`, `clarp-admin agent create --parent`)
  are bound as it is, unless the request binds them itself; a helper of it on another tool
  is refused (409 `own_provider`). Every other reader sees that it is there, its name and
  its state, and none of its words. Such a reader is a request that presents another
  agent's `X-Clarp-Turn` (any token beside it), an agent's tool token without a turn, or a
  request with `X-Clarp-Peer` (another Host; a Rust Host sends it on its peer reads). For
  such a reader, on every `GET`:
  - A read that names the agent (`session` or `agent_id` in the query, its session in the
    path, an artifact it made, a plan of its) is refused: `403 {"error":
    "bound_conversation", "message": "<name> is bound to a model provider of its own …"}`.
    This covers `GET /log`, `/live`, `/turn-queue`, `/agent-goal`, `/task-plan(s)`,
    `/goal-ledger`, `/artifacts`, `/message-tool-details` and the rest.
  - Every JSON answer of a read of agents' words (`GET /agents/snapshot`,
    `/agents/archived`, `/attention`, `/background-jobs`, `/teams/<id>/messages`, `/calls`,
    `/status`, `/live`, `/orchestrator/decisions`, `/controller-actions`,
    `/oracle/delegations`, `/goal-ledger/delegations` and others) has each object that is
    the agent's with every text emptied, lists of texts emptied, and `words_withheld: true`;
    ids, sessions, `persona`, states, kinds, addresses and times stay. An object is the
    agent's where one of these names it: `session`, `agent_id`, `agent_session`,
    `source_*`, `sender_*`, `requester_agent_id`, `requested_session`, `target_*`,
    `delegate_*`, `principal_*`, `owner_*`, `answer_session`, `reply_to_*`, `actor_*`,
    `helper_session`.
  - `GET /events`: each event of the agent is blanked the same way, judged frame by frame
    against the fleet as it is then, so a stream opened before an agent was bound is
    filtered from then on, and a reader the owner stops reads no more.
  - Answers that cannot be blanked (files, terminals, recordings, clips, gallery images,
    sockets, the vocabulary mined from conversations) are given where the read names only
    agents this reader may read: `/agent-file` and `/agent-files` and `/stt/stream` by their
    `session`, `/terminal/<session>`, `/clips/<n>/…` by the agent whose speech the clip is,
    `/media/<asset>` by the chat the image was shown in. Where the read names no agent the
    reader may read, or the route cannot say whose words it serves (`/dirs`,
    `/past-sessions`, `/server-terminal`, `/audio/<name>`, `/media/`,
    `/transcription-audio`, `/calls/ring/live`, `/oracle/v2`, `/vocab/*`, a clip still
    being made), it is refused while the Host holds a bound agent this reader may not read.
    A read of words that names readable agents and answers other than JSON (an artifact's
    page) is given; one that names none is refused the same way. A route the Host has not
    classed is treated as one that cannot say whose words it serves.
  - The agents' own tools ask the same: `clarp-goal`/`clarp-agent-tasks` about it, and
    `clarp-agent-artifacts list|wait|form-events|report-history|attention` about it, exit
    77 with `bound_conversation`; JSON a tool prints is blanked as above.
  - A message it sends to such an agent (`clarp-admin prompt`, a request's reply, a helper's
    report) arrives as "<name> sent you a message. Its words are withheld: …", and the send
    answers `words_withheld: true`. A delayed prompt it schedules (`--delay`) for another agent
    goes out under its name when it is sent, whatever `--from` says; one to itself on this
    Host keeps its `--origin` (with `--server` it goes out under its name, and is refused). `clarp-admin prompt --server` from
    it (or naming it as the sender) is refused (409 `bound_conversation`). Its `<team>`
    updates reach such members' briefs (and a leader's tick) as "<name> posted an update
    (words withheld: …)"; an update whose sender or reader the Host cannot place is
    withheld the same way (the user's own posts always read).
  - `POST /agent-provider` takes `add_readers` and `remove_readers` (lists of sessions or
    ids) and answers `readers` (sessions). From the owner the change is made at once. From
    an agent (its turn), `add_readers` makes one decision card per agent, in the asking
    agent's chat ("Let X read B's conversation?"), listed in the answer as
    `asked: [{reader, artifact_id, decision_id}]`. An agent's `remove_readers` is 403
    `owner_only`; an agent asking a reader of an agent that is not bound is 409 `not_bound`.
  - Its binding is its owner's. On `POST /agent-provider`, a change of a bound agent's
    `codex_home`, `codex_provider` (letting it go included) or `cloud_speech` asked by
    anyone but the owner is not made: a card in the asking agent's chat ("Unbind B from its
    provider?" or "Change B's provider?") is listed under `asked` as
    `{binding, artifact_id, decision_id}`. A caller with no turn to ask from is 403
    `owner_only`. The owner's own call changes it at once. `POST /agents` that starts a
    bound agent again in place (`replace_sid`) with another binding is 409 `own_provider`
    for anyone but the owner.
  - The cards: the Host keeps what each card asks under the decision's id, never on the
    card, and acts only on a card it keeps such a question for: a card an agent made itself
    with a payload or reference of its choosing changes nothing. It acts once, when the
    owner's answer changes the card (a resolve sent again does nothing), and only on his
    own tap in an app: an answer given on his behalf by any agent (`on_behalf_session`,
    the front desk included) is not taken. Asking the same question again answers the card
    that still waits; once that card is answered or gone, a new one is made.
    `clarp-admin agent provider --session B --reader X[,Y] | --no-reader X` is the tool.
  - Not covered:
    - Anything run with the administrator's token and no `X-Clarp-Turn` reads as the owner.
      That includes every agent tool run outside a turn (the tool shim falls back to the
      installed file's administrator token: a timer, a delayed prompt as it is sent, a
      durable background job, a subprocess without the turn's environment), and the scripts
      of the `clarp-agent-admin` and `clarp-adopt` skills, which read `[server].auth_token`
      and present no turn. Such a run reads a bound agent and may rebind it as the owner.
    - An agent on the same machine that reads the Host's configuration (its administrator
      token) or the agent's files.
    - A Python peer Host, which sends no `X-Clarp-Peer` on its reads and is answered as a
      paired device.
    - On Rust Host contract 216, goal, decision and artifact changes using the tool token
      check that the agent may read the target's words before returning its document.
      Queue controls using that token require a signed turn and apply the same bound
      privacy rule when resolving the target. A Stop or queue action from an agent
      keeps its verified identity. Voice writes require a signed turn for the tool
      token and check the target agent again when applying the change. Signed agents
      edit the shared persona catalog under its existing contact and built-in rules.
- `POST /agent-helper-state` — `{"session", "state": "done"|"failed"|"running",
  "by"?}` marks a helper. `by` is the marking agent and must be the helper's
  parent; without it the mark is the user's. An agent-origin `/send` from a
  helper to its parent moves it to `reported` on its own, and one from the
  parent back to a reported helper returns it to `running`.
- `POST /agent-notes` — `{"session", "text", "note_id"?}` (`clarp-admin
  tell-user`): an agent's note to the user, written into its own chat as a
  row of its running turn (see Provenance: a note). Accepted only from that
  agent's own running turn, proven by its turn token (`X-Clarp-Turn`): a call
  without one answers 403 for every caller (a device, a peer Host, the Host's
  own token), so does another agent's token, and a call outside a running turn
  answers 409. `note_id` (up to 64 of
  `a-z0-9-_`) makes a retry answer the same note. Answers `{"ok", "session",
  "message_id", "trace_id", "created", "notified", "reason"}`. At most 8000
  characters (413); a note with no words answers 400.
- `GET /coordination-settings` → `{"coordination_visibility": "show" | "hide"}`, and
  `POST /coordination-settings` `{"coordination_visibility"}` (a full device): the Host's
  choice whether coordination between agents is shown, default `hide` (out of the way unless
  the user asks for it; earlier releases defaulted to `show`; a stored choice is kept). A string that may
  gain values. `POST /agent-coordination` `{"session", "visibility": "show" | "hide" |
  "default"}`: one chat's own choice (`default` follows the Host, except in a helper's own
  chat on a Rust Host, where it is `show`: every turn of a helper is started by another
  agent, so under `hide` its chat would be empty); it answers
  `{"ok", "session", "coordination_visibility", "coordination_override"}`. Each change is
  written, then an `agent-roster` event (`kind: coordination-changed`) carries the new
  effective value. An event without `session` is the Host's value, which a helper's own chat
  without a choice of its own does not follow: on a Rust Host each such chat is told its own
  value in an event with its `session` right after. The next snapshot's agent rows carry it too
  (`coordination_visibility`, the effective value, and `coordination_override`, the chat's
  own choice or null). A change writes nothing to any conversation. A request that carries
  a turn token (`X-Clarp-Turn`) or comes from a paired peer Host (`X-Clarp-Peer`) is refused
  on both POSTs with `403 {"error": "agents_may_not"}`: an agent may not hide coordination
  from the user.
- `GET /agent-helper-state?session=` — `{"agent_id", "session", "role",
  "parent_agent_id", "helper_state", "helper_completed_at", "archived_at"}`
  for one agent, so a watcher can poll without the snapshot. The Rust Host
  includes `backend` with feature `helper_state_backend` (contract 152).
- `DELETE /agents/<session>` — release the agent (soft delete).
- `POST /agent-mute`, `/agent-snooze`, `/agent-archive`, `/agent-heartbeat`,
  `/agent-voice` — per-agent toggles: `{"session", "<flag>": bool}`.
- On Rust Hosts with `agent_api_status`, a mute or archive change emits
  `agent-roster` with `kind: "mute-changed"` or `"archive-changed"` and the session.
  With `archive_by_anyone` (contract 200) `archive-changed` adds `archived` and, while
  the agent is away, `archived_by`; see below.
  The resulting state and the agent's creation time (`created_at`, epoch milliseconds)
  are available in `GET /agents/snapshot`. A nonexistent explicit working directory in
  `POST /agents` is refused with 400 `cwd_not_found`. Model options report
  `authenticated` when `GET /backend-auth` can establish whether the harness is signed in.
- `GET /past-sessions?backend=&cwd=` (full scope) — resumable backend conversations for
  the start dialog.
- `GET /agent-model-options` — the backend catalogue. `providers.<id>` is
  everything a chooser needs for one CLI: `label`, `detail`, `badge` (a
  bundled mark name), `symbol` (icon fallback), `brand` (`field_top`,
  `field_bottom`, `tint_dark`, `tint_light` as `#rrggbb`), `sort_index`,
  `hidden`, `installed`, the capability flags `supports_fork`,
  `supports_resume`, `supports_steer`, `supports_compact`, `supports_mcp`,
  `supports_routing`, `supports_auth`, `supports_usage`, `login_kind`
  (`none` | `device_code` | `cli` | `api_key`), `effort_ui` (`picker` |
  `hidden` | `folded_into_model`) with `effort_help`, and `models[]` with
  `id`, `label`, `default_effort`, `supported_efforts`, and provenance.
  Clients render this list rather than a bundled enum: cards are the
  installed, unhidden rows (plus the backend an existing agent runs on),
  and every Fork / Resume / Compact / MCP control follows its flag. A flag
  the Host does not send means the client's old default, never "no".
  A row with `runs_through` (DeepSeek's `opencode`) is another card of that row's program and
  sign-in. On a Rust Host with feature `backend_agy_acp` (contract 165) the list has `agy-acp`,
  "Antigravity (ACP)": `agy` driven over the Agent Client Protocol, `runs_through` `agy`, with
  `agy`'s models and sign-in. An agent can be made on it or moved to and from it like any
  backend. `supports_steer` is false, as for Claude: with feature `agy_acp_steering`
  (contract 168) a message sent while its turn runs is read into that turn all the same (see
  [Send a message](#4-send-a-message-post-send)); without it, it waits for the next turn.
- `GET /voices?for=<session>` — voice catalogue with availability.
- `GET /dirs?path=` — directory completion for the start dialog. Answers `{"base", "matches"}`: a path that
  ends in a slash lists the visible directories inside it (absolute paths only); any other path completes its last
  name in its parent. At most 20 matches. A directory that is not there answers no matches.
- `POST /clog` — batched client diagnostics `{"events":[{"event","detail","level","trace_id","clip_id"}]}`.
  With `client_events_kept` (Rust Host contract 146), a bounded store accepts the batch
  regardless of diagnostics settings and answers `{ok,captured,kept,full_capture}`.
  `captured` confirms persistence to the bounded store. `kept` counts the events it took.
  `full_capture` indicates that diagnostics also captured events from the batch.
  Errors, crashes, exceptions, faults, fatal events and hangs keep the preceding 30 minutes
  from their device and stay up to seven days. Ordinary events expire after 30 minutes.
  Capacity is 50,000 events or 50 MiB in total and 20,000 events or 20 MiB per device.
  Oldest events leave first. Details are redacted and capped at 4 KiB. `POST /crash` adds a
  `metrickit_report` row with its counts and file name.
- `GET /client-log?device=&since=&level=&event=&limit=` — full device access required.
  `since` accepts a duration such as `30m` or epoch milliseconds. `level=error` includes
  fault, critical and fatal. `level=warning` also includes warn. The newest matching
  events are returned oldest first in `{events,count}`. Limit defaults to 200 and
  cannot exceed 5,000. `clarp-admin client-log` reads them as JSON lines.

### One agent's change in its roster event, and one agent's row (features `roster_fields` and `agent_row`, Rust Host contracts 182 and 183)

An `agent-roster` event that names one agent once said only `{type, kind, session}`, and an app
read the whole snapshot for it (issue 809). On a Rust Host that lists these features:

- **`roster_fields` (contract 182).** An event of these kinds carries `agent_id` and `fields`:
  the fields of the agent's snapshot row its change moved, with their values as that row has
  them when the event is numbered. Patch the row and read nothing.
  - `helper-state`: `fields` `helper_state`, `archived_at`; and `parent`, the maker's
    `{session, agent_id, fields}` with `fields` `child_count`, `running_children`,
    `background_jobs`, `latest_state` and `status_text` (the maker's line names its helpers
    while it has nothing of its own to say). Patch both rows. A helper whose maker the Host no
    longer has carries no `parent`.
  - `mute-changed`: `muted`.
  - `chat_view`: `chat_view` (the same value as the event's `chat_view`).
  - `agent-transit` as a change of backend begins: `transit`. The event at its end (`done` or
    `failed`) carries no `fields`: the agent's backend, model and what follows from them
    changed; read the row.
  - `transcript-updated` (not a roster event) carries `head_revision` and `conversation_id` as
    the agent's row has them when the event is sent. A client whose cache holds that
    conversation at that revision or later drops the event and reads nothing; otherwise it
    fetches the delta as before. A change that comes while the Host holds the event back (it
    sends at most about four a second for an agent) is in the next one.
  An event of these kinds without `fields` (an agent the Host no longer has, or an older Host)
  is read as before. The values are made by the code that makes the snapshot's rows, so a
  patched row equals a fresh read.
- **`agent_row` (contract 183).** `GET /agents/{session}` answers one agent's row (or a
  janitor's), exactly as `GET /agents/snapshot` has it, put away or not: about 3 kB in place of
  the whole list. A session the Host does not have is 404 `{"error": "agent_not_found",
  "message"}`. A limited device is refused it (403), as it is every route its scope does not
  list: it reads the snapshot. Read it, in place of the
  snapshot, for an event of these kinds, whose change stays in that agent's row:
  `portrait-selected`, `agent-moved`, `stale-work`, `coordination-changed` with a `session`,
  `agent-transit` without `fields`, and a carried kind about a row the app does not hold (one
  put away that `include_archived=0` left out).
- **The snapshot is read** for every other kind (`created`, `forked`, `relaunched`, `deleted`,
  `archive-changed`, `agent-renamed`, `contact-assigned`, `voice-changed`, `voice-profile`,
  `backend-quota`, the personas' and janitors' kinds) and for the reconnect nudge: their change
  reaches other rows or the snapshot's head (a maker's counts, its helpers' states, the voices
  shared, the names in `roster`, `archived_count`).
- **Bound privacy (feature `bound_privacy`).** A reader who may not read an agent's words is
  given its event and its row as the snapshot gives that reader its row: names, states, numbers
  and times kept, words blank, `words_withheld: true`. The event and its `parent` are each
  judged by their own `session`, frame by frame as the stream is sent. `head_revision` and
  `conversation_id` on `transcript-updated` are a number and an id, which such a reader's
  snapshot row has too. A maker's `status_text` names a working helper bound otherwise than the maker (one
  that some reader of the maker may not read) by its session alone, never with its line
  (issue 819), so neither the maker's row nor `parent.fields` carries that helper's words. `GET /agents/{session}`
  of such an agent answers 200 with that row, never 403.

### How far a Host's start has come (feature `host_start_readiness`, Rust Host contract 210)

A release stops one Host and starts the next (issue 935). The next Host answers from the first
moment of its start, and holds what it cannot answer yet until it can: a request is never refused
for being early, and none is answered with what the start has not yet recovered.

- `GET /server-info` and `GET /host/start` answer at once.
- Every agent is read from what its log committed before its own thread opens it, on a
  connection that writes nothing (Rust Host since issue 935's early reads; no new field). Until it
  is open, its row, `GET /log` and `GET /live` are answered from that reading: the conversation,
  its revisions and the running turn (its id, start and the tools it showed) as the Host before
  left them, with no reply that was shown and not stored. An agent whose log cannot be read so
  answers once it is open. What its opening then finds otherwise (a turn that ended while the
  Hosts changed, rows it wrote) is told as any change is: `agent-state` and `transcript-updated`.
- A plain `POST /send` of the owner's in a chat to an agent that is still being opened is first
  checked against what the agent's log committed, as its send checks it: a message the log has
  already is answered as had, a `trace_id` named by the caller that another message has is
  refused `409` as always. It is then kept on disk (`accepted.db`, apart from the agent's log)
  and answered as soon as it is kept, with its `trace_id` and, as the agent's log stood,
  `queued` and `queue_depth` (no `while_busy`: that is decided when the agent takes it). The
  same `client_msg_id` sent again is kept once. The agent takes what was kept for it, in order,
  through its ordinary send before anything else of its mailbox, and lets it go once its log
  has it (one its log has already is had once); if its send answers anything else, it stays
  kept and the agent is not opened. Until then each kept send is shown where the agent's send
  will put it: the first one kept for an agent that was idle (no turn, nothing waiting, the
  mailbox not held) is the newest row of its `GET /log` (its revision above the committed head
  and below what the opening writes, a `transcript-updated` saying so); every other one is in
  its `GET /turn-queue` (answered from the start, with `status: queued`) and is told as
  `queue-updated` with `joined`, behind what waited already. Its turn starts once the agent is
  open. Every other send (in a call, an agent's, the Host's own) waits in the agent's mailbox
  until it is open. A send that belongs to a call (`call_id`, `call_opening`) waits until the
  start is done: the calls are recovered last.
- `GET /agents/snapshot` answers once every agent's row is its own (read or open) and the Host's
  own janitors are installed: no row stands for an agent that is neither.
- `GET /events` answers at once, with the same replay, resync and `Last-Event-ID` rules as after a
  start. A call's ring (`agent-ring`) on it waits until the start has recovered the calls, and
  holds what comes after it on that stream in order, never the stream's answer or what came
  before it: it is shown to whom the recovered calls say.
- Every other route answers once the whole start is done (the gallery, portraits, janitors and
  calls recovered).

`GET /host/start` (the owner's token) says, beside its counts, which run of the Host answers and
how far its start has come; both fields are always there together:

```json
{"instance": "019a6e2f3b10", "stage": "agents", "agents": 664, "opening": 0, "broken": 0,
 "left_out": {}, "not_run": {}, "judged_when_read": true}
```

`stage` is `starting` (the Host answers its liveness, and the roster once every row is its
own), `agents` (every agent is open) or
`started` (the start is done). `instance` is the run, as `GET /live` names it `epoch`: a new run
is a new Host. `install-host` holds an install or rollback good only once the run that answered
first says `started`; another run answering in between is a start that failed. A Host before
contract 210 answers nothing until its start is done and says neither field: its answer is its
start done.

Where `clarp-host.socket` holds the Host's port (install-host since issue 935), the listener
survives a restart: a connection made while one Host stops and the next starts waits in the
socket's queue and is answered by the next Host, never refused. An open event stream still ends
when its Host stops (its last frame `host-updating`) and is reconnected by the app, with the
`Last-Event-ID` of the last frame it read.

Event numbers do not repeat across runs of a Host while its disk accepts their reservation: each
run reserves its numbers on disk before it gives any out, above every number an earlier run may
have given out, whether that run stopped, failed to record its stop or crashed. A stream resumed
with an earlier run's number is then always told it missed something (`agent-roster` with
`resync`, `truncated` on `compact=1`) and reads the snapshot again. Where the disk refuses the
reservation, or the file that holds it is there and cannot be read (it is then kept as it is), the
Host says so once in its journal and numbers its events unreserved: the run after it, whether it
follows a planned restart or a crash, may give out some of those numbers again.

### Whether an agent can answer now (feature `agent_availability`, Rust Host contract 206)

Every agent row of `GET /agents/snapshot` and `GET /agents/{session}` carries `availability`
(issue 918), so an app can show one calm line with the reason and the expected wait. What
follows is the meaning from Rust Host contract 213 (`contract.host`; no feature of its own): the
line says only what keeps the user waiting. On a Host with `agent_availability` below 213,
`busy` ("Busy · N messages ahead of you", or "Busy") is any running turn, `queue_ahead` is
`queued_turn_count`, and a turn's first start is `restarting`.

```json
"availability": {
  "state": "busy",
  "text": "Compacting · 2 messages ahead of you",
  "since_ms": 1795670000000,
  "back_at_ms": null,
  "queue_ahead": 2,
  "last_alive_ms": 1795670004000
}
```

- `state`, one at a time, in this order of precedence:
  - `usage_limit`: no account can take the agent's turn now. The pool may hold a turn before
    its backend launches. A turn also waits here when it has an account failure and no other
    seat would take it, or when the agent is idle and its row's `backend_quota` says `exhausted`; or its
    last turn ended failed with kind `usage_limit` (any tool) and no other seat would take the
    next (shown for up to five hours when no reset is known; the next turn tells again).
  - `switching_account`: its turn waits while the Host moves its tool to another account, after a
    usage limit or after a sign-in that ran out; or its last turn was refused for a usage limit
    and another seat takes the next (shown for two minutes).
  - `restarting`: its process is starting again after an attempt failed (or waits to), or the
    agent is reopening after a Host restart. A turn's first start is ordinary work: `ok`.
  - `unresponsive`: a running turn has shown no sign of life (output, a tool event, or the
    process starting) for 180 s.
  - `busy`: a message the user sends now, as the apps send it (words, with the Host's
    `while_busy` setting, feature `send_while_busy`), can neither be read into the running turn
    nor take its place, and waits for it (`turn_not_cuttable`): the tool's compaction, its
    summary for a move to another backend, or a Codex native goal's own turn, where that turn
    does not take the user's words now; or a move to another backend holds the queue.
  - `ok`: it can answer now. That includes a turn at work, whoever it is for, that such a
    message is read into or takes the place of (issue 839, `send_while_busy`; a turn whose tool
    takes no words is stopped for it under `steer` and `take_over`): ordinary work, shown by
    the chat's preview and activity, not here. Under `after_turn` the message waits for the
    turn because the user chose that order: still `ok`. A `POST /send` without `while_busy`
    keeps its admission: behind the user's own turn whose tool takes no words it queues (the
    user can still take it over from the queue), which `availability` does not describe.
- `text`: the Host's line without the time part, the same in every app: `usage_limit` "Usage
  limit", or "Waiting for account" when the pool holds a launch without a known cause;
  `switching_account` "Switching account (usage limit)" or "Switching account (sign-in)";
  `restarting` "Restarting"; `unresponsive` "Not responding"; `busy` what the message waits for,
  "Compacting", "Moving to another backend" or "Working on its goal", followed by " · N messages
  ahead of you" (" · 1 message ahead of you") when `queue_ahead` is not 0; `ok` "" (show
  nothing). There is no generic "Busy". The app adds the time part: from `back_at_ms` ("· back in ~20 s", "· back at 14:05")
  or, in `unresponsive`, from `last_alive_ms` ("· last sign of life 4 min ago").
- `since_ms`: when this state began. `back_at_ms`: when the Host expects the agent to answer
  again, or `null` when it cannot tell (a usage limit's reset; for a process start, the median of
  that tool's last starts on this Host, else 20 s after the start). Both are the Host's clock in
  epoch ms: count with the offset to the Host's clock, so a value never goes stale.
- `queue_ahead`: the waiting messages the Host takes before a message the user sends now: the
  user's own earlier ones, a front desk's relay of the user's word, a card the user answered, a
  take-over (feature `queue_user_first`), less those a Stop holds or the running turn reads in.
  Other agents' messages and automation wait behind the user's word and are not counted, so this
  is not `queued_turn_count`. It is 0 in `ok`, where nothing keeps the user waiting.
- `last_alive_ms`: the running turn's last sign of life, set in `busy` (while a turn runs) and
  `unresponsive`, else `null`.

**Live.** An `agent-roster` event of kind `availability` carries `session`, `agent_id` and
`fields: {"availability": {...}}` whenever `state`, `text`, `back_at_ms` or `queue_ahead` changes,
never for a sign of life alone. Patch the row as for other `fields` (`roster_fields`). The Host
looks at an agent as soon as its status or queue moves, or whether the running turn takes the
user's words now changes, at every agent when the `while_busy` setting changes, and at every agent every 15 s (a turn that
fell silent, an account that changed). Snapshot rows and roster events use the same cached quota observation. A new observation
wakes the roster watcher.

**A Host that stops.** Just before the Host stops (SIGTERM: an update or an install), every event
stream is sent one last frame and then ends:

```json
{"type": "host-updating", "text": "Host updating", "since_ms": 1795670000000, "back_at_ms": 1795670045000}
```

It has no `event_id`. `back_at_ms` is the Host's own last measured restart (from the stop to
listening again), else 45 s. Until the app has reconnected and read the snapshot, show "Host
updating · back in ~40 s" on every agent of that Host. A snapshot never says the Host is updating:
when it answers, it is up.

An older Host sends no `availability` and no `host-updating`: show nothing new.

### The sync algorithm

A client that follows these steps never shows a duplicated, missing, or
stale message:

```
on agent-roster with fields (feature roster_fields):
    patch the row of session with fields; patch the row of parent.session with parent.fields
on agent-roster of a one-row kind (feature agent_row), or of a carried kind for a row not held:
    row = GET /agents/{session}; replace that row (404: drop it)
on start / reconnect / any other agent-roster:
    snapshot = GET /agents/snapshot
    for each agent with a cached chat:
        if cached.conversation_id != agent.conversation_id: drop cache
        else if cached.revision < agent.head_revision: fetch delta

open chat(session):
    if no cache: GET /log?session&limit=100  → store turns, latest_revision, conversation_id, has_more
    else: fetch delta

fetch delta(session):
    r = GET /log?session&after_revision=<cursor>
    if r.replace_required or r.conversation_id != cached.conversation_id: reload tail
    else: upsert r.turns by id; cursor = r.latest_revision; if r.has_more: fetch delta again

on transcript-updated(session): if it names head_revision and conversation_id and the cache
    holds that conversation at that revision or later: nothing; else debounce ~100 ms, then fetch delta(session)
on agent-roster created or reset for a cached session: drop cache, reload
    (a relaunch or a conversation fork keeps conversation_id: fetch delta)

send(text):
    id = new uuid
    show turn {id: "u-"+id, role: user, text, optimistic: true}
    POST /send {client_msg_id: id, …}
    delivered when a /log response contains id "u-"+id
```

One fetch per session at a time. If a wake-up arrives while a fetch is in
flight, run one more fetch after it completes rather than starting a second.


### OpenCode provider usage

With feature `opencode_provider_usage` (Host contract 215), the administrator and
full paired devices also receive `opencode_provider_usage` from `GET /backend-usage`.
The older response keeps its existing schema. The new object contains
`source: "clarp-turn-accounting"`, `providers` keyed by OpenCode provider ID, and
`unattributed` local windows or null. OpenCode and the DeepSeek card share this
accounting because both run through OpenCode.

Each provider has `local` and `remote`. Local windows are named `five_hour` and
`seven_day` and carry `turns`, `window_minutes`, `tokens_in`, `tokens_out` and
`cost_usd`. Null amounts mean the tool supplied no amount for that window.
The amounts sum the measurements OpenCode supplied for completed steps on this Host.
A turn can contribute to more than one provider. A step without explicit
provider attribution and older unsplit tallies go into `unattributed`.

The remote `status` is `available`, `unavailable`, `unsupported` or `disabled`.
An available OpenRouter reading has `source: "openrouter_key"`, an ISO
`observed_at` and nullable `usage_monthly_usd`, `key_limit_usd`,
`key_limit_remaining_usd` and `key_limit_reset`. These amounts describe the
configured inference key. The reset period may be `daily`, `weekly` or
`monthly`. Wallet credits are separate.

The Host reads its saved OpenCode inference credential for the stock OpenRouter
provider, or its OPENROUTER_API_KEY when there is no saved entry. The Host reads
the key metadata when its existing `--ask-usage` option is on.
Results and failures are cached by credential for five minutes, including on
`?refresh=1`. Fireworks is unavailable and Hugging Face has no supported remote
reading for ordinary inference credentials. Local totals can still be shown
for either. Limited access and older Hosts omit the new object.

## Extension surfaces

These are the routes only the native app uses today. A new client may adopt
any subset. Payload shapes are documented with the Host's handlers in
`server-rs/crates/clarp-host/src`. The last column names the module of the
retired Python Host each surface came from, kept as a record.

| Surface | Routes | Server module |
|---|---|---|
| Device pairing | `GET /pairing/identity`, `POST /pairing/exchange`, `GET /paired-devices`, `POST /paired-devices/revoke`, `GET /devices`, `GET /server-info` | `device_pairing.py`, `server_identity.py` |
| Push notifications | `POST /devices` (APNs token, or an Android FCM token with `"platform": "android", "provider": "fcm"`: [push-android.md](push-android.md); an FCM registration may declare `"supported_conversation_modes": ["agent_live_v1"]`, which makes the phone Live-capable for `POST /calls/live` and Live rings, feature `agent_live_fcm`: [Live calls](push-android.md#live-calls-feature-agent_live_fcm-host-contract-94)), `DELETE /devices`, `GET /devices/push-tokens` ([unregistering](push-android.md#unregistering-and-revocation)), `POST`/`DELETE /devices/live-activity` (an ActivityKit token; or `"platform": "fcm"`, the agents-working summary for an Android phone, feature `live_activity_fcm`: [agents working](push-android.md#agents-working-feature-live_activity_fcm-host-contract-95)), `GET /notification-avatars/…`, `/attention` | `apns.py`, `fcm.py`, `user_notifications.py` |
| Harness sign-in and usage | `/backend-auth` (`?harnesses=all` lists every harness), `/backend-auth/login`, `/backend-auth/login-code`, `/backend-auth/logout`, `/backend-usage` | `backend_auth.py`, `backend_usage.py` |
| Hotseat account status (read-only snapshot, `accounts_hotseat`) | `/hotseat/status` | `hotseat_status.py` |
| Model providers inside a harness (OpenCode, DeepSeek card) | `GET /harness-providers?harness=`, `GET /harness-providers/models?harness=&provider=`, `POST /harness-providers/login` (`key`, or `method` for OpenCode's own device/OAuth flow), `/harness-providers/login-code`, `/harness-providers/logout`; full-device scope; keys go to OpenCode's own `auth.json` and are never returned (see `docs/compatibility.md` row 75) | `harness_providers.py` |
| Files and media | `POST /upload` (headers `X-Session`, `X-File-Name`, `X-Upload-ID`), `/media`, `/media/<id>/favorite`, `DELETE /media/<id>`, `/media/delete`, `/media/deleted`, `/agent-files`, `/agent-file` | `upload_results.py`, `media_store.py`, `agent_files.py` |
| Artifacts and decisions | `/artifacts`, `/artifacts/<id>`, `/decisions`, `/decisions/<id>/resolve`, `/task-plan` | `artifacts.py`, `task_plans.py` |
| Portraits and personas | `/agent-portraits`, `/agent-portrait-generation`, `/personas`, `/personas/update`, `/personalities/settings`, `/avatar-settings` | `agent_portraits.py`, `portrait_generation.py`, `personas.py`, `model_avatars.py` |
| Teams | `/teams`, `/teams/<id>`, `/teams/<id>/members`, `/teams/<id>/messages`, `/team-nudging` | `team_store.py`, `team_leader.py` |
| Autonomy | `/heartbeat/settings`, `/agent-heartbeat/status`, `/automation-settings`, `/herald/settings`, `/orchestrator/settings`, `/orchestrator/route-delegation` | `heartbeat.py`, `herald.py`, `orchestrator.py` |
| Transcription | `/transcription-capabilities`, `/transcription-guidance`, `/transcription-models/install`, `/transcription-models/remove` | `transcription_models.py`, `vocab.py` |
| Voice providers | `/tts/providers`, `/voice-catalog`, `/voice-preview`, `/cartesia-voices`, `/cartesia-voice-preview` | `voice_catalog.py` |
| Background jobs and updates | `/background-jobs`, `GET /background-jobs/<job_id>` (see below), `DELETE /background-jobs/<job_id>` (cancel), `/server-update`, `/status`, `/compact`, `/managed-skills`, `/diagnostics/settings` | `background_jobs.py`, `server_update.py`, `managed_skills.py` |
| Location and calendar | `/location`, `/location/request`, `/calendar/request`, `/calendar/response` | `location.py`, `calendar_request.py` |
| Prompt history | `/identity/prompt-history` | `prompt_history.py` |
| Voice timeline | `POST /voice-events`, `GET /voice-events`, `GET /voice-events/utterances`; `/transcribe` headers `X-Utterance-ID`, `X-Client-Ts` | `voice_events.py`, `audio_metrics.py`, `docs/voice-tracing.md` |
| Diagnostics | `/crash` (MetricKit), `/diagnostics/health` | `ios_diagnostics.py`, `health.py` |
| Tool explanations | `POST /tool-explanations`, `GET /tool-explanations/stats` (see below) | `tool_explanations.py`, `tool_explanation_learning.py`, `docs/tool-explanations.md` |

### Saving a voice provider: `POST /tts/providers`

`{"provider", "fallback", "voice"}` saves the choice and answers the provider
status plus `restart_scheduled`. Every provider but Cartesia needs a Host
restart; the Host restarts its own service half a second after the answer.

Only the installed Host does that (Host contract 99). Any other Host still saves, and answers
`restart_scheduled: false` with
`restart_refusal: {"reason": "not_in_unit" | "no_definition" | "foreign_directories" | "disposable_host", "message": "…"}`.
`restart_refusal` is absent whenever a restart was scheduled or none was
needed. The same Hosts answer `POST /server-update` with
`409 {"ok": false, "message": "This Host is not the installed Clarp service: …"}`.

### An agent's voice and hearing: `voice_profile` (feature `voice_profile`, Host contract 109)

Each agent row in `GET /agents/snapshot` that is not archived carries `voice_profile` (an
archived agent speaks to nobody; its row has none, in the snapshot and in `GET /agents/archived`
alike): what the agent is heard saying and how it hears, as the Host
resolves it. The Host computes it with the same functions that speak and transcribe, so a
client shows it and derives nothing from `voice_id`.

```json
"voice_profile": {
  "speech": {"provider": "cartesia", "provider_label": "Cartesia Sonic",
             "voice_id": "…", "voice_label": "Brooke", "origin": "own",
             "streaming": true, "silent_reason": null, "shared_with": 0},
  "hearing": {"engines": [{"id": "elevenlabs:scribe_v2", "provider": "elevenlabs",
                           "model": "scribe_v2", "label": "ElevenLabs Scribe v2"}],
              "engine_origin": "own", "device_may_override": false,
              "device_cloud_languages": null,
              "languages": ["no", "en"], "language_origin": "own",
              "configured_languages": ["no", "en"]}
}
```

- `speech.provider` is the provider the next clip is spoken with (a per-agent override
  and the configured fallback included), or `"none"`. `voice_id` is null when nothing is
  heard; `silent_reason` then says why. `voice_label`, `provider_label` and each engine's `label` are a real name or null, never
  an empty string; a client shows its own words for null.
- `speech.origin`: `own` (the agent's or its contact's own voice) or `default` (the
  provider's one default voice, the same for every agent without its own); null when nothing
  is heard (`voice_id` null, `silent_reason` given).
- `speech.voice_label` comes from the Host's own tables and a names file it fills in the
  background, never from a request: Cartesia's catalogue name and ElevenLabs' name for a voice
  in use (null until the Host has fetched them, and for a voice the provider does not know),
  ElevenLabs' built-in voices, Gemini voices in the voice picker's words (a prebuilt voice by
  its name, a Voice Design voice as `<Contact> (designed)`, the contact it is stored under in
  `[gemini_tts.voices]`; null for an id in no map), Google's and Deepgram's voice names.
- An archived agent has no `voice_profile`: not on its snapshot row, and not in the creation
  answer or a roster event about it.
- The rule the Host holds: no voice of its own =
  the provider's default voice where the provider has exactly one, silence (`no_voice`) where
  it has none; a migrated agent must not fall silent where it spoke before.
- `speech.shared_with`: how many other active agents speak with the same provider and
  voice (0: its own). Say it when it is not 0.
- `speech.streaming`: whether audio begins before the whole clip is made.
- `hearing.engines`: in the order they are tried, each only after the one before fails.
  `hearing.languages`: ISO codes the first engine is handed; empty means it detects the
  language itself (a multilingual local model, or ElevenLabs Scribe given a set).
- `hearing.engine_origin`, `hearing.language_origin`: `own` (this agent's setting) or
  `default` (the Host's).
- `hearing.configured_languages` (Host contract: next free at merge): the language set chosen
  for this agent, else the Host's default set, as ISO codes, whatever the first engine is
  handed. Show it as "listens for": an agent on ElevenLabs Scribe with `no,en` reads
  `languages: []` (Scribe detects) but `configured_languages: ["no","en"]`. `language_origin`
  says whose set it is (`own` or `default`), except when the first engine is a local model:
  then `languages` is the model's own and `language_origin` is `default`.
- `hearing.device_may_override`: the one rule for a client. When it is true (the engine
  is the Host's default), a phone that sends its own `X-Transcription-Model` is heard
  with that model instead; such a client shows its own setting.
- `hearing.device_cloud_languages` (null unless `device_may_override` is true): the codes a
  hosted engine chosen on the device is handed for this agent (its own set, else the Host's
  default). When the phone's own model applies, show the phone's engine, and with it these
  languages for a hosted engine, or for a local or adapter model the `languages` of that
  model's row in `GET /transcription-capabilities`; never this profile's `languages` beside
  the phone's engine. A local model chosen on the device ignores the agent's languages (its
  language is fixed when it loads: English for a `.en` model, detected otherwise), and a
  custom adapter is handed no language at all.
- `GET /transcription-capabilities` (and `GET /transcription-providers`): each hosted model
  row has `accepts_language_set`, whether it can be handed a set such as `no,en`. An engine
  that cannot refuses a recording for an agent with a set, so a client can warn before
  recording ("this model cannot hear this agent's languages").
- **`origin`, `engine_origin`, `language_origin` and `silent_reason` are open sets.** The
  documented values are `own` and `default` (a later Host adds `parent`), and for
  `silent_reason`: `no_voice` (no voice for the provider), `voice_unavailable` (the agent has a
  voice of its own the provider refuses, such as a Google voice off its list, or a Cartesia or
  ElevenLabs voice the provider has deleted (it answered 404 when the Host looked it up; the
  Host logs `voiceGone` once); with feature
  `voice_provider_maps`), `provider_off` (the Host speaks with no provider), `not_configured` (the provider
  has no credential or is refused) and, with feature `voice_pool`, `voiceless_role` (a role
  that is never heard: a Janitor).
  A client shows plain wording for a value it does not know; it never fails on one.

The snapshot head carries `voice_defaults` (the same `speech` and `hearing` shapes for an
agent not yet created: `speech.voice_id` is null and `speech.assignment` says how its voice
will be chosen: `pool` with feature `voice_pool`) and `voice_profile_version`, which changes whenever a
Host-wide input of any agent's profile changes.

Freshness: `voice_profile` is also in the `POST /agents` answer's `agent` and in the
`agent-roster` events `created`, `relaunched`, `forked`, `contact-assigned`,
`agent-renamed` and `voice-changed` (after `POST /agent-voice`). A change that can alter
every agent (`POST /tts/providers`, `POST /transcription-providers`, a configuration
edit) sends `agent-roster` with `kind` `voice-profile`: re-read the snapshot.

### A stored voice and its edits (feature `voice_provider_maps`; Host contract: next free at merge)

A stored `voice_id` (agent or contact) is a provider map, compact sorted JSON such as
`{"cartesia":"<uuid>","gemini":"Kore"}`; `{}` means no voice of its own. A bare value stored
before this release is still read as an ElevenLabs id; `clarp-admin voice migrate` brings
stored values to the map shape and writes only rows that sound the same under every provider.

- `POST /agent-voice` `{session, voice_id}` without `provider`: the id goes under the provider
  its form names (a uuid: Cartesia; a Chirp 3 HD name: Google; 20 letters and digits:
  ElevenLabs; otherwise ElevenLabs), merged into the agent's map. With `provider`, as before.
- `POST /personas/update` merges `voice_id` into the stored map per provider. Optional
  `base_voice_id`: the map the app last read. A provider whose incoming value equals the base
  keeps the stored value (another app may have changed it since); one in the base but not in
  the incoming map is removed. Without `base_voice_id` nothing is removed by its absence; an
  empty value for a provider removes it. Only the incoming value is read by its form: an edit
  never moves a stored value to another provider.

### A working voice for every new agent and contact (feature `voice_pool`)

A new agent (`POST /agents`, an adopted session, an anonymous launch, an assigned or minted
contact, the first-install roster) and a new contact (`POST /personas`) end with a voice that
is heard under the Host's configured provider and under its configured fallback. The Host keeps
every voice the request gave and adds, for each of those providers it has none for, a free
voice from its pool (`[cartesia] pool` when set; else, for an English agent, the curated list
in `server-rs/crates/clarp-kernel/src/cartesia_voice_pool.json` less the voices Cartesia no longer offers, and for
another language Cartesia's catalogue in that language; the ElevenLabs and Gemini
catalogues). A free voice is one no agent (archived ones included) or contact speaks with; when
there is none, one is reused (below). With this feature an app may create an agent or contact
with no voice at all and trust the Host; a phone's `auto-<uuid>` stand-in voice is replaced.
The stored value is always in the one shape (a bare Cartesia uuid on create becomes
`{"cartesia":"<uuid>"}`). A `voice_id` of `{}` means "no voice given", as `""` does: a new
agent then takes its contact's voice, and a relaunch keeps its own. `POST /personas/update` fills
a contact stored in the one shape the same way a contact assignment does (a pool voice for each
of those providers it has none for, an empty map included). Existing agents are not changed. A Janitor gets no voice: no app can
send it a message, so it never speaks. Renaming an agent keeps the voice it spoke with.

With feature `voice_for_helpers` (Host contract 135): a helper (`role` `helper`) is created
with its parent's voice for each provider it has none for, the voice the parent is heard with,
and takes a pool voice only where the parent has none; a helper is heard only when the user
opens its chat, and giving each of them a voice of its own would empty the pool within days.
A fork gets a pool voice like any new agent. When every pool voice is taken, one is reused: a
voice that only archived agents hold first (reusing a voice the user still hears is worse),
then the least recently used one (the voice whose holders' newest clip, else their creation,
is oldest); the Host logs `voicePoolExhausted`. At start the Host writes every stored voice in
the one shape where that changes nothing anyone hears under any provider (the rows
`clarp-admin voice migrate --apply` writes), and logs `voiceShapeMigrated` with the rows it
left because they would sound different. The same pass copies each agent's own transcription
engine and language settings, today matched by its name or session, under its agent id
(`transcription.agent_engines`, `transcription.agent_languages`); an existing entry under the
id is kept, and nothing is removed.

### A reply that is not spoken: `tts-error` (feature `speech_outcome`, Host contract 109)

When a reply's speech ends without audio, the Host sends `tts-error` with `reason`, `provider`
and `trace_id`, also when no provider had a voice for the agent (before this feature that case
sent nothing). It is sent once per turn and reason, however many clips of that reply fail.

- `reason` is an open set: `no_voice`, `voice_unavailable`, `not_configured`, `provider_off` (the same words and causes
  as `voice_profile.speech.silent_reason`), `provider_failed` (the provider did not make the clip)
  and `host_failed`. A client shows plain words for a value it does not know.
- `message` is a sentence built from the reason and the provider's name ("Not spoken: Cartesia
  has no voice for Rachel."), never from an error's text; Google's own failures keep their
  words. `error` now carries the reason, not provider-internal text.
- `trace_id` is the turn whose reply was not spoken: an assistant row of `GET /log` with the same
  `trace_id` is that reply, so write the line under it ("Not spoken: this agent has no voice").
  No retry and no notification.
- Lines spoken outside a turn (announcements, notes) have no reply row and send nothing yet.
- An older client shows `message` where it shows `tts-error` today (a status line).

### The owner's settings of lanes: `/lane-settings` (feature `lane_settings`, Rust Host contract 178)

A Rust Host can keep an agent's tool running between its chat turns (a lane: Codex's app-server,
a kept Claude Code, a kept `muse serve`). The owner switches lanes on per tool and sets two limits that all lanes of
the Host share. A full-scope device or the Host's own token reads and changes them; an agent's
own tools (`CLARP_AUTH_TOKEN` in a turn) may read them. A limited device may do neither.

`GET /lane-settings` answers:

```json
{
  "codex_chat_lane": true,
  "claude_chat_lane": false,
  "muse_chat_lane": false,
  "opencode_chat_lane": false,
  "most": 8,
  "memory_mb": 2200,
  "idle_minutes": 15,
  "ranges": {
    "most": {"min": 1, "max": 32},
    "memory_mb": {"min": 256, "max": 16384},
    "idle_minutes": {"min": 1, "max": 240}
  },
  "held": {
    "lanes": 2,
    "memory_mb": 412,
    "unanswered": 0,
    "tools": {
      "codex": {"lanes": 1, "busy": 0, "memory_mb": 140},
      "claude": {"lanes": 1, "busy": 1, "memory_mb": 272},
      "muse": {"lanes": 0, "busy": 0, "memory_mb": 0},
      "opencode": {"lanes": 0, "busy": 0, "memory_mb": 0}
    }
  }
}
```

- `codex_chat_lane`, `claude_chat_lane`, `muse_chat_lane`, `opencode_chat_lane`: whether that
  tool's chat turns run on lanes (off unless set). `opencode_chat_lane` covers the `opencode` and
  `deepseek` backends, which run one program.
- `most`: how many lanes the Host keeps, of every tool together. `memory_mb`: what they may hold
  together, in MiB of proportional set size. A lane starts only when both allow it; the one idle
  longest leaves first. `idle_minutes`: a lane with no turn leaves after this long.
- These are the values the Host uses now (its defaults where the owner set none). A Host
  configured by hand may hold a value outside `ranges`; show it as it is.
- From Rust Host contract 180 (feature `lane_auto_limits`, issue 792) the limits follow the
  machine's memory by default:
  - `limits`: `"auto"` (the default) or `"fixed"`.
  - In auto, a lane starts while the memory the machine has free (`MemAvailable`), less the new
    lane's typical size, stays at or above `reserve_percent` of its memory (20 unless set, range
    5-50), however many lanes run: from contract 186 auto has no count (`ceiling` is still told,
    with its range, and bounds nothing; a `POST` that names it changes nothing). Idle lanes leave
    first, as they do
    for the fixed limits, and each one that leaves gives back what it weighed. Idle lanes also
    leave when the kernel reports memory pressure between starts. A lane started in the last
    minute, or one that has not weighed itself, is counted at its tool's typical size until it
    has grown, so a burst of starts cannot overshoot the reserve. `most` and `memory_mb` are not
    used in auto, and are kept for `"fixed"`.
  - A `POST` that changes `most` or `memory_mb` switches the Host to `"fixed"` with that value,
    unless the same request names `limits`: the owner setting a count or a budget chose fixed
    limits. An app that only knows `lane_settings` (contract 178) needs no change for it.
  - In fixed, `most` and `memory_mb` bound the lanes as before.
  - `held` gains `available_mb` (what the machine has free now), `reserve_mb` (what auto keeps
    free) and `room_mb` (what is left for lanes), each `null` where the Host cannot read its
    machine's memory. In auto, a machine whose memory cannot be read keeps the fixed limits.
  - `POST` takes `limits` (`"auto"` or `"fixed"`, else `400` `wrong_type`), `reserve_percent` and
    `ceiling` as it takes the other limits. They are the top-level keys `lane_limits`,
    `lane_reserve_percent` and `lane_ceiling` of the Host's `config.toml`. From contract 186
    `ceiling` is no longer written by a `POST` or carried by `install-host`; one in the file is
    still read and told.
  - Show the auto settings, and what is free, only where the Host lists the feature.
- From Rust Host contract 194 (feature `lanes_live`) the answer says what lives and what starts
  anew, and nothing of the machine's pressure, which holds no turn (the owner's decision of
  25 Nov 2026):
  - `live`: the processes that live now, apart from the turns that start a tool anew:
    `{"lanes", "busy", "idle", "tools": {"codex"|"claude"|"muse"|"opencode": {"lanes", "busy",
    "idle"}}}`, as `held` counts them. Many live lanes are fine; what loads the machine is tools
    started anew.
  - `cold_starts_last_hour`: the turns that started without a lane in the last hour, `total` and
    `tools` by the agent's tool (`{"claude": 3, "scripted": 1}`), counted since the Host started.
  - Neither is a setting: the `lane-settings-updated` event carries neither, and they are read
    anew.
  - Rust Hosts of contracts 186 to 193 (feature `turn_pressure_admission`) sent the same two, and
    held the turns nobody waited on while the machine was under pressure: they also said
    `pressure` (the figures read, `cpu_source`, `high`, `thresholds`) and `held_for_pressure`,
    and took `pressure_cpu_percent`, `pressure_io_percent` and `pressure_memory_percent`. A Host
    from 194 says none of them and lists no `turn_pressure_admission`. A `POST` passes those keys
    over beside a setting, and refuses one that names nothing else as it refuses any request
    that names no setting (`400`). Show `live` and `cold_starts_last_hour` where the Host lists `lanes_live` (on an
    older Host, `turn_pressure_admission`); show no pressure, thresholds or held count.
- `held`: the lanes that run now, from each lane's own reading of its memory. `busy` counts those
  that hold a turn. A lane that has not weighed itself yet counts at its tool's typical size, as
  the budget counts it. The lanes are asked all at once, and the Host waits for them at most about
  two seconds together. A lane that has not answered by then is left out of `lanes` and
  `memory_mb` and counted in `unanswered`. Reading this never starts a lane.

`POST /lane-settings` takes any of `codex_chat_lane`, `claude_chat_lane`, `muse_chat_lane`,
`opencode_chat_lane` (booleans), `most`,
`memory_mb`, `idle_minutes` (whole numbers within `ranges`), and answers as `GET` does after the
change. A key that is missing or `null` is left as it is. Other keys (`held`, `ranges`) are
ignored. A value equal to the one the Host uses now is no change: it is not checked against its
range and not written. So an app may send back what it read with one value changed, also where the
owner set a value outside `ranges` by hand, and a default the owner never set is not written into
the file. Every value that changes is checked before anything is written: one refusal changes
nothing. Refusals have a `code`:

- `400` `{"ok": false, "code": "out_of_range", "error": "most must be between 1 and 32", "setting": "most", "range": {"min": 1, "max": 32}}`;
- `400` `wrong_type` (with `setting`, and `range` for a number);
- `400` `nothing_to_change` (no known key named);
- `400` `bad_json` (the body is not a JSON object);
- `403` `{"error": "agents_may_not"}` for a request that names a turn (`X-Clarp-Turn`) or a peer
  Host. An agent's own tools get `403` from their token's scope;
- `409` `config_unreadable` when the Host's `config.toml` is not TOML, or holds a table under one
  of these keys. It is not written over;
- `500` `config_unwritable`.

The settings are the top-level keys of the Host's own `config.toml` (`codex_chat_lane`,
`claude_chat_lane`, `muse_chat_lane`, `opencode_chat_lane`, `codex_lane_most`, `lane_memory_mb`,
`codex_lane_idle_minutes`). A change is
written into that file, with every other line, table and comment of it kept, and replaces the
file in one rename. It takes effect at each tool's next turn: a lane switched off leaves before its
agent's next turn, and a lower limit applies when the next lane starts. When something changed,
every client is then sent `lane-settings-updated` with the new settings (without `held`). Read `GET /lane-settings` again
on it. An older Host, or the Python Host, does not list `lane_settings` and answers `404`.

### Inspecting a background process: `GET /background-jobs/<job_id>`

Returns 404 for an unknown job, otherwise:

```json
{
  "job": { "…": "the same row as /background-jobs, plus progress_text, progress_at, log_path, worker_cwd, started_trace_id" },
  "handle": "bg1:2:sub-agent-stream-a",
  "is_process": true,
  "owner_session": "nadia", "owner_agent_id": "…",
  "started_trace_id": "0123456789abcdef",
  "helper_session": "",
  "progress": {"text": "running tests 3/10", "at": 1756800000000},
  "timeline": [
    {"event_id": 41, "observed_at": 1756799000000, "status": "running", "note": "", "change": "status"},
    {"event_id": 57, "observed_at": 1756800000000, "status": "running", "note": "running tests 3/10", "change": "progress"}
  ],
  "log": {"path": "/var/tmp/clarp-sub-agents/stream-a.log", "available": true, "reason": "",
          "text": "…last 64 KB…", "size": 181234, "truncated": true}
}
```

- `started_trace_id` is the trace of the owner's turn that registered this
  generation, or empty when it was registered between turns.
  `helper_session` names the helper agent this job mirrors (then
  `is_process` is false), else it is empty.
- `timeline` is the job's change feed, oldest first, at most 200 entries:
  `change` is `status` when `status` differs from the entry before,
  `progress` when the entry carries a progress `note`, else `update`.
- `log` is the tail of the file the worker registered with `clarp-agent-bg
  SESSION job-log HANDLE /abs/path`: the last 64 KB, starting on a line
  boundary when `truncated`. It is read only when the fully resolved path is
  a regular file under the worker's working directory, the owner agent's
  cwd, or `/var/tmp`; otherwise `available` is false and `reason` is one of
  `no_log`, `not_absolute`, `outside_allowed_roots`, `missing`,
  `not_a_regular_file`, `unreadable`. A limited device gets `reason:
  "forbidden"` and no text.
- Progress written with `clarp-agent-bg SESSION job-progress HANDLE "text"`
  also arrives live as `background-job-updated`, whose `job` carries
  `progress_text`. Cancel stays `DELETE /background-jobs/<job_id>`. Since Host
  contract 23 (feature `background_job_cancel_generation`) it accepts
  `?expected_generation=N` or a JSON body `{"expected_generation": N}` (the query wins): the cancel applies only if the job is still run N,
  checked atomically with the update. A different run answers `409
  generation_mismatch` with `expected_generation` and `current_generation` and
  changes nothing; see docs/compatibility.md row 23 for every response.
- The Host's stale-work reconcile writes its own notes, prefixed
  `reconcile:`. An agent's running job with no worker PID to verify whose
  heartbeat and progress have been silent for `[agents]
  job_stale_after_minutes` (15) gets a `reconcile: heartbeat stale` note,
  and after `job_heartbeat_grace_minutes` (15) more fails with
  `terminal_reason: "heartbeat_lost"` (`worker_freshness: "stale"`,
  `outcome_state: "unknown"`, like `heartbeat_expired`). A helper moved to
  `reported` for idleness is noted on the job that mirrors it.
- An agent that is idle with nothing counted has its own `status_text`
  cleared once it is older than `[agents] custom_status_ttl_hours` (2); a
  declared `background` state it left behind settles to `idle`, and
  `agent-roster` with `kind: "stale-work"` asks for a refetch. Janitor
  labels keep their own validity window.

### Delivery admission in `GET /status`

`delivery_admission` is process-local health of the F4 delivery admission
(reset when the Host restarts; never used to admit anything). It has fixed
keys: `scope` ("process"), `reset_on` ("process_restart"), `gate`
(`inflight_limit` 1, `rate_per_s` 2, `burst` 2, `probes_per_log_response` 1,
`inflight_now`, `tokens_now`), `probes` (`started`, `reaped`, `bound`,
`last_duration_ms`), `omitted` (one counter per fixed reason),
`unexpected_by_type` (at most 16 exception type names plus `_other`), `budget`
(`deadline_ms` 2000, `caps_ms` {`o1` 500, `b` 1000, `b_reap_reserve` 250,
`o2` 500}, and `last_ms` / `max_ms` per phase `o1`, `b`, `snapshot`, `o2`,
`total`: bounded health metadata, not a benchmark) and
`reconcile` (`passes`, `laps`, `last_lap_ms`, `failures`,
`consecutive_failures`, `last_failure_type`, `refused`, `findings` per fixed
kind). The optional delivery part of one `GET /log` has ONE monotonic 2.0 s deadline
from its start (after the core read): the first runtime observation (shared
status of at most 1 s, else one RPC of at most 0.5 s), the manager read (at most
1.0 s plus its 0.25 s kill / reap reserve, both inside the deadline), the read
snapshot (its SQL is interrupted past the deadline) and the fresh second
observation (one RPC of at most 0.5 s); each is clamped to what is left. When
nothing is left before a step, or a step times out or fails, every delivery
field is omitted and the step is counted (`deadline_exhausted`,
`o1_unavailable`, `o2_unavailable`); nothing is retried and no partial field or
cursor is returned. A first observation that misses the shared status first
takes the request's manager-read permit (the same 1 in flight / 2 per second
gate), so no status RPC starts while that gate is exhausted; its result refreshes
the shared status only if that is free at that moment and holds nothing newer.
While the shared status is busy (another status read in flight) the delivery
fields are omitted (`status_contended`) rather than waiting or reading twice. A
failed observation is logged at most once per step and exception type per 10 s
(type name only); every one is counted. The `start_mismatch` reason counts any main start time the Host could not
confirm equal: a different start, a process that is gone, or an unreadable
`/proc` entry (fail-closed; it is not evidence of a different process). Reading
it does no database, manager, runtime or file access. It is at
most 8 KiB; past that it is `{"overflow": true, "serialized_bytes", "limit",
"scope"}`.

### Runtime status in `GET /status`

`runtime` always carries the same keys: `available`, `reason`, `release_id`,
`fenced`, `sealed`, `draining`, `drain`, `active_turns` and `observed_at`
(epoch ms). `fenced` is the graceful drain's soft admission fence (no turn
starts, arrivals are held durably), `sealed` the hard fence of the moment
before the handoff, and `draining` is either. `drain` is the graceful release
drain of [runtime-restarts.md](runtime-restarts.md):
`{"mode": "natural | fenced", "phase": "idle | waiting_idle | draining |
backoff | handed_over", "running_release",
"target_release", "attempt", "fenced_since", "deadline", "next_attempt_at",
"blockers": {kind: [agent ids]}, "last_blockers", "last_outcome",
"last_event": {"kind": "fenced | retargeted | reverted | withdrawn | sealed |
seal_missed", "at", "target_release", "reason"}}` with times in epoch ms.
`waiting_idle` is the natural drain (the default) waiting, with nothing
fenced, for a moment with no blockers; `seal_missed` means its brief seal
check found something and lowered the fence at once. `blockers` is non-empty
only while the phase is `draining` or `waiting_idle`; the previous attempt's
are `last_blockers`. A runtime from before the drain reports
`{"phase": "unsupported"}`, and an embedded Host `{"phase": "idle"}`.

When the runtime does not answer its status call, the block is explicitly
unavailable, never idle: `available` false, `reason` one of `timeout`,
`unreachable`, `protocol_error`, `empty_status`, `error`; `fenced`, `sealed`,
`draining` and `active_turns` are `null` (unknown); and `drain` is
`{"phase": "unavailable", "last_known", "last_known_at"}`, the last real drain
block this Host saw and when. It is diagnostic: no client contract depends on
it, and clients must tolerate it missing. Contract 62 (`runtime_drain_status`)
introduced this shape; before it `draining` meant sealed.

### Read-only HTML reports: `html_form` with `read_only`

An `html_form` artifact (see `docs/html-forms/README.md`) may be a read-only
report. Create it with `POST /artifacts`:

```json
{"session": "solu", "type": "html_form", "title": "Audit findings",
 "summary": "Three issues", "artifact_id": "report-audit-findings-1a2b3c4d5e6f",
 "payload": {"content": "<!doctype html>…", "version": "1", "read_only": true}}
```

- `read_only` is an optional boolean; absent means `false`, and existing forms
  are unchanged. When it is `true`, `answer_schema` may be omitted and is
  stored as `{"type":"object","properties":{},"additionalProperties":false}`;
  any other schema is rejected with 400.
- The artifact carries `read_only: true` at the top level as well as in
  `payload`, so `representation=flat-v1` clients see it too.
- `POST /artifacts/<id>/submit` for a read-only report returns 400
  `{"error": "read-only report; it does not accept answers"}`.
- The HTML is self-contained and rendered by the same confined form viewer;
  it is never served on the Host origin. Clients before contract 19 show it as
  a form with an empty answer set. Feature `html_reports`.

### Answers the user can take back, approvals in own words, spoken answers (Rust Host contract 228)

Three features, each opt-in: an app that sends none of the new fields sees no change.

**`decision_undo`.** `POST /decisions/<id>/resolve` takes an optional `undo_ms`, an integer from
0 to 15000 (anything else is 400 `{"error": "undo_ms must be an integer from 0 to 15000"}`).
Absent or 0 is the old behaviour. Otherwise the answer is saved at once (status, answer,
revision) and its message to the agent is held until `now + undo_ms`; the Host wakes on time and
delivers it with no polling. The hold is ignored for an answer given on the user's behalf and for
the Host's own bound-privacy cards. While the answer is held, the artifact's `decision` carries
`undoable: true` and `undo_until` (epoch ms); the fields are absent otherwise, and the artifact
is sent again on the event stream when the hold ends. An agent's `agent_artifacts wait` keeps
waiting while an answer is `undoable`.

`POST /decisions/<id>/undo` `{"expected_revision": n}` (the revision the resolve answered with)
is for the administrator and paired devices; the agents' tools token gets 403. It answers 200
`{"artifact", "undone": true}` with the request `pending` again (answer and `resolved_*`
cleared, `revision + 1`, artifact status `active`); 200 `{"artifact", "undone": false}` when it
was pending already; 409 `{"error": "too_late"}` when the agent has the answer (its message was
delivered and its turn started), the request expired or was cancelled, or an agent answered it
on the user's behalf; 409 `decision revision changed` or `decision not found`. After the hold, an
answer whose message still waits in the agent's queue can be taken back too: the message goes
as with `DELETE /turn-queue/<id>`. An answer given after an undo reaches the agent as a message
of its own (`u-decision-<id>-u<n>`).

Forms work the same way. `POST /artifacts/<id>/submit` (a `render_spec` or an `html_form`) takes
`undo_ms` beside its other fields; the receipt carries `undoable` and `undo_until` while held, as
does a render spec's row (top level), its opened `submission`, and an HTML form's
`latest_submission`. `POST /artifacts/<id>/submissions/<submission_id>/undo` (owner and devices)
answers 200 `{"artifact", "undone": true}` with the submission gone and a render spec open again
in its earlier status, 200 `{"artifact", "undone": false}` for a submission that is not there,
or 409 `{"error": "too_late"}`. A submission id that was taken back is never accepted again: send
the answers anew under a new id.

**`approval_custom_text`.** An approval takes `answer: {"text": "..."}` instead of `choice`
(exactly one of the two). It ends `answered` (`resolved_choice` `answered`), and the agent is
told that the user neither approved nor rejected the action, with their words, and that this is
not approval. Approval rows say `allow_custom_text: true`; a `single_choice` request keeps its own
value.

**`decision_voice_match`.** `POST /decisions/<id>/match` `{"text": "<transcript>", "commands":
{"next": [...], "undo": [...], "cancel": [...]}}` (`commands` optional: the app's own command
words in its user's language, matched before the Host's) changes nothing and answers one of
`{"kind": "option", "option_id", "label"}`, `{"kind": "approval", "choice": "accepted" |
"rejected"}`, `{"kind": "custom", "text"}` (the transcript as said; `""` when nothing was heard)
or `{"kind": "command", "command": "next" | "undo" | "cancel"}`. Only a clear answer is an option
or a yes or no: a letter, a number or ordinal, an option's label, a yes or no word, with filler
and lead-ins ("velg", "option") left out. Anything more is the user's own words. A text request
always answers `custom` unless the words are a command. The cases are in
`contract/fixtures/decision-voice-match.json`; apps read them and never match by themselves. The
tools token gets 403.

### Moving a render spec: `GET /artifacts/<id>/export`

For the administrator's token only, and only when it comes in the `Authorization` header: the
same token in a query string or a cookie is refused (403), as any paired device is, limited or
full, and the client header plays no part. For a `render_spec` it answers
`{"kind": "render_spec", "render_spec": {"artifact": ..., "stored": ..., "submission": ...}}`:
the row as `GET /artifacts` lists it, the stored payload as kept (the spec, its catalog and
schema identity, its content identity), and the accepted submission or `null` (its
`submission_id`, `version`, `answers`, `accepted_at`, `payload_hash`, `synthesize_audio`,
`delivery_status` and `delivered_at`). Another kind is refused with 409 and its `kind`; the body
is shaped so a kind can be added later. The answers are the user's: no log line carries them.

### Which turn published an artifact: `source_trace_id`

An artifact row carries `source_trace_id`: the trace of the turn that published it, or `''`.
The Host sets it from the request's turn token (`X-Clarp-Turn`, which the publishing tools
send) and only when that turn belongs to the artifact's own agent and is that agent's running
turn when the artifact is created. A card published after its turn ended, by a job the turn
started for example, has `''` and is placed by time. A Codex agent through the shared
app-server has no per-turn token, so its artifacts have `''` too. A later revision of the
artifact keeps the trace it was created with. `source_message_id` stays `''`.

### A chat's gallery: list, favourite, delete (feature `media_manage`)

The images of one chat are what `GET /media?session=<session>` lists. A Host that does
not advertise `media_manage` answers `404` on the three writes below, and its rows have
no `favorite` key: show no heart and no bin there.

**The row.** Every asset row (in `GET /media`, in the favourite answer, in a publish
answer) carries, besides its other keys, `favorite` (bool), `favorite_at` (ms the mark
was set, else `null`) and `used_as`: a list of `{"kind": "portrait", "agent_id",
"persona"}` for each agent whose live portrait is this picture (made from this image, or
the very same file), usually empty.

**The list.** `GET /media?session=…` takes, all optional: `limit` (1 to 500, default
100), `before` (the `next_before` of the previous answer, an opaque string; a string the
Host did not write answers `400 {"error": "bad before"}`) and `favorites=1` (only
favourites, newest mark first, paged with the same `before`). The answer is
`{"session", "assets", "next_before", "total", "favorites_total"}`: `next_before` is
`null` on the last page, `total` counts the chat's images that are not deleted and
`favorites_total` its favourites. Order without `favorites`: newest first by
`created_at`, ties by `asset_id` (descending). A deleted image is never listed.

**Favourite.** `POST /media/<asset_id>/favorite` with `{"favorite": true}` or
`{"favorite": false}` answers `200` with the asset's row. Setting what is already set
answers the same row and leaves `favorite_at` as it was. `400` for a body without a
boolean `favorite`, `404` for an unknown id, `410` (below) for a deleted image, `422
{"error": "not_an_image"}` for a file, audio or other asset that is not an image.

**Delete.** `DELETE /media/<asset_id>` answers `200 {"asset_id", "deleted": true,
"deleted_at", "still_used_as"}`; `still_used_as` is the row's `used_as` (a portrait made
from the image is not affected: it keeps showing). Repeating it answers the same `200`
with the first `deleted_at`. `404 {"error": "not_found"}` for an unknown id, `422
{"error": "not_an_image"}` as above. Several at once: `POST /media/delete` with
`{"asset_ids": [...]}` (1 to 200 ids, else `400`) answers `200 {"results": [...]}`, one
entry per id in the order sent: the delete answer above, or `{"asset_id", "deleted":
false, "error": "not_found" | "not_an_image"}`. One bad id does not stop the others.

The image's bytes leave the Host's disk. Images are stored by content, so when another
image that is not deleted, a portrait or an avatar holds the very same file, the file
stays for it and goes with the last of them. The row is marked deleted first and the
file removed after; a crash between the two leaves the file, and the next delete of the
same id removes it.

**Afterwards.** `GET /media/<asset_id>` (also the media url of an artifact that points at
the image) answers `410 {"error": "removed", "asset_id", "deleted_at"}` for ever: show
"Image removed" and offer no retry. `404` stays an id the Host never had; any other
status that is not `200` is "not reachable", retry as before. The chat's `/log` row is not
rewritten: it keeps its `clarp-media://asset/<id>` markdown. Drop a cached copy of the
image on the `410` or on the event below.

**A device that was away.** The events stream does not promise to replay
`media-changed` after a reconnect, and a device with the bytes in its own cache never meets
the `410`. So ask `GET /media/deleted?since=<ms>` (optional `&session=…`, without it every
chat; optional `limit`, 1 to 1,000, default 1,000) when the app starts and whenever the
events stream comes back, then drop the cached bytes of every id listed. It answers `200
{"deleted": [{"asset_id", "session", "deleted_at"}, …], "next_since": <ms> | null,
"server_now": <ms>}`: the images deleted strictly after `since`, oldest first by
`deleted_at`, ties by `asset_id`. A page never ends inside a millisecond: when the limit
falls among images deleted in the same millisecond, the page takes all of that millisecond,
so a page may exceed `limit` by the size of one millisecond. `next_since` is the
`deleted_at` (an integer of ms) of the page's last image when more remain, else `null`; ask
again at once with `since=next_since`: it never repeats an image, never skips one and always
advances. `since` is a Host time: when `next_since` is `null`, keep the answer's
`server_now` for the next time (use `since=0` on the very first call). Every image deleted
after `server_now` comes in a later answer; one deleted in the millisecond of the read may
come twice. The Host keeps the record of a deleted image for good. `400` for a missing or
negative `since` or a `limit` that is not a number from 1 to 1,000. Any device that may read `GET /media`
may read this.

**Freshness.** `media-changed` (see the event table) with `change: "created"` is sent
once for every image added to a chat's gallery, whatever made it: published through
`POST /media`, a podcast companion's concept image once it is saved, or an image a
portrait generation run kept, when the run ends. `"deleted"` is sent once per image a
delete removed, also from the batch call, and for each image a portrait generation run
discarded, when the run ends. `"favorite"` (with `favorite`) for each favourite change that
changed something. Each is sent after the change has committed; a save that rolls back
sends nothing. `at` is the change's time in ms. `created` is a hint, idempotent per
`asset_id`: a client may receive it more than once for the same image (rarely: a late write
to a long-finished portrait run after the Host has stopped tracking that run) and must patch
or re-read by `asset_id`, never append.

**Who may.** A full device and the administrator. A limited device is refused the three
writes with `403 full device access required`; it still reads `GET /media`, new keys
included. A request carrying a turn token (`X-Clarp-Turn`, an agent's) or coming from a
paired peer Host (`X-Clarp-Peer`) is refused `403 {"error": "agents_may_not"}`. Publishing
is unchanged.

### Artifact list summaries: `representation=summary-v1`

`GET /artifacts`, `GET /pinned-artifacts` and `GET /attention/inbox` accept
`representation=summary-v1` when the Host advertises the feature
`artifact_summary_v1` (introduced at contract 73; gate on the feature, not the number). It is `flat-v1` (no `payload`) with
exactly two bodies left out, each replaced by an explicit marker. The rows,
their order, count, filters, paging, archived and pinned rows, `decision` and
every action field are exactly `flat-v1`'s.

- An `html_form` has **no** `content` key; it carries
  `"content_omitted": {"reason": "summary", "bytes": <UTF-8 length>,
  "sha256": "c1:<hex>", "version": <payload version or null>,
  "updated_at": <ms>}`. `sha256` is over the UTF-8 bytes of the decoded
  `content` string, so a client can verify hydrated content. `bytes` may be
  `null` with `"size_unknown": true`, and `sha256` `null` with
  `"hash_pending": true` (content with no UTF-8 encoding, or the request's
  hash budget spent); the client then hydrates before treating it as ready.
- A plan's `plan.goal` has **no** `history` key; it carries
  `"history_omitted": {"reason": "summary", "count": N, "last_at": <ms or
  null>, "digest": "h1:<hex>"}`. The digest is opaque: compare it for
  equality, never recompute it. It changes whenever the history does, even
  when the plan's revision does not; `null` with `"digest_pending": true`
  means hydrate before use.
- Hydrate an item with `GET /artifacts/<id>?representation=flat-v1`: the full
  item without the duplicate `payload`. Without that exact value (none, or any
  other) the route returns the full legacy item, as an older Host always does,
  so decode both shapes. 404 `{"error": "artifact not found"}` means deleted.
- An older Host answers `summary-v1` with 400 `unsupported artifact
  representation` (the inbox: `invalid attention query`). Gate on the
  feature; fall back to `flat-v1` only when it is absent or on that exact 400.
- What the Host bounds, and what it does not. Each request may spend at most
  64 MiB of UTF-8 encoding on markers for cache misses (counting a non-ASCII
  body's size and hashing it both count), checked before any body is encoded
  and exceeded by at most one counting chunk; a marker it cannot afford is
  pending, never wrong. The
  Host's marker caches are bounded by entries and by the bytes they hold. An
  unchanged list rebuild hashes nothing while its rows' identities fit those
  caches; a larger list keeps a stable resident share and rehashes only the
  excess each time, and rows past the budget stay pending (hydrating them
  returns the real content). None of this limits the response
  itself, which is as large as its rows, like any list response. A plan that
  reaches the projection without its stored goal text gets `digest_pending`.

### A checkpoint in a goal's history (Rust Host, issue 805)

`goal.checkpoint` (`GET /task-plans`, `GET /task-plan`, plan artifacts) holds the owner's current
`progress` and `next_work` whole. An entry of `goal.history` of kind `checkpoint` keeps of each
text longer than 280 characters only its first 280 characters followed by `…`, with
`progress_bytes` / `next_work_bytes` (its whole size in UTF-8 bytes) and `progress_sha256` /
`next_work_sha256` (the hex SHA-256 of its UTF-8 bytes) beside it, both of the text without the
blanks around it, as `goal.checkpoint` keeps it; an entry's text equals the current checkpoint's
when the digests match. Shorter texts are kept as they are. Entries written
whole before this are read the same way. Read the whole of an earlier text from the goal's
documents, not from its history.

### Goal keeper, paused steps and waivers (feature `goal_updater`, Host contract 96)

The Goal keeper Janitor (built-in, paused until enabled) keeps durable goals
current beside the agent doing the work
([goal-keeper.md](architecture/goal-keeper.md)); the agent is never prompted.
In every task plan (`GET /task-plans`, `GET /task-plan`, plan artifacts):

- `goal.updater` (or absent): the keeper's own checkpoint, `{at, progress,
  next_work, model, source_refs, changed_steps, through_ms, through_event, by,
  janitor_agent_id}`. Show it beside `goal.checkpoint` (the owner's), as the
  newer of the two by `at`, labelled as the Goal keeper's. Its step changes are
  in `items[].status` and in `goal.history` as kind `updater`. Its writes do
  not change `revision`.
- `plan.updater`: the Goal keeper as this goal sees it, `{enabled,
  janitor_agent_id, last_run_at, last_error, goal_error, retry_at}`. `enabled`
  is the Janitor's own switch (it ships paused); `last_run_at`/`last_error` are
  its latest run; `goal_error`/`retry_at` this goal's last failed update.
  With feature `goal_keeper_receipts` (Host contract 97), `last_receipt` (or
  null) is the Goal keeper's newest receipt for this goal:
  `{run_id, outcome, reason, steps, model, input_tokens, output_tokens,
  duration_ms, error, created_at}`, where `outcome` is one of `updated`,
  `unchanged`, `held_by_evidence_rule`, `refused_owner_changed`, `failed`,
  `skipped`, `cancelled` (and, with feature `goal_keeper_stalled`, Host contract
  98, `stalled`: the goal is active but stalled, reason `idle`, `usage_limit` or
  `provider_error`) and `steps` lists `{item_id, from, to, note}`. `error`
  is a short code, never free text, and a receipt for a goal the keeper did not
  write has empty `progress`/`next_work`.
  Every run leaves one receipt per goal it handled; `GET /janitors/<session>/runs` for
  the Goal keeper shows them under `receipts`, and `clarp-goal receipts
  PLAN_ID [LIMIT]` reads a goal's newest. The updater's ledger event
  (`kind: updater`) carries the message, job and goal-event refs it read in
  `source_refs`.
- `items[].paused`: true for an `in_progress` step of a paused goal. It is not
  running and `elapsed_ms` does not grow; show it as paused, not active.
- `goal.criteria[].waived` (or absent): `{at, reason, by: "user"}`, the user set the
  criterion aside. Completion accepts it without evidence; show the reason.

`POST /task-plan/action` takes `action: "waive"` or `"unwaive"` with `data`
`{criterion_id, reason}` (`reason` required to waive); a present `X-Clarp-Turn` that does not verify answers 403. Only the user may waive or
restore: the store refuses both for any other actor, including a request to this
route that carries an agent's `X-Clarp-Turn` and the owner's own `clarp-goal act`
(an agent could otherwise waive its own criteria and complete without evidence).
A paused goal takes
step updates and a `checkpoint` without `continuation` (it stays paused); a
checkpoint with a `continuation` answers 409 and saves nothing. The Janitor
itself is listed and controlled like any other (`/janitors`), template
`goal-keeper`, effect `goal_update`.

### Tool explanation hit rate: `GET /tool-explanations/stats`

How tool calls were explained over a window, for watching the learning cache
work. Query `window` is `24h` (default), `7d` or `30d`; `bucket` is `hour`
(default) or `day`. Anything else returns 400. Buckets start at UTC multiples
of their size; the last one is the bucket containing `now`.

```json
{
  "window": "24h", "bucket": "hour", "now": 1790000000000,
  "tiers": ["template", "learned", "exact_cache", "jev", "llm", "failed", "miss", "disabled"],
  "buckets": [
    {"start": 1789916400000,
     "counts": {"template": 40, "learned": 22, "exact_cache": 0, "jev": 1, "llm": 9,
                "failed": 1, "miss": 0, "disabled": 3},
     "lookups": 73, "hits": 62, "hit_rate": 0.8493, "mean_latency_ms": 180}
  ],
  "totals": {"counts": {"…": "per tier over the window"}, "lookups": 900, "hits": 700, "hit_rate": 0.7778,
             "learned_entries": 412, "learned_parameterised": 380, "learned_exact_only": 32,
             "learned_by_producer": {"llm": 405, "jev": 7}, "learned_hits": 5100,
             "jev_picks": 12, "llm_calls": 150}
}
```

- Each explained call is one decision, counted in the tier that answered it:
  `template` (a scripted template), `learned` (the permanent learned table),
  `exact_cache` (the 24-hour exact cache), `jev`, `llm`, `failed`, `miss`
  (not admitted: queue full or too many views) or `disabled`. A call with
  several parts counts once, in its most expensive part's tier.
- `hits` is `template + learned + exact_cache`; `lookups` is every tier but
  `disabled`; `hit_rate` is `hits / lookups`, or null without lookups.
  A rising `hit_rate` is the cache learning.
- `learned_*` totals describe the learned table at the current prompt and
  template versions; `jev_picks` and `llm_calls` count decisions in the
  window. `clarp-admin explanations stats` prints the same. Feature
  `tool_explanation_stats`.

## Compatibility policy

The core conversation protocol is **additive-only**. Fields and event
types are added, never renamed, removed, or retyped. A change that cannot
be expressed additively ships as a new event type or a new endpoint, and
the old one keeps working until `min_app_version` (below) moves past
every client that used it. The database schema follows the same rule.

Clients **must ignore** unknown event types and unknown fields on known
types, and must treat a missing optional field as the documented default.
A client that follows this rule keeps working when the server grows; a
client that refuses unknown traffic breaks on every minor release.

`/server-info` `capabilities.features` is the **only** feature gate. No
client sniffs versions to decide whether a surface exists.

An old client is guaranteed:

- the nine core endpoints: `GET /server-info`, `GET /agents/snapshot`,
  `GET /log`, `GET /events` (SSE), `POST /send`, `POST /stop`,
  `POST /transcribe`, `POST /select`, `POST /clips/ack`
- the eleven core event types: `transcript-updated`, `agent-state`,
  `agent-activity`, `agent-roster`, `agent-focus`, `queue-updated`,
  `user-notification`, `audio`, `tts-error`, `server-version`,
  `remote-action`
- the sync algorithm ("The sync algorithm" below): revision cursors,
  `replace_required`, `conversation_id` changes, `has_more` paging
- clip URL precedence: `playlist_url`, then `stream_url`, then `url`
- delivery: a send is delivered if and only if its `u-<client_msg_id>`
  appears in `/log`. HTTP 200 means accepted, not delivered.

The one place compatibility *is* negotiated is the App Store app, which
cannot be upgraded in lockstep with the server. `GET /server-info` carries
`contract.host` (the contract this Host implements, `HOST_CONTRACT`),
`contract.min_ios` (the oldest iOS client contract it still serves,
`MIN_IOS_CONTRACT`) and `contract.features` (the Host contract at which each
capability became available). The app carries its own `ClientContract.current`
and `ClientContract.minimumHost`, sends `X-Clarp-Client: ios/<build>
contract=<n>` on every request, and the Host echoes its verdict back as
`client.status` (`compatible`, `client_outdated`, `unknown`). The app shows a
persistent red banner while either floor is unmet and an amber one while a
feature the user has turned on is missing from the Host. Every bump is a row
in `docs/compatibility.md`; `server-rs/tools/tests/test_rust_contract.py` keeps the
table honest. `clarp_version` and `min_app_version` remain for apps that
predate the contract; a server that sends no `contract` block is treated as
contract 0 and therefore older than any app minimum.

Inside that window, features are negotiated per surface rather than by
version. `/server-info` also carries `capabilities.features`, the product
surfaces this Host implements (`teams`, `oracle`, `heartbeat`, …,
`FEATURES` in `server-rs/crates/clarp-host/src/edge.rs`), so a client hides an entry point the Host
lacks instead of showing a dead toggle; a Host that sends no block hides
nothing. The same idea drives the per-surface catalogues: backends
(`/agent-model-options`, above), sign-in rows (`/backend-auth` lists every
registry adapter whose `login_kind` is not `none`, with that `login_kind`
on the row), and routing providers (`/orchestrator/settings` returns
`providers[]` with `id`, `label`, `detail`, `kind` `backend` | `api`,
`catalog_backend` naming the `/agent-model-options` row that supplies its
models, `installed`, and `effort_options`; a `POST` with a provider outside
that list is a 400). Adding a CLI is a server adapter with its
presentation and flags; no client release is needed for it to look
intentional.

### Local encrypted transport

`GET /server-info` and the pairing exchange's `server` object include optional
`local_connection`: `enabled`, HTTPS `port`, `certificate_sha256` (leaf DER SHA-256),
`urls` (local HTTPS origin candidates) and `service_type` (`_clarps._tcp`). Clients
learn pins only over an already trusted authenticated HTTPS connection, validate
the exact certificate before sending credentials, and use `server_id` to confirm
the paired identity. Bonjour metadata does not authorize certificate trust. The
local endpoint uses the same device tokens and protocol without a relay prefix.

### Server home terminal

`GET /server-terminal` upgrades to a WebSocket for an authenticated full-device
owner. It runs the server user's login shell with the server home as its working
directory. Frames and resize messages use the same protocol as `/terminal/<session>`.
Disconnect closes only this shell process group; no agent binding, dispatch, queue
or provider inference is created. Feature: `server_home_terminal` (Host contract 48).
