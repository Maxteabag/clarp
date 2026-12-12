# Enterprise pilot

The control plane signs each member's policy. The private inference service maps model choices to deployments. Assign a separate Host, workspace and scoped access to each member.

- **Managed** is the standard option. Use the existing `managed-hosts` profile with an approved managed image. Keep provider keys at the inference service.
- **Developer** is optional. A [separate Compose project](developer/README.md) provides six pinned CLIs and a private encrypted home for a named member. It requires an owner-approved exception and the developer's own sign-ins. Building it leaves the managed image and service unchanged.

## Start the control plane

From `org-rs/deploy/enterprise-pilot`, prepare the private deployment files in a protected checkout. Replace the bootstrap token with random bytes, set a distinct virtual key and configure the selected deployments. Keep these files out of version control. Pin approved container images by digest in the deployment environment.

```bash
umask 077
cp .env.example .env
cp bifrost-config.example.json bifrost-config.json
# Set the deployment values before continuing.
docker compose up -d pod-org-server bifrost
curl -fsS http://127.0.0.1:8787/healthz
curl -fsS http://127.0.0.1:8787/.well-known/pod-org.json
```

Terminate HTTPS for the organization and each Host at separate ingress routes. Keep Bifrost ports unpublished. Provide a private TLS route for inference, with access restricted to the approved Hosts and inference path. The Rust Host requires HTTPS for non-loopback addresses. A Docker service name over plain HTTP does not satisfy that requirement.

## Bootstrap the owner

The examples use Bash and jq. Supply the bootstrap secret as `POD_ORG_BOOTSTRAP_TOKEN` in this shell from protected storage. Compose reads its own environment file separately. Keep shell tracing off. Set the owner identity to the intended account.

```bash
set -euo pipefail
ORG_URL=https://org.example.test
OWNER_TOKEN=$(
  printf '%s' "$POD_ORG_BOOTSTRAP_TOKEN" |
    jq -Rs '{bootstrap_token:.,display_name:"Org Owner",email:"owner@example.test",device_name:"bootstrap-cli"}' |
    curl -fsS "$ORG_URL/v1/auth/bootstrap" -H "Content-Type: application/json" --data-binary @- |
    jq -er .access_token
)
unset POD_ORG_BOOTSTRAP_TOKEN

owner_request() {
  curl -fsS -H @<(printf 'Authorization: Bearer %s\n' "$OWNER_TOKEN") "$@"
}
```

## Configure OIDC sign-in

Use your identity provider's discovery document to fill in a private `oidc.json`. The owner configures the issuer, PKCE client and signing key endpoint. Use the real group claim values issued by your provider. For example, some providers send IDs instead of names.

```json
{
  "enabled": true,
  "issuer_url": "https://identity.example.test",
  "client_id": "pilot",
  "jwks_uri": "https://identity.example.test/keys",
  "authorization_endpoint": "https://identity.example.test/authorize",
  "token_endpoint": "https://identity.example.test/token",
  "group_claim": "groups",
  "group_role_map": {
    "pilot-admins": "org_admin",
    "pilot-leads": "group_admin",
    "pilot-members": "member"
  }
}
```

For a confidential client, set `client_secret` only in that protected file. Check the configured issuer against the token issuer, including tenant and realm paths. An OIDC role mapping cannot grant organization ownership or a raw model exception.

```bash
owner_request -X PUT "$ORG_URL/v1/auth/oidc/config" \
  -H 'Content-Type: application/json' --data-binary @oidc.json
curl -fsS "$ORG_URL/.well-known/pod-org.json" | jq -e .oidc_enabled
```

## Centralized usage and speech

The examples below show a private inference service directly. For centralized
per-member budgets, set the signed `gateway_url` and the managed Host's
`[gateway].base_url` to the Org origin, without `/v1`. Use the individual
[Host enrollment](../../docs/host-lifecycle.md) for its credential. Configure
the [HTTP service adapters](../../docs/http-gateway.md) on Org with separate
upstream credentials and approved rates. Match the three profile IDs to the
adapters and enable only provisioned routes. Validate metering and billing
units with the selected upstream before rollout. A direct inference deployment
cannot supply Org's integrated speech or automatic budget enforcement on its own.

