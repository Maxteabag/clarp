# Personal Host lifecycle

Use a dedicated Host for each member who needs private state. A member can
join a workspace without creating a Host. A signed-in member who chooses
**Managed Host** sends `POST /v1/me/host` with `{}`. Guests and service
credentials cannot submit that request.

The server resolves an existing personal, group or organization assignment
first. Without a match or a provisioner, it returns 404. With a provisioner,
it reserves a unique ID and calls the deployment service. The member receives
the assignment only after the server checks the reply and rechecks the member,
session, permissions and current assignments inside a database transaction.
The UI uses `host_url` and `session_token` for that Host. Never log the reply.

## Configure the deployment service

Only an operator can supply these environment variables to the Org server.

- `HOST_PROVISIONER_URL` takes the full HTTPS create endpoint.
- `HOST_DEPROVISIONER_URL` takes the full HTTPS stop endpoint.
- `HOST_PROVISIONER_TOKEN` holds an independent, high-entropy bearer used only
  between Org and those endpoints. Configure both endpoints for retirement.
- `HOST_PROVISIONER_PRIVATE_IP` optionally binds the service DNS name to a
  fixed RFC 1918, RFC 6598 (100.64.0.0/10), or IPv6 unique-local ingress IP.
  Use a certificate trusted for that name. The address cannot override the
  member's Host URL.
  Without a pin, Org validates public DNS and pins the resulting addresses.

Use trusted TLS, no redirects, no HTTP body or header logging, unique
credentials, a durable single-writer registry and idempotent deployment.
The control plane sends a bearer and JSON. The deployment service must
independently check the calling organization and approved members. Restrict
developer images to the approved employees who also have the signed
[developer grant](developer-routing.md).

### Optional preparation

For environments where each member needs storage, an identity or secret
slots approved in advance, the owner can send
`POST /v1/users/{id}/host-reservation` with `{}` once the account exists.
The result contains only `org_id`, `user_id`, `host_id` and `slug`. Repeat
requests return the same reservation or pending job. No credential is issued
and no cloud request runs. A member with an assignment cannot reserve another.
Disabling the user discards an unused reservation. The member's first Host
request consumes the reservation. Unstaged deployments need no extra step.

### Create

Use the same idempotency key (`org_id`, `host_id`) for every retry. Never
reuse a retired ID, owner secret, storage prefix or home. The slug is the first
20 lowercase hexadecimal characters of SHA-256 over the ASCII Host ID.

```json
{
  "org_id": "org_example",
  "user_id": "usr_example",
  "host_id": "mhs_11111111111111111111111111111111",
  "slug": "7234a6e994693e1afcc2",
  "host_name": "ca-pod-host-7234a6e994693e1afcc2",
  "org_token": "<private Host-to-Org credential>",
  "developer": false
}
```

Install `org_token` as the Host's private `POD_ORG_TOKEN`. The token cannot
authenticate until the assignment is published. Do not wait for sign-in in
the callback. Bind a separate owner alias to the Host. Once the deployment
binding is verified, respond 200 with `host_url` (a dedicated HTTPS origin)
and `host_token` (the owner alias). Keep the response under 64 KiB. Org
seals the alias before storage. The Host uses its distinct Org token for
[policy, wake and activity](managed-activity.md), [chat and
speech](http-gateway.md) and [live voice](live-proxy.md).
A pre-registered personal Host can instead use the
[member credential endpoint](managed-activity.md#link-a-manually-registered-personal-host).

If creation is underway, return 202 without credentials. Org retains the
encrypted reservation, returns 503 with error `host_preparing` and accepts
an identical retry. Desktop and iOS retry that specific outcome within the
same login, using waits of 1, 2, 4 and then 8 seconds for up to two minutes.
Each callback has a 40-second deadline. A lost acknowledgement can be retried
with the same assignment. Review generic 502 errors before retrying.
A competing assignment or a change in authority can retire an in-flight job.

### Stop

[Offboarding](../member-api.md#offboard-a-member) commits revocation before
any network call. The stop request contains only `org_id`, `user_id`,
`host_id` and `slug`. Preserve an irreversible stop record keyed to this ID
so a late create cannot restart it. Return 200 or 204 only after confirming
that the correct Host is no longer serving. A 202 acknowledgement or failed
request leaves the stop pending. Explicit offboarding waits up to five seconds
for immediate confirmation. The Org process retries unfinished stops after
restart, checking for due work every five seconds. Each worker reserves
its attempt for 45 seconds, longer than its 30-second HTTP deadline.
The hook must tolerate duplicates, including an explicit retry during a
background attempt. A shared endpoint must never be stopped for one member.
Monitor pending stops and investigate persistent failures. Without a stop
endpoint, the operator must retire the infrastructure separately.
