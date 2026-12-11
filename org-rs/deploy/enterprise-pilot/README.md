# Pod Enterprise Pilot Deploy Kit

Self-hosted, vendor-agnostic Enterprise Control Plane for **Pod Organizations**:

- **Pod Org Control Plane (`pod-org-server`)**: OIDC SSO (Entra ID, Okta, Google Workspace, Keycloak), SCIM 2.0 provisioning/revocation, Managed Host registry & zero-touch user provisioning (`POST /v1/me/host`), Org > Group model routing profiles, Org > Group skills & MCP governance, Ed25519-signed policy bundles (`GET /v1/bundle`), and SHA-256 hash-chained audit logs.
- **Private AI Gateway (`bifrost`)**: Apache-2.0 Go gateway running strictly inside the internal Docker network (`ai_gateway_internal`) with **zero public ports**. Maps abstract profiles (`pod-fast`, `pod-standard`, `pod-deep`, `pod-private`) to EU-sovereign cloud models (Azure AI Foundry Sweden Central EU, Google Vertex AI `eu`, Amazon Bedrock EU) and local vLLM GPUs.
- **Isolated Per-User Managed Pod Hosts**: Each pilot user receives a dedicated `pod-host` container with isolated storage and scoped credentials; no raw cloud API keys ever enter user devices or Pod Hosts.

---

## 1. Quickstart (3–5 User Pilot)

```bash
cd org-rs/deploy/enterprise-pilot
cp .env.example .env
cp bifrost-config.example.json bifrost-config.json
# Edit .env with your org name, random bootstrap token, and EU provider keys.

docker compose up -d pod-org-server bifrost
```

Verify health and public org discovery:

```bash
curl -s http://127.0.0.1:8787/healthz | jq .
curl -s http://127.0.0.1:8787/.well-known/pod-org.json | jq .
```

Place a TLS reverse proxy (Caddy, Nginx, Envoy, or Azure Application Gateway) in front of `127.0.0.1:8787` at e.g. `https://org.pod.example.com`.

---

## 2. Bootstrap the Org Owner

```bash
ORG_URL="https://org.pod.example.com"

OWNER_TOKEN=$(curl -sS -X POST "$ORG_URL/v1/auth/bootstrap" \
  -H "Content-Type: application/json" \
  -d '{
    "bootstrap_token": "'"$POD_ORG_BOOTSTRAP_TOKEN"'",
    "display_name": "Org Owner",
    "email": "owner@example.com",
    "device_name": "bootstrap-cli"
  }' | jq -r '.access_token')
```

---

## 3. Configure OIDC SSO (Entra ID, Okta, Google, or Keycloak)

`pod-org-server` accepts any standard OIDC IdP with PKCE (`S256`) and JWKS (`RS256` or `ES256`).

### Microsoft Entra ID

```bash
TENANT_ID="<your-entra-tenant-id>"
curl -sS -X PUT "$ORG_URL/v1/auth/oidc/config" \
  -H "Authorization: Bearer $OWNER_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "enabled": true,
    "issuer_url": "https://login.microsoftonline.com/'"$TENANT_ID"'/v2.0",
    "client_id": "<entra-app-client-id>",
    "client_secret": "<entra-app-client-secret>",
    "jwks_uri": "https://login.microsoftonline.com/'"$TENANT_ID"'/discovery/v2.0/keys",
    "authorization_endpoint": "https://login.microsoftonline.com/'"$TENANT_ID"'/oauth2/v2.0/authorize",
    "token_endpoint": "https://login.microsoftonline.com/'"$TENANT_ID"'/oauth2/v2.0/token",
    "group_claim": "groups",
    "group_role_map": {
      "Pod-Org-Admins": "org_admin",
      "Pod-Engineering-Leads": "group_admin",
      "Pod-Pilot-Users": "member"
    }
  }'
```

### Okta / Keycloak / Google Workspace

Swap the four OIDC endpoints for your IdP:

- **Okta**:
  - `issuer_url`: `https://<tenant>.okta.com/oauth2/default`
  - `jwks_uri`: `https://<tenant>.okta.com/oauth2/default/v1/keys`
  - `authorization_endpoint`: `https://<tenant>.okta.com/oauth2/default/v1/authorize`
  - `token_endpoint`: `https://<tenant>.okta.com/oauth2/default/v1/token`
