# Pod control CLI

Use `scripts/pod-ctl` with Python 3.10 or newer. Set `POD_ORG_URL` to the
HTTPS origin and supply a signed-in device token in `POD_ORG_TOKEN`. The
client never follows redirects. Keep bearer tokens, the manifest and any
invitation files out of source control. JSON is the default on stdout.
A nonzero status means the requested operation was not verified.

## Team collaboration

With the matching `pod-org-host` on PATH, `scripts/pod-ctl skill-draft`
and `scripts/pod-ctl front-desk` run the same [sharing commands](team-sharing.md)
and local validation as the compiled client. JSON is the default. Use
`skill-draft redact --file SKILL.md` for an offline preview. No draft enters
an approval queue until a signed-in user supplies `--consent`.

## Preview and apply

```sh
scripts/pod-ctl apply -f desired.json --dry-run --json
scripts/pod-ctl apply -f desired.json --invite-dir "$private_dir" --json
```

Use a private directory (mode 0700) for newly issued invitations. Each
single-use join response is written once to a 0600 file named by invite ID.
Only the ID appears in the receipt. Lost responses cannot recover a code.
Review the pending invitation and revoke it explicitly before reissuing.

An example for a test organization follows. Substitute the actual user ID,
routing origin and deployment binding before applying.

```json
{
  "schema": "pod.apply/1",
  "groups": [{"slug": "pilot", "name": "Pilot", "data_classification": "internal"}],
  "members": [{"id": "usr_00000000000000000000000000000000", "active": true}],
  "invites": [{"email": "pilot@example.org", "display_name": "Pilot member", "groups": ["pilot"]}],
  "tiers": {
    "managed_mode": true, "allow_raw_models": false,
    "gateway_url": "https://org.example.org",
    "profiles": [{"id": "europe", "label": "Europe", "default": true, "upstream_model": "model-eu"}]
  },
  "budgets": [{"group_slug": "pilot", "monthly_usd": 25.50, "enforcement": "hard"}],
  "skills": [{"scope": "org", "name": "pilot-guide", "version": "1", "content": "# Pilot guide"}],
  "mcps": [{"id": "directory", "scope": "org", "name": "Directory", "auth_mode": "obo_entra",
            "url": "https://directory.example.org/mcp", "allowed_tools": ["lookup"]}]
}
```

Preview performs reads and local validation. Write-time authorization and
resource validation still apply. Bind the plan to the returned `org_id`,
`revision` and/or quoted `etag` by copying them to the top level. A stale
binding requires a new preview. The CLI reads the administrator-only
`GET /v1/groups` generation before and after planning. Its ETag covers the
configuration generation across the resources above, separately from the
signed bundle revision. Each mutation checks `If-Match` inside the SQLite
writer transaction. A failed precondition returns HTTP 412. Older
unconditional API clients continue to work.

Apply processes the resource kinds above in order. It skips matching rows,
verifies each write by GET, then checks all requested resources again.
The plan spans multiple transactions. If it stops, inspect the operation
indices and preview the file again. An omitted resource remains unchanged.
Groups are create-only and a conflicting definition stops the plan. Members
support role and active changes. Setting active false offboards the member
and revokes access. A matching accepted invitation satisfies a retry.
Routing replaces the whole Org policy. Skills upsert by scope, name and
version. MCP definitions replace public HTTP configuration by ID. Private
headers, commands and arguments require separate review. Use explicit
policies and tool lists. An Org readback does not establish delivery to
each device.

## Evidence and value

```sh
scripts/pod-ctl compliance-snapshot --json
scripts/pod-ctl feedback-events --json
scripts/pod-ctl value-feedback --event-id "$event_id" --minutes-saved 45 --json
scripts/pod-ctl roi --json
```

Owners and Org administrators can read `GET /v1/compliance/snapshot`. One
database snapshot supplies user IDs, active flags, most recent audited
active-to-disabled times, remaining unrevoked device and token counts,
pending Host stops, configured routing scopes and current monthly caps.
An absent timestamp means no matching audit event was found. Token and
device revocation happen in the offboarding transaction. Host retirement
can finish later. Region labels describe configuration only. Verify
provider deployment and egress independently.

The signing key ID is SHA-256 of the decoded Ed25519 public key published
in discovery. Check the audit head against independently retained heads
and `GET /v1/audit/verify`. The exposure check searches specified public
configuration fields for current HTTP and live gateway bearer values.
Missing credentials leave verification false. This check cannot establish
absence from arbitrary logs, external tools, old credentials or client
devices. These observations support ISO 27001 and EU AI Act evidence
collection. They do not certify compliance.

Signed-in members can retrieve their latest 50 events with
`GET /v1/usage/value-feedback` and submit an optional estimate with
`POST /v1/usage/value-feedback` using `event_id` and integer
`minutes_saved` (0–1440). Identical retries are accepted. Replacing an
estimate returns 409. `GET /v1/usage/roi` aggregates all recorded spend
through the response time for owners and administrators. Each service
includes event and estimate counts, exact ledger USD and NOK amounts,
total reported minutes and approximate hours. Unrated events still
contribute their cost. Time savings are self-reported.

## Desktop preferences

Place the matching `pod-settings` binary from the desktop `clarp-core`
package on PATH. These commands work offline. Use the actual settings file
for the selected desktop installation.

```sh
scripts/pod-ctl settings-schema --json
scripts/pod-ctl settings-export --settings "$settings" --json > preferences.json
scripts/pod-ctl settings-import --settings "$settings" -f preferences.json --dry-run --json
scripts/pod-ctl settings-import --settings "$settings" -f preferences.json --json
```

Export uses the desktop preference registry. Import requires
`clarpSettingsVersion: 1`, validates in memory, preserves local-only state,
and checks for changes before atomic replacement and disk readback. Avoid
simultaneous desktop edits. This receipt covers the file, not a running
window. Run `org-rs/tests/test_pod_ctl.py` on the build VM with the Org
and desktop debug binaries present for the loopback TLS integration tests.
