# `pod-org-host` Canonical Wire & Behavior Specification (`v1`)

**Status:** Normative contract for 100% self-hosted `pod-org-host` + Tier 2 `pod-host --org` integration.  
**Portability:** Every endpoint, status code, JSON field, SSE event, and security invariant below MUST pass black-box HTTP/SSE verification identically.

---

## 1. CLI & Runtime Contract

Binary name: `pod-org-host`

Required subcommands / flags:
- `pod-org-host serve --data <DIR> --listen <HOST:PORT> [--org-name <NAME>] [--bootstrap-token <TOKEN>]`
  - Starts HTTP/1.1+SSE server backed by embedded SQLite (`<DIR>/org.db`, WAL mode, `busy_timeout=5000`, `foreign_keys=ON`).
  - Generates and persists an Ed25519 org signing keypair in `<DIR>/org.key` (0600) on first boot; prints bootstrap owner token on stdout/log if no owner exists yet (or uses `--bootstrap-token` when supplied for deterministic tests/provisioning).
  - Binds and serves `GET /healthz` returning `200 {"ok":true,"org_id":"...","org_name":"...","public_key":"<base64>","version":"1"}`.
- `pod-org-host --version` -> prints version and exits 0.

---

## 2. Authentication — Tier 1 (Zero-IdP) & Tier 2 (Enterprise OIDC/PKCE + SCIM)

### Tier 1 — Zero-IdP Bootstrap, Invites & Device Code Flow
1. **Bootstrap Owner:** `POST /v1/auth/bootstrap`
   - Body: `{"bootstrap_token":"...","display_name":"...","email":"...","device_name":"...","device_public_key":"<b64?>"}`
   - First-time only (returns `409 already_bootstrapped` once an `org_owner` exists; `401` on bad token).
   - Returns `200 {"user":{...},"device_id":"...","access_token":"...","refresh_token":"..."}`.
2. **Invites (Admin/Owner only):**
   - `POST /v1/invites` -> `{"email":"...","display_name":"...","role":"member|group_admin|org_admin|external_guest","groups":["sales"],"room_ids":["..."],"ttl_seconds":3600}` -> `201 {"invite_id":"...","code":"...","join_url":"pod://org-join?..."}`
   - `POST /v1/auth/join` -> `{"code":"...","device_name":"...","device_public_key":"<b64?>"}` -> single-use exchange (`409` on replay, `410` on expired), returns `200 {"user":{...},"device_id":"...","access_token":"...","refresh_token":"..."}`.
3. **Token Refresh & Device Revocation:**
   - `POST /v1/auth/refresh` -> `{"refresh_token":"..."}` -> rotates and returns fresh `{"access_token":"...","refresh_token":"..."}` (`401` on reused/revoked refresh token).
   - `DELETE /v1/devices/:device_id` (self or admin) -> `200 {"ok":true}`; revoked device's `access_token` IMMEDIATELY returns `401` on subsequent requests.
4. **Personal `pod-host` Device Code Flow (`pod-host org join`):**
   - `POST /v1/auth/device/start` -> `{"host_name":"...","host_public_key":"<b64?>","mode":"personal|runner"}` -> `200 {"device_code":"...","user_code":"XXXX-XXXX","expires_in":300,"interval":2}`
   - `POST /v1/auth/device/approve` (authenticated human) -> `{"user_code":"XXXX-XXXX"}` -> `200 {"ok":true,"host_id":"..."}`
   - `POST /v1/auth/device/poll` -> `{"device_code":"..."}` -> `202 {"status":"authorization_pending"}` until approved, then `200 {"status":"approved","host_id":"...","host_token":"...","org_id":"...","org_public_key":"...","user_id":"..."}`.
5. **Dedicated Shared Org Runner Enrollment (Org Admin/Owner only):**
   - `POST /v1/runners` -> `{"name":"...","groups":["engineering"]}` -> `201 {"runner_id":"...","enrollment_token":"..."}`
   - `POST /v1/runners/enroll` -> `{"enrollment_token":"...","host_public_key":"<b64?>"}` -> `200 {"runner_id":"...","host_token":"..."}` (single-use).

### Member offboarding