- **Keycloak**:
  - `issuer_url`: `https://sso.example.com/realms/<realm>`
  - `jwks_uri`: `https://sso.example.com/realms/<realm>/protocol/openid-connect/certs`
  - `authorization_endpoint`: `https://sso.example.com/realms/<realm>/protocol/openid-connect/auth`
  - `token_endpoint`: `https://sso.example.com/realms/<realm>/protocol/openid-connect/token`
- **Google Workspace**:
  - `issuer_url`: `https://accounts.google.com`
  - `jwks_uri`: `https://www.googleapis.com/oauth2/v3/certs`
  - `authorization_endpoint`: `https://accounts.google.com/o/oauth2/v2/auth`
  - `token_endpoint`: `https://oauth2.googleapis.com/token`

Check that `/.well-known/pod-org.json` now reports `"oidc_enabled": true`.

---

## 4. Configure Org Model Routing, Skills, and MCP Governance

Lock the organization into **Managed Mode** (`allow_raw_models: false`, DLP fallback to `pod-private`):

```bash
curl -sS -X PUT "$ORG_URL/v1/routing/org" \
  -H "Authorization: Bearer $OWNER_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "managed_mode": true,
    "gateway_url": "http://bifrost:8080/v1",
    "allow_raw_models": false,
    "dlp_fallback_profile": "pod-private",
    "profiles": [
      {
        "id": "pod-fast",
        "label": "Fast (EU)",
        "description": "Quick EU responses",
        "default": false,
        "local_only": false,
        "upstream_model": "azure/gpt-5-mini-eu"
      },
      {
        "id": "pod-standard",
        "label": "Standard (EU)",
        "description": "Default balanced EU model",
        "default": true,
        "local_only": false,
        "upstream_model": "azure/gpt-5-eu"
      },
      {
        "id": "pod-deep",
        "label": "Deep Reasoning (EU)",
        "description": "High-reasoning EU analysis",
        "default": false,
        "local_only": false,
        "upstream_model": "bedrock/eu.anthropic.claude-opus-4-1-v1:0"
      },
      {
        "id": "pod-private",
        "label": "Private Local GPU",
        "description": "Zero cloud egress — on-prem vLLM",
        "default": false,
        "local_only": true,
        "upstream_model": "vllm-local/qwen3-32b-instruct-eu-local"
      }
    ]
  }'
```

Notice that `GET /.well-known/pod-org.json` exposes only the safe public summary of `routing_profiles` (omitting `upstream_model` and `gateway_url`).

---

## 5. Register 3–5 Pilot Users' Managed Hosts

Start isolated per-user `pod-host` containers (`docker compose --profile managed-hosts up -d`) and register each host in the control plane:

```bash
# Assign a dedicated managed host to a specific user_id (or group_slug, or omit both for org default):
curl -sS -X POST "$ORG_URL/v1/managed-hosts" \
  -H "Authorization: Bearer $OWNER_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{
    "user_id": "<pilot-user-1-id>",
    "host_name": "pilot-user-1-eu",
    "host_url": "https://user1.hosts.pod.example.com",
    "host_token": "'"$PILOT_USER1_HOST_TOKEN"'",
    "host_mode": "managed"
  }'
```

When a pilot user signs in on Pod Desktop or Pod iOS via OIDC, the client calls:

1. `GET /.well-known/pod-org.json` — discovers `oidc_start_url`, `provision_url`, `bundle_url`, `org_public_key`, and safe `routing_profiles`.
2. `POST /v1/me/host` — resolves the user's assigned Managed Host (`user_id` -> `group_slug` -> org default) and returns `{ host_url, host_mode, host_name, session_token, bundle_url, org_public_key }`.
3. `GET /v1/bundle` — fetches the Ed25519-signed policy bundle containing effective routing, Org > Group skills, and Org > Group MCP governance.

---

## 6. Air-Gapped / Local-Only Option

To run a 100% air-gapped pilot using only on-prem vLLM GPUs, remove `ai_upstream_egress` from the `bifrost` service in `docker-compose.yml` and attach your local `vllm-local` container to `ai_gateway_internal`.
