# Pod Organizations & `pod-org-server` — 100% Self-Hosted Architecture Plan

**Status:** Approved architectural direction (2026-12-08)  
**Deployment Mandate:** **100% self-hosted** — single Rust binary (`pod-org-server`), embedded SQLite (WAL), optional Git-backed config (`pod-org-config`), zero mandatory SaaS or third-party control plane.

---

## 1. Why 100% Self-Hosted Wins

- **Full data & key sovereignty:** Every org rule, skill pack, MCP credential, shared artifact, room transcript, and audit log stays on infrastructure the organization controls (company VM, on-prem Linux box, private Tailscale tailnet, or self-hosted relay).
- **Single-box to multi-runner scaling:** A small team runs `pod-org-server` + one isolated `pod-host --org ...` runner on a single Linux VM/container. Larger orgs scale out to dedicated department `pod-host` runners (Sales, Engineering, Finance) plus employees' personal laptops joined via `pod-host --org`.
- **Multi-harness governance moat:** Unlike Claude Enterprise (Claude-only) or Codex Enterprise (Codex-only), `pod-org-server` enforces **one signed policy bundle** (mandatory rules, group skills, MCP allowlists/gateway, data classification, spend caps, audit logs) across **Claude Code, Codex, Gemini/AGY-ACP, and OpenCode** simultaneously.

---

## 2. Core Architectural Decisions

### A. MCP Strategy: Control Plane + Harness Materializer + Optional Gateway (NOT a Custom LLM Tool Loop)
Pod does **not** re-implement an LLM MCP tool-execution loop. Native harnesses keep owning streaming tool calls, retries, compaction, and protocol updates while Pod governs and proxies MCP:

1. **Org MCP Catalog & Policy (`pod-org-server`):** Admins register vetted MCP servers with department targeting and policy mode (`required`, `approved`, `denied`).
2. **Harness Materializer (`pod-host`):** Compiles the effective policy (`Org > Group > User`) into each harness's native configuration before every org-scoped turn (Claude Code `--strict-mcp-config`, Codex `config.toml`, AGY-ACP, OpenCode).
3. **Self-Hosted `pod-mcp-gateway` (Streamable HTTP):** For sensitive corporate integrations (CRM, ERP, Jira, internal DBs), `pod-org-server` exposes an authenticated MCP endpoint per group. Secrets never touch employee laptops; every tool call is identity-stamped (`org_user_id`, `agent_id`), RBAC-checked, approval-gated, and logged — and colleagues using plain Claude Code, Cursor, or Codex CLI can connect directly without installing Pod.

### B. Identity, Groups & RBAC (Zero-SaaS Default + Enterprise OIDC/SCIM)
- **Zero-dependency default auth:** Org-issued invite links + Ed25519 device/Host keypairs (works air-gapped or on any small team server with zero external IdP).
- **Enterprise auth (optional):** Standard OIDC (Entra ID, Authentik, Keycloak, Okta) + SCIM group sync.
- **Hierarchy:** `Organization -> Groups / Departments (Sales, Engineering, Finance, ...) -> Users -> Hosts (Personal + Shared Runners) -> Agents`.
- **Roles:**
  - `org_owner`: SSO/SCIM, retention & data classification policy, compliance exports, org admin lifecycle.
  - `org_admin`: Org Mandatory Rules (locked everywhere), global MCP catalog & allow/deny policy, group management, shared runners, spend caps.
  - `group_admin`: Scoped strictly to their department (e.g. Head of Sales publishes Sales skills, Sales rules that cannot weaken Org rules, Sales MCP bindings, Shared Sales Agents, and approves escalated Sales actions).
  - `member`: Personal Host + Shared Group Agents + Group Rooms + Group Artifact Library + local-to-org agent transfer.
  - `external_guest`: Scoped to explicit Room(s) or Artifact(s) only; zero access to internal org directory, skills, or MCP gateway; all messages enter under `trust_tier: external_peer`.

