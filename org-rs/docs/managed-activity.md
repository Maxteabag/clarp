# Keeping an assigned Host awake

Enable reporting on an individually assigned managed Host with
`POD_HOST_MODE=managed`, its Org HTTPS base URL (`--org` or `POD_ORG_URL`)
and the scoped Org bearer in `POD_ORG_TOKEN`. The Host also accepts
`CLARP_ORG_TOKEN` and, in managed mode, `POD_ORG_HOST_TOKEN` as fallbacks.
A personal Host joined to an Org sends no activity reports by default.

The two credentials serve different directions.

- The Host reports to the Org with the same revocable `kind=host` token
  it uses for policy. Its user and Host IDs must both match the active
  assignment. An app access token cannot enroll a Host.
- The Org calls the Host with the separate owner credential sealed in
  `managed_hosts.host_token_enc`. For a proxied deployment, provision that
  unique credential in `CLARP_HOST_TOKEN_ALIASES` alongside a distinct,
  local-only `CLARP_HOST_TOKEN`. A change of origin requires a fresh
  credential. The Org validates and pins the registered HTTPS origin and
  follows no redirects. Loopback transport is for isolated test fixtures.

## Activity and wake

`GET /host/activity` requires a Host administrator bearer in the header.
The response contains only aggregate work counts, for example

```json
{"active_turns":0,"active_jobs":1,"keep_awake":true}
```

A live turn or a queued or running background job keeps the Host awake.
This includes jobs that outlive a turn or survive a Host restart. Provider
and helper mirrors do not count twice. Finished jobs, client presence,
paused queues and future schedules do not count.

A managed Host samples local work every two seconds and sends the same
JSON to `POST /v1/me/host/activity` on startup, on a busy/idle change and
about every two minutes while busy. A successful report returns 204.
Transient failures have three retries with delays of 2, 8 and 30 seconds.
A 401 or 403 stops the reporter. Idle reports remove the lease.

The Org process reopens persisted active leases on startup. It probes
each due Host every 90 seconds. Reports never postpone a due probe.
A newer report supersedes any pending probe result, including idle.
Leases expire after 270 seconds without confirmation. Transient probe
errors get two retries after 30 and 60 seconds. Invalid responses and
authorization failures end the lease. Revoking the bound token, disabling
the assignment or suspending its user removes the lease.

To wake one Host explicitly, send an authenticated
`POST /v1/managed-hosts/{id}/wake` with no body. Use the assigned member's
device session or an authorized Org administrator session, including for
a scheduler. Only an Org owner can administer another owner's assignment.
The Org performs one activity read at the registered address and returns
its JSON, or 502 if the Host cannot confirm activity. A manual wake
does not enroll an idle Host. The manager never polls the directory to
discover work.

## Link a manually registered personal Host

The automatic provisioner receives an organization credential for the assigned
member, separate from the Host's own owner bearer. A pre-existing Host needs
the same binding before the service can identify and wake it.

After an administrator registers a dedicated Host with its own HTTPS origin
and owner credential, the assigned member signs in on a device and sends
`POST /v1/me/host/credential` with `{"host_id":"the-assigned-id"}`. A 201
response returns `host_id`, the one-time `org_token` and `expires_at` in Unix
milliseconds. Put the token in this Host's private secret store. Never log
the response or use it as the mobile-to-Host bearer. A second request returns
409 unless the member includes `"rotate":true`. Rotation ends the old
credential and its activity lease immediately. Update the deployment and
verify a fresh report after rotation.

Only the assigned member may enroll. Shared, disabled, automatic and guest
assignments cannot use this endpoint. An independently enrolled personal
device token has a different Host ID and cannot keep this assignment awake.