## Map Local, Europe and Global

Copy [routing.example.json](routing.example.json) to `routing.json` and edit that private copy. The Host appends `/v1/chat/completions` to `gateway_url`, so give the HTTPS origin without `/v1`. The Host sends the selected profile ID as `model`. Configure the inference service to resolve it. The example uses [Bifrost routing rules](https://docs.getbifrost.ai/providers/routing-rules) under `governance.routing_rules`.

- `local` → **Local** → `vllm-local/qwen3-32b-instruct-eu-local`. Set the local server's actual model name and URL.
- `europe` → **Europe** → `azure/gpt-5-eu`. This is the default. Point the alias at an approved European deployment.
- `global` → **Global** → `azure/gpt-5-global`. Point this alias at a separate deployment approved for global processing.

The names and targets are configurable. Match the IDs and targets in both files. `upstream_model` describes the mapping for administration. Keep deployment names and keys out of client labels. Supply a separate virtual key per Host, restrict it to the mapped models and validate the rules against the gateway version you deploy. The example uses one key for one Host.

Keep the organization managed and set `allow_raw_models` explicitly to false. The example's `dlp_fallback_profile` is `local`. A Global prompt that triggers secret or personal data detection is scrubbed and rerouted there. A deployment that permits it can use `europe` instead. There is no cross-region failover in the sample. Validate each route with synthetic data and verify the destination before using real workloads. Offer effort on a route only if the deployed model accepts it.

```bash
owner_request -X PUT "$ORG_URL/v1/routing/org" \
  -H 'Content-Type: application/json' --data-binary @routing.json
owner_request "$ORG_URL/v1/routing/org" | jq '{managed_mode,allow_raw_models,dlp_fallback_profile,profiles}'
curl -fsS "$ORG_URL/.well-known/pod-org.json" | jq .routing_profiles
```

## Assign a Host

[Invite members](../../member-api.md) or use your identity provider. For a standard Host use `docker compose --profile managed-hosts up -d pod-host-user1`. Give each additional Host separate data and workspace volumes, port, ingress, token and key. The managed template assumes an image that translates its `POD_*` settings into Host configuration. Verify the adapter and TLS endpoints before use. For a bare Rust Host, see the [developer image's runtime configuration](developer/README.md#prepare-one-host).

Register a revocable device credential from the corresponding Host for exactly one user. Supply `MEMBER_ID` from `GET /v1/users` and put only the device token in the protected file named by `DEVICE_TOKEN_FILE`. Keep the Host administrator token and organization bundle token separate.

```bash
jq -n --arg user "$MEMBER_ID" --rawfile token "$DEVICE_TOKEN_FILE" \
  '{user_id:$user,host_name:"Workspace",host_url:"https://workspace.example.test",
    host_token:($token | rtrimstr("\n")),host_mode:"managed"}' |
  owner_request -X POST "$ORG_URL/v1/managed-hosts" \
    -H 'Content-Type: application/json' --data-binary @-
unset OWNER_TOKEN
```

After sign-in, `POST /v1/me/host` resolves a direct assignment first, then a group assignment, then the organization default. Check the returned Host ID without logging `session_token`. The Host verifies the signed member policy. On a normal managed Host confirm that `GET /server-info` reports managed mode and `GET /agent-model-options` offers only the configured profiles. Review the [developer grant and rollback](developer/README.md) separately.

## Local-only operation

Remove the cloud routes, providers and keys, make Local the sole default and keep raw access disabled. Remove the upstream egress network, connect only the local inference service to the private inference network and enforce outbound restrictions on the Hosts. Check sign-in, speech and external tool dependencies separately before calling a deployment offline.