### C. 3-Layer Mandatory Rules & Git-Backed Skill Sync
1. **Layer 1 — Org Mandatory Policy (Non-Overridable):** Security denials, DLP patterns, data classification (`public` / `internal` / `confidential_local`), forbidden domains/tools, mandatory human approval gates. Enforced structurally by `pod-host` + harness flags/hooks (never prompt-text alone).
2. **Layer 2 — Group / Department Pack:** Department rules, versioned SHA-pinned skills (reusing `managed_skills.rs` machinery), department MCP catalog, default agent templates, and shared group artifacts.
3. **Layer 3 — Personal / Local:** User's private skills and private non-org agents (100% isolated from org visibility and telemetry).

### D. 4 Unified Collaboration & Runtime Modes
1. **Personal Host Joined to Org (`pod-host --org <url>`):** Private personal agents stay strictly local/invisible; org-scoped agents inherit mandatory rules, group skills, and approved MCPs.
2. **Shared Org Agents (on Dedicated Isolated Runners):** Always-on shared team agents running in containers with org credentials only, **multi-user attribution** (`[Peter]: ...` / `[Sara]: ...`), shared memory, and shared artifacts.
3. **Transfer / Graduate Local Agent -> Shared Org Agent:** Built on `moving-an-agent` + Transit with a mandatory **Pre-Transfer Privacy & DLP Gate** (choose Clean Handoff vs Full Scrubbed History; strips local paths, `.env`/tokens, and private turns; shows diff preview before upload).
4. **Group Chats & Cross-Colleague Rooms (Open Room Protocol `v1`):** Hosted on `pod-org-server` via 5 HTTP+SSE endpoints (`POST /v1/rooms/:id/messages`, `GET /v1/rooms/:id/events`, `GET /v1/rooms/:id/history`, `POST /v1/rooms/:id/stop`, `GET /v1/peers/:id/card`) + `pod-bridge-mcp` (~200 LOC) for non-Pod colleagues, protected by 3-layer Host-enforced Prompt Shields (signed untrusted framing, pre-delivery screening, structural capability downgrade + egress DLP + `max_hops = 2`).

---

## 3. Data Classification & Enterprise Differentiators

- **Data Classification Tiers (extending `bound_privacy` + `codex_own_provider` + `cloud_speech: false`):** Tagging a group/agent `confidential_local` automatically locks it to local STT (Whisper / Cohere Transcribe 2), zero-retention enterprise LLM endpoints (Azure/Vertex/Bedrock/self-hosted), and redacted push previews.
- **Cross-Role Mobile Approval Routing:** Escalated agent actions (external customer emails, prod deploys, CRM writes) route native Pod Approval Cards to the Group Admin's phone/watch with full audit provenance.
- **Shared Artifact Library:** Publish HTML reports, dashboards, specs, and files to `private`, `group:<name>`, `org`, or expiring link — searchable and attachable by teammates and agents.
- **GitOps Org Config (`pod-org-config`):** Optional Git repo holding rules, skills, templates, and MCP policies for PR-reviewed, signed rollouts and instant rollback.

---

## 4. Phased Build Roadmap

- **Phase 1 — Multi-User Shared Host Foundation:** Add `user_id`, `display_name`, and `admin`/`member` role to paired device tokens on `pod-host`; stamp human attribution on turns & chat UI; ship hardened self-hosted Team Host container/systemd recipe.
- **Phase 2 — `pod-org-server` Core (Rust crate in `server-rs/`):** Single binary + SQLite (WAL) for Orgs, Groups, RBAC, signed Policy & Skill Pack sync (`pod-host --org`), and Shared Artifact Library.
- **Phase 3 — Org MCP Registry, Harness Materializer & `pod-mcp-gateway`:** Per-group MCP allow/deny/required policies, native config generation across all 4 harnesses, and self-hosted Streamable-HTTP MCP proxy with server-side credentials & audit logs.
- **Phase 4 — Group Rooms + "Graduate to Org" + `pod-bridge-mcp`:** Mount Open Room Protocol `v1` on `pod-org-server`, ship `pod-bridge-mcp`, wire 3-layer Host Prompt Shields, and add Privacy-Scrubbed Agent Transfer.
- **Phase 5 — Enterprise Polish:** Self-hosted OIDC/SCIM integration, department spend budgets & helper-inclusive cost rollups (`#903`), Data Classification enforcement, and SIEM-ready Compliance Audit API.
