# Pod Enterprise Pilot Deploy Kit

Use [the base deployment guide](../README.md) for storage, backups and first-owner setup. The following components can run separately.

- **Pod Org Control Plane (`pod-org-server`)**: OIDC SSO (Entra ID, Okta, Google Workspace, Keycloak), SCIM 2.0 provisioning/revocation, Managed Host registry & zero-touch user provisioning (`POST /v1/me/host`), Org > Group model routing profiles, Org > Group skills & MCP governance, Ed25519-signed policy bundles (`GET /v1/bundle`), and SHA-256 hash-chained audit logs.
- **Private AI Gateway (`bifrost`)**: Apache-2.0 Go gateway running strictly inside the internal Docker network (`ai_gateway_internal`) with **zero public ports**. Maps abstract profiles (`pod-fast`, `pod-standard`, `pod-deep`, `pod-private`) to EU-sovereign cloud models (Azure AI Foundry Sweden Central EU, Google Vertex AI `eu`, Amazon Bedrock EU) and local vLLM GPUs.
- **Isolated Per-User Managed Pod Hosts**: The optional profile illustrates one user. Supply a compatible Host image and provision a distinct credential and storage volume for each user. The control plane does not create these containers.

---

## 1. Quickstart (3–5 User Pilot)

```bash
cd org-rs/deploy/enterprise-pilot
cp .env.example .env
../prepare-bootstrap
# Edit the organization display name and bind address in .env.
docker compose up --build -d pod-org-server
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
# The setup request and response contain credentials. Pass them over pipes.
OWNER_TOKEN=$(jq -n --rawfile secret secrets/bootstrap \
  '{bootstrap_token:($secret|rtrimstr("\n")),display_name:"Org Owner",email:"owner@example.com",device_name:"bootstrap-cli"}' |
  curl -fsS "$ORG_URL/v1/auth/bootstrap" -H "Content-Type: application/json" --data-binary @- |
  jq -er '.access_token')
```

Keep the owner session private and clear it after setup. The requests below
illustrate payload shapes. Feed real client credentials from your secret store.
Do not paste live secrets into commands, run with shell tracing or save response
bodies to a shared log.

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

First supply a compatible adapter image via `POD_HOST_IMAGE`. The sample expects
an entry point that reads the environment shown in Compose, including the listen
address, data directory, gateway and scoped token. A stock Host executable does
not interpret all these settings. Check the adapter on a disposable instance,
including the actual device token handshake. The registry can also point to
existing Hosts without running this profile.

For the optional gateway, copy `bifrost-config.example.json` to
`bifrost-config.json`, remove unused providers and supply only the credentials
required by the selected providers. Pin a tested gateway image by digest in
`BIFROST_IMAGE`. Run `docker compose --profile gateway up -d bifrost` for the
gateway alone. For the full example set the adapter token and scoped gateway key
and run `docker compose --profile managed-hosts up -d`. Container environment
values are visible to Docker administrators. Use a secret-aware adapter for
production. Verify that the gateway has no published ports.

Register each verified Host in the control plane.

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

For a local model pilot, remove `ai_upstream_egress` from the `bifrost` service in `docker-compose.yml` and attach your local `vllm-local` container to `ai_gateway_internal`.

Also restrict egress at the infrastructure boundary and verify outbound traffic for each service. A private gateway bridge alone does not isolate every service.
