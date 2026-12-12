# MCP OAuth connectors

The personal Host exposes `/connectors` with feature `oauth_connectors` from
contract 246. Organization accounts use `/v1/connectors` on the organization
server. A personal Host represents one owner shared by that owner's devices.
New devices paired through an agent retain their other Pod capabilities
but cannot use connectors, authorize writes or grant that authority to
another device. Use owner-issued pairing for connector access.
An enrolled Host uses the organization's service and the identity in its
verified policy bundle. It never falls back to the local owner while waiting
for a bundle. A shared group or default Host cannot stand in for one member.
Use each member's own Org sign-in for those assignments. A signed agent can
pass `--org` to require an organization and never receives its Host's bearer.
The Org rechecks membership, domain and tool denials, registered MCP tool
restrictions and mandatory approvals at execution. Changes invalidate older
approvals, even when the connector's own policy is unchanged.

## Configure and connect

Use the installed `pod-connectors` or invoke `server-rs/tools/pod-connectors`
with Python 3.11 or newer. An agent uses its current Host and signed turn.
Outside a turn, use the administrator's `CLARP_HOST_ADDR` and
`CLARP_HOST_TOKEN` environment. For an organization, provide `POD_ORG_URL`
and `POD_ORG_TOKEN` to the CLI process and add `--org`. An organization
administrator configures the catalog with a signed-in device. Each member
authorizes the resource independently.

Example `catalog.toml` for a public client. Omit `client_id` for dynamic
registration. Only list tools that you know cannot mutate data under
`read_only_tools`.

```toml
[[connectors]]
id = "notes"
name = "Notes"
url = "https://notes.example.org/mcp"
client_id = "pod-native"
scopes = ["read", "write"]
read_only_tools = ["search"]
require_approval_for_writes = true
```

```sh
pod-connectors apply catalog.toml --json
pod-connectors connect notes --listen --json
pod-connectors status notes --json
pod-connectors tools notes --json
pod-connectors call notes search --arguments '{"query":"release"}' --json
pod-connectors audit notes --json
pod-connectors disconnect notes --json
```

The listener prints the private consent URL and waits on
`http://127.0.0.1:<port>/connector-callback`. Run it on the browser's
machine. Without `--listen` the command prints the URL and exits. The
default redirect is `pod://connector-callback`. Pass the returned URL as a
JSON object with a `url` field on stdin to `pod-connectors callback notes --json`
in the same CLI home. The callback is bound to one account and one
connector. Its state is consumed before exchange and expires after ten
minutes. A newer attempt for that connector and user replaces it. Keep authorization URLs, codes and callback data out of transcripts.
Desktop opens the system browser with a loopback listener. iOS Settings
and Organization use a system authentication session with the Pod redirect.
Register the redirect types you intend to use on a static public client.

Use `apply --prune` only for an authoritative catalog. Unlisted entries and
their grants will be removed. Without that flag, other entries stay.
An update to the URL, client ID or scopes disconnects existing accounts.
An unchanged catalog preserves logins. An agent can provision entries,
enable approvals and narrow the list of trusted reads. On a connected personal
account, only an administrator or a full device outside an agent turn may
disable approvals or add a trusted read. The policy command changes just the
write policy. Removing a connector deletes all its grants. Disconnecting
only affects the caller.

## REST and tool execution

All requests use normal authenticated Pod headers and JSON. These suffixes
apply to either base above.

- `GET` at the base returns `connectors` and `can_manage`. `GET /{id}` adds
  account state to public configuration, including granted scopes, Unix
  expiry seconds when supplied and names from the last tool discovery.
- `PUT /{id}` takes one complete configuration. `POST /apply` takes
  `{"connectors":[...],"prune":false}`. `DELETE /{id}` removes an entry.
- `POST /{id}/connect` takes `redirect_uri` and returns `authorization_url`,
  `state` and `redirect_uri`. `POST /{id}/callback` takes `code`, `state`
  and the exact `iss` when present. `POST /{id}/cancel` takes `state` and
  cancels only the matching pending request. `POST /{id}/disconnect` takes `{}`.
- `POST /{id}/policy` takes `require_approval_for_writes` as a boolean.
  `GET /{id}/audit` returns the caller's last 500 events, newest first.
- `POST /{id}/tools` discovers live tools. `POST /{id}/call` takes `name`,
  `arguments`, `session` and an optional `approval_id`. The Host derives
  the originating session from a signed turn when present.

All CLI backends can use the same commands. A client with MCP stdio support
can run `pod-connectors mcp notes` with its Pod environment. The broker handles
Streamable HTTP and credential rotation. Tool definitions and results are
untrusted remote content.

By default, unclassified tools require approval. A server annotation alone
cannot waive it. An explicitly catalogued read also needs approval when its
annotations contradict the catalog. For a guarded call, the first response
contains `status: approval_required` and an approval ID. The personal Host
uses a native decision in the calling session. Supply `--session` outside
a turn for a personal write. Organization requests appear in the existing
`/v1/approvals` queue for administrators. After approval, repeat the exact
call with `--approval-id`. The stdio equivalent is `_meta["pod/approval_id"]`.
For a CLI-only review, the operator runs `pod-connectors approvals notes --json`
outside an agent turn. This uses `GET /{id}/approvals`. Read the requester, tool
and complete arguments before using `pod-connectors approve notes APPROVAL_ID`
or `pod-connectors deny notes APPROVAL_ID`. The same commands accept `--org`
for a signed-in organization administrator. They resolve the existing native
decision. Resolution alone never sends the MCP request.

The grant covers one call for the same account, login, catalog revision,
session, tool and arguments, for at most 15 minutes. A lost reply requires
checking the remote outcome before any new attempt.

## Operations and verification

The broker discovers protected-resource metadata and authorization server
metadata, validates the advertised issuer and S256 support, and sends the
resource indicator on authorization, exchange and refresh. It supports public
clients with no client secret. Keep the server's mode-0600 `connector.key`
protected separately from database exports. AES-256-GCM binds records to the
account, connector and record type. The personal database is
`connectors.sqlite`. Organization records share `org.db` so disabling a
member can delete pending logins, grants and approvals in the same transaction.
The Host backup captures the encrypted database and its pending revocations.
Keep the matching `connector.key` in a separate protected backup. Before an
offline restore it must already be in the destination data directory with
private permissions. A missing or mismatched key stops the restore before
moving any live database. It also prevents reopening an existing grant store.
An older backup without a connector store moves any current connector database
to the pre-restore directory, keeping those credentials out of the restored fleet.

Disconnect and offboarding queue encrypted revocation work atomically with
local denial. Upstream revocation uses the advertised endpoint and may
finish later. Temporary failures remain queued for retry. If an issuer
has no revocation endpoint, the audit records `revocation_unavailable`.
That issuer controls when its outstanding tokens stop working.

The `oauth_loopback` integration targets in `clarp-host` and `org-server`
exercise a disposable HTTP resource and authorization server in
`tests/oauth_provider.py`. Build the matching shim first. The Host harness
uses a private data directory, synthetic credentials, a direct launcher,
and explicit test-only loopback access. Backend probes replace the model
programs and exercise the signed launch environment without paid inference.
The Org harness starts the production router on a temporary database. The additional
`managed_connector_loopback` test in Org requires the corresponding debug Host
and shim from the same checkout. It uses two enrolled Hosts and two signed
agent launches. None of the tests contacts a live deployment.
