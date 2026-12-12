# Organization members and invitations

Use a signed-in owner's or administrator's access token as the bearer for
management requests. Host and runner tokens cannot manage members.

## Invite a new teammate

```http
POST /v1/invites
Content-Type: application/json

{"email":"team@example.test","display_name":"Team","role":"group_admin","groups":["design"]}
```

The 201 body contains `invite_id`, `code` and `join_url`. Treat the code and link
as credentials. The server returns them once. Append the percent-encoded
organization base URL once when sharing, for example
`pod://org-join?org_id=org_example&code=CODE&url=https%3A%2F%2Forg.example.test`.
Clients can also read legacy `clarp://org-join` links. Both use the same exchange.

```http
POST /v1/auth/join
Content-Type: application/json

{"code":"CODE","device_name":"Work tablet"}
```

New accounts receive the requested role and groups. Guests cannot join internal
groups. A fresh device invitation for an existing active account preserves its
role. Only owners can re-enroll administrators. Owners cannot join by invitation.

Refresh with `GET /v1/invites`. Its `invites` array lists `id`, `email`,
`display_name`, `role`, `groups`, `expires_at` (Unix milliseconds) and `status`.
A new invitation for the same address supersedes a pending one.
`DELETE /v1/invites/inv_example` revokes a pending invitation and returns 204.
Accepted invitations remain in history. Reuse returns 409 and expiration
returns 410. The default lifetime is one hour.

## Manage a member

`GET /v1/users` includes disabled accounts, group slugs, `created_at` (Unix
milliseconds) and the assigned Host's ID and name. Resolution uses the direct
assignment, then the first matching sorted group slug, then the organization
default. Unassigned and guest rows have null Host fields. Ordinary members
see only active directory entries with ID, email, display name, role and active
flag. Guests cannot browse the directory.

```http
PATCH /v1/users/usr_example
Content-Type: application/json

{"role":"member","active":false}
```

Supply either field or both. The 200 body contains the updated `user`.
Disabling an account revokes its sessions. Re-enabling requires a fresh login.
Only an owner can manage an owner or grant `org_owner`. Promote another active
owner before disabling or demoting the last one (409).
`org_admin` manages non-owners. Grant `group_admin` scope explicitly through
`POST /v1/groups/design/members` with `{"user_id":"usr_example","is_group_admin":true}`.
Changing to `member` clears group administration. Changing to `external_guest`
removes internal groups and non-guest room memberships.

## Offboard a member

In **Organization → Members**, choose **Offboard** on the active member's
row. Check the name and email before confirming. Disabling access has the
same consequences. Only an owner may manage another owner. At least one
active owner must remain.

Send `POST /v1/users/{id}/offboard` with an empty body or an empty JSON
object. An owner or administrator must authenticate with a signed-in device.
Use the current configuration ETag with `If-Match` to reject a stale command.
A policy conflict returns 412. The last active owner cannot be offboarded
(409). No other property belongs in this command.

`PATCH /v1/users/{id}` with `{"active":false}` and SCIM deactivation use the
same retirement transaction. SCIM does not manage owner accounts. The
[SCIM PATCH](https://www.rfc-editor.org/rfc/rfc7644.html#section-3.5.2)
handler accepts `active` directly, as a pathless attribute, or in a bare or
core User schema path. Use a JSON boolean. The handler also recognizes
[legacy Entra string values](https://learn.microsoft.com/en-us/entra/identity/app-provisioning/application-provisioning-config-problem-scim-compatibility)
such as `"False"`. Send deactivation and reactivation as distinct requests.
An invalid or contradictory state change fails before any update.

### What an acknowledgement means

Org disables the account, revokes devices, access, refresh and Host credentials,
cancels outstanding invitations for or from that member and removes personal
grants, approvals and memberships. It suspends personal Host assignments and
records the result in one transaction. If the audit write fails, the whole
transaction rolls back. Shared Hosts remain available to other users. Past
usage stays in the ledger.

While the account is inactive, a still-unexpired device access token or
Org Host token bound to it receives 403 on `POST /v1/me/host` and
`GET /v1/bundle`, including cached requests. Invalid and expired credentials
receive 401. Re-enabling requires a fresh sign-in. It never restores old
tokens, memberships or suspended assignments.

Open room and chat streams recheck access before delivering queued data.
Live voice also checks access during connection setup and before forwarding
content. Idle subscriptions check about once a second while polled. Bytes
already handed to the transport cannot be recalled. Org still records usage
incurred before a disconnect.

The member API returns the updated `user`, `counts` and `pending_stops`.
The append-only `user_offboarded` audit event preserves the actor, target
and revocation counts. For SCIM, the actor is `scim` and `scim_issuer`
identifies the owner who issued the credential. An offboard retry on an
inactive account records a separate `user_offboard_retry` event.

- `sessions` counts distinct signed-in devices with a usable access or
  refresh token at the time of revocation. `devices` counts all newly
  revoked devices.
- `tokens` counts all newly revoked token rows, including the `host_tokens`
  subset. Do not add the subset to the total.
- `invites` counts newly revoked pending invitations. `hosts` counts
  suspended personal assignments. `pending_hosts` covers pending creations.

A positive `pending_stops` means access has ended but the platform has not
confirmed a shutdown. Desktop and iOS show this in Members after **Offboard**
or **Disable**. With a [stop hook](docs/host-lifecycle.md#stop) configured,
Org retries automatically. Without one, a zero count cannot confirm that
the Host has stopped. Manage credentials outside Org, including independent device
pairings, shared Host credentials and personal CLI subscriptions, separately.