A signed-in owner or administrator sends `POST /v1/users/{id}/offboard`
with no body or an empty JSON object. The same transaction runs for
`PATCH /v1/users/{id}` with `{"active":false}` and SCIM deactivation.
It revokes the user's credentials and invitations, suspends personal
assignments and appends an immutable `user_offboarded` receipt. Removing
the last active owner returns 409. An administrator cannot retire an owner.

The member API returns 200 with `user`, `counts` and `pending_stops`.
Access ends before any stop callback. An inactive member's unexpired
access and Host credentials receive 403 for `/v1/me/host` and `/v1/bundle`.
See the [offboarding contract](../../org-rs/member-api.md#offboard-a-member)
for counts, retries and reactivation rules.

### Tier 2 — Enterprise OIDC/PKCE & SCIM 2.0
1. **OIDC Config (Org Owner only):**
   - `PUT /v1/auth/oidc/config` -> `{"enabled":true,"issuer_url":"...","client_id":"...","jwks_uri":"...","authorization_endpoint":"...","token_endpoint":"...","group_claim":"groups","group_role_map":{"Sales":"member","Platform-Admins":"org_admin"}}` -> `200 {"ok":true}`
   - `GET /v1/auth/oidc/config` -> returns config (redacting any client secret).
2. **OIDC PKCE Login & Callback:**
   - `POST /v1/auth/oidc/start` -> `{"redirect_uri":"...","code_challenge":"...","code_challenge_method":"S256","device_name":"..."}` -> `200 {"state":"...","authorization_url":"..."}`
   - `POST /v1/auth/oidc/callback` -> `{"state":"...","code":"...","code_verifier":"..."}` -> exchanges code with configured `token_endpoint` (supports local/mock OIDC IdP in tests!), verifies JWT RS256/ES256 signature against `jwks_uri`, `iss`, `aud`, `exp`, and PKCE `code_verifier`, auto-provisions/updates user + group memberships from `group_claim`, and returns `200 {"user":{...},"device_id":"...","access_token":"...","refresh_token":"..."}`.
3. **SCIM 2.0 Provisioning (`/scim/v2/`, authenticated with Org Owner SCIM bearer token via `POST /v1/auth/scim/token`):**
   - `POST /scim/v2/Users` (create user), `GET /scim/v2/Users` (list), `PATCH /scim/v2/Users/:id` (update `active: false` -> **IMMEDIATELY revokes all active device tokens & host tokens for that user!**).
   - `POST /scim/v2/Groups` (create group with members), `PATCH /scim/v2/Groups/:id` (add/remove members -> updates group memberships immediately).

---

## 3. Groups, RBAC, Mandatory Rules & Skill Packs

### Roles & Enforcement
Roles: `org_owner`, `org_admin`, `group_admin`, `member`, `external_guest`.
- `GET /v1/me` -> returns caller's user profile, role, group memberships, and group_admin group IDs.
- `POST /v1/groups` (org_owner/org_admin) -> `{"slug":"sales","name":"Sales","data_classification":"public|internal|confidential_local"}` -> `201`.
- `POST /v1/groups/:slug/members` (org_owner/org_admin/group_admin of that group) -> `{"user_id":"...","is_group_admin":false}` -> `200`.
- **RBAC invariant:** `group_admin` of `sales` CAN publish rules/skills/MCP bindings for `sales`, CANNOT mutate `engineering` (`403`) or org-level mandatory rules (`403`). `member` CANNOT publish mandatory rules (`403`). `external_guest` CANNOT list org directory, skills, or MCP catalog (`403`) — only access explicitly assigned Room(s) and Artifact(s).

### 3-Layer Mandatory Rules & Signed Policy Bundle
- `PUT /v1/policies/org` (org_owner/org_admin): `{"rules":[{"id":"no-external-email","text":"...","enforcement":"approval_required|deny|instruction"}],"denied_tools":["..."],"denied_domains":["..."],"data_classification":"internal","require_local_stt":false}` -> increments monotonic `policy_revision` and returns `200`.
- `PUT /v1/groups/:slug/policy` (org_owner/org_admin/group_admin of `:slug`): group-level rules & skills list (cannot remove org denials or weaken `data_classification`!).
- `POST /v1/skills` (org_owner/org_admin for `scope:"org"`, or group_admin for `scope:"group:<slug>"`): `{"name":"sales-rfp","version":"1.0.0","scope":"group:sales","content":"...","sha256":"<hex>"}` -> verifies SHA-256 matches `content` (`400` on mismatch!), stores versioned skill -> `201`.
- `GET /v1/bundle` (authenticated user or joined `pod-host`): returns the caller's effective merged **Ed25519-signed Policy & Skill Bundle**:
  - `{"org_id":"...","revision":N,"issued_at":MS,"user_id":"...","groups":[...],"effective_classification":"...","require_local_stt":bool,"org_rules":[...],"group_rules":[...],"denied_tools":[...],"denied_domains":[...],"skills":[...],"mcp_servers":[...],"signature":"<base64-ed25519-over-canonical-payload>"}`
  - Supports `If-None-Match` / `ETag` (`304 Not Modified` when unchanged).

### Opt-in skill proposals

The [sharing guide](../../org-rs/docs/team-sharing.md) describes the CLI and
redaction rules. These endpoints require a signed-in internal user's device.

- `POST /v1/skills/proposals` accepts `{"consent":true,"scope":"group:ops","name":"check-release","content":"Check the release log."}`, with optional `description` and `version`. A 201 returns the pending proposal with its `id`, rendered Markdown, `sha256`, scope, author and timestamps. Unredacted text or missing consent cannot enter the queue. Unknown fields, including transcript and session references, are refused.
- `GET /v1/skills/proposals` returns `{"proposals":[...]}` for the submitter and eligible reviewers only. A `personal` proposal is visible only to its submitter.
- `POST /v1/skills/proposals/{id}/withdraw` lets the submitter withdraw a pending candidate and clears the draft text in the queue. A completed review returns 409.
- `POST /v1/skills/proposals/{id}/approve` and `/reject` take an empty body or `{}`. Review requires an Org owner, Org administrator or the explicit administrator of that group. Only an owner may self-review a shared draft. Personal reviews require the proposer. Success returns `id`, `status`, `skill_id` and `policy_revision` (the latter two null for rejection). Replays and name conflicts return 409. Publication, review, revision and audit commit together.
- `PUT /v1/skills/subscriptions` takes `{"scope":"group:ops","enabled":true}` or the equivalent for `org`. `GET` returns `{"subscriptions":["group:ops"]}`. Shared promotions require both consent and current membership to enter the signed bundle. Personal approvals enter only that user's bundle.

### Team front desks

- `POST /v1/front-desk` registers `{"desk_id":"help","group_slug":"ops","owner_user_id":"usr_example","artifact_ids":["art_example"]}` (201). A group maintainer or Org administrator selects same-group standalone text publications. Omitting the owner designates the caller. Other owners must accept with `POST /v1/front-desk/{desk_id}/accept`. `GET /v1/front-desk` lists visible desks. `DELETE /v1/front-desk/{desk_id}` removes a desk and its requests.
- `POST /v1/front-desk/{desk_id}/ask` accepts `{"question":"Where is the release checklist?"}` from an active group member or enrolled member Host. Other authenticated callers receive 403. Only `question` and the optional `escalate` boolean are accepted. False forbids handoff, true requests it, omission enables automatic routing.
- A 200 returns `desk_id` and `status`. An `answered` result has verbatim `answer` and `source` with `artifact_id`, `title` and `sha256`. A miss is `no_match`. A judgment with handoff disabled is `needs_review`. Otherwise `approval_required` carries `escalation` with `owner_user_id`, `approval_id` and `decision_card`. The card contains the exact question, `response_type: "approval"` and the two structured Yes and No actions.
- `GET /v1/front-desk/approvals` lists the owner's pending desk cards. They also appear on `GET /v1/approvals`. Only the designated owner can `POST /v1/approvals/{id}/resolve` with `{"decision":"approved"}` or `{"decision":"rejected"}`. A second resolution returns 409. The requester reads `pending`, `approved` or `rejected` from `GET /v1/front-desk/{desk_id}/requests/{id}`. Desk decisions cannot be consumed as tool approvals.

---

## 4. Org MCP Registry & Self-Hosted `pod-mcp-gateway`

1. **MCP Registry:**
   - `POST /v1/mcp/servers` (org_owner/org_admin/group_admin for group scope): `{"id":"hubspot","name":"HubSpot CRM","transport":"streamable_http|stdio","url":"...","command":"...","args":[...],"scope":"org|group:sales","policy":"required|approved|denied","requires_approval_tools":["send_email","delete_deal"],"upstream_headers":{"Authorization":"Bearer secret"}}` -> `201` (NOTE: `upstream_headers` secrets are NEVER returned in `GET /v1/mcp/servers` or `GET /v1/bundle`!).
   - `GET /v1/mcp/servers` -> lists caller-visible catalog with secrets stripped.
2. **Self-Hosted `pod-mcp-gateway` (`POST /v1/mcp/gateway/:server_id`):**
   - JSON-RPC 2.0 Streamable-HTTP MCP proxy (`tools/list`, `tools/call`).
   - Enforces RBAC (caller must have access to `server_id`'s group/org; `denied` servers return `403`).
   - Injects server-side `upstream_headers` transparently when forwarding to the upstream MCP server (secrets never leave `pod-org-host`).
   - If `tools/call` targets a tool listed in `requires_approval_tools` without an approved `approval_id`, returns a structured `approval_required` JSON-RPC response and creates a pending **Approval Card** (`POST /v1/approvals/:id/resolve` by `group_admin`/`org_admin`)!
   - Records every `tools/call` in the immutable Audit Log with `user_id`, `agent_id`, `server_id`, `tool_name`, `decision`, `latency_ms`.

---

## 5. Shared Artifacts Library

- `POST /v1/artifacts` -> `{"title":"...","summary":"...","content_type":"text/html|text/markdown|application/json","content":"...","scope":"private|group:<slug>|org","source_room_id":"...","source_agent":"..."}` -> `201 {"artifact_id":"...","sha256":"...","created_at":MS}`
- `GET /v1/artifacts?scope=...&q=...` -> lists/searches artifacts visible to caller (strict ACL enforcement: `engineering` member cannot see `group:sales` artifacts; `external_guest` cannot see `org` artifacts).
- `GET /v1/artifacts/:id` -> returns full artifact (`403` if unauthorized).

---

## 6. Room Chats, SSE Streaming & Cross-Colleague Open Room Protocol (`v1`)

- `POST /v1/rooms` -> `{"name":"eng-backend","kind":"group|dm","group_slug":"engineering","member_user_ids":[...],"guest_user_ids":[...],"max_hops":2}` -> `201 {"room_id":"..."}`
- `POST /v1/rooms/:id/messages` -> signed/attributed envelope:
  `{"body":"...","from_agent":"...","mentions":["@agent-a"],"reply_to":"...","hop_count":0,"artifacts":["..."]}`
  - Server stamps authoritative `id`, `seq`, `room_id`, `from_user_id`, `from_display_name`, `trust_tier` (`internal` vs `external_peer` for guests/external hosts), `ts_ms`, and `org_signature` (Ed25519).
  - **Circuit breaker:** If `hop_count > room.max_hops` (default 2) OR room is halted (`stopped == true`), returns `409 hop_limit_exceeded` / `409 room_stopped`!
- `GET /v1/rooms/:id/history?after_seq=0&limit=50` -> paginated messages (`403` if not a room member/group member).
- `GET /v1/rooms/:id/events` -> real-time SSE stream (`text/event-stream`, supports `Last-Event-ID` catch-up, emits `message` and `room-stopped` events with `id: <seq>`).
- `POST /v1/rooms/:id/stop` -> emergency human halt (`stopped: true`, broadcasts `room-stopped` SSE event); `POST /v1/rooms/:id/resume` re-enables posting.
- `GET /v1/peers/:id/card` -> public peer/org card (`org_id`, `public_key`, capabilities, supported protocol version).

---

## 7. Shared Org Agents & "Graduate Local Agent -> Shared Org Agent" Transfer

- `POST /v1/agents/transfer` -> promotes a local agent to a shared org/group agent:
  - Body: `{"name":"Sales RFP Helper","group_slug":"sales","mode":"clean_handoff|scrubbed_history","summary":"...","skills":[...],"artifacts":[...],"transcript":[{"role":"user","text":"..."}]}`
  - **Built-in Server-Side DLP Scrubber (defense-in-depth!):** Automatically redacts secret patterns (`sk-...`, `ghp_...`, `gho_...`, `xoxb-...`, `AKIA...`, `Bearer <token>`, `-----BEGIN ... PRIVATE KEY-----`, `/home/<user>/...` & `/Users/<user>/...` local paths) before storing, and returns `{"agent_id":"...","redactions_count":N,"redacted_fields":[...]}`!
- `GET /v1/agents?group_slug=...` -> lists shared org agents accessible to caller (respecting group ACLs).
- `POST /v1/agents/:id/turns` -> posts a human-attributed turn to a shared org agent (stamping `from_user_id` + `from_display_name`), returning `201 {"turn_id":"...","attributed_prompt":"[<display_name>]: <body>"}`.

---

## 8. Immutable Audit Log & Compliance Export

- `GET /v1/audit?since_ms=0&limit=100` (Org Owner / Org Admin only; `403` for members/guests):
  - Returns append-only, hash-chained audit records (`seq`, `ts_ms`, `actor_user_id`, `action`, `resource`, `outcome`, `prev_hash`, `entry_hash`) covering auth/bootstrap/join/OIDC/SCIM, device revocation, policy/skill updates, MCP gateway calls, approvals, room stops, and agent transfers (metadata only — never raw secrets!).
  - `GET /v1/audit/verify` -> verifies unbroken SHA-256 hash chain (`200 {"ok":true,"checked":N}`).

---

## 9. `pod-bridge-mcp` & Tier 2 `pod-host --org` Integration

1. **`pod-bridge-mcp`:** Lightweight MCP stdio server exposing `room_list`, `room_read`, `room_send`, `artifact_search`, `artifact_publish` against `pod-org-host` so colleagues on plain Claude Code / Cursor / Codex join Rooms & Artifacts without installing Pod.
2. **Tier 2 `pod-host --org` Integration (`server-rs/`):**
   - Implement a clean, tested org-client module in `server-rs/crates/clarp-host/src/org.rs` (wired into `clarp-host` without breaking any existing tests, zero `unsafe`, zero `user_version` bumps):
     - Fetches & verifies the Ed25519-signed `GET /v1/bundle` from `pod-org-host` (with `ETag`/`304` support).
     - Enforces `org_rules` + `denied_tools` + `effective_classification == "confidential_local"` (`cloud_speech = false` / local STT enforcement!).
     - Materializes org-approved MCP configs cleanly for harnesses (e.g. Claude Code `--strict-mcp-config` JSON generator) with unit tests.
     - Applies **3-Layer Host Prompt Shield** to inbound Room messages (`trust_tier == "external_peer"` -> untrusted framing, deterministic injection-pattern screening, structural capability downgrade + outbound Egress DLP scrubber).
     - Adds multi-user `display_name` attribution formatting on shared-runner turns (`[Alice]: ...`).
3. **Self-Hosted Deployment:** `Dockerfile` + `docker-compose.yml` + `systemd` unit example for running `pod-org-host` 100% self-hosted.

---

## 10. Required Acceptance Verification

Every single section (1–9) MUST have automated tests proving:
- Tier 1 bootstrap, single-use invite, token refresh + reuse rejection, immediate device revocation, Device Code flow, and Runner enrollment.
- Tier 2 OIDC PKCE callback against a real local mock OIDC IdP (JWKS signature verify + `group_claim` sync) AND SCIM 2.0 user/group provisioning + `active: false` immediate token revocation.
- RBAC matrix (`org_owner`, `org_admin`, `group_admin`, `member`, `external_guest` — including negative `403` tests across groups!).
- Signed Policy & Skill Bundle verification (Ed25519 signature check + `304 Not Modified` + SHA-256 mismatch rejection).
- MCP Registry secret hiding + `pod-mcp-gateway` live proxy + `requires_approval_tools` approval card workflow.
- Shared Artifacts ACL isolation & search.
- Room Chats + real-time SSE streaming + `Last-Event-ID` catch-up + `max_hops` circuit breaker + `/stop` emergency halt.
- Agent Transfer DLP scrubbing (secrets + local paths redacted!) & multi-user turn attribution.
- Audit Log SHA-256 hash chain verification.
- `pod-bridge-mcp` tool dispatch test.
- `server-rs` `org.rs` unit/integration tests (Ed25519 bundle verify, confidential_local enforcement, MCP config materializer, Prompt Shield + Egress DLP) passing `server-rs.yml`.
