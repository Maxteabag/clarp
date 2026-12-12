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

Send `POST /v1/users/{id}/offboard` with an empty JSON object. This performs
the same retirement as `PATCH /v1/users/{id}` with `{"active":false}` and
SCIM deactivation. An owner can act on another owner only while a different
active owner remains. Administrators can retire non-owners.

One database transaction disables the account, revokes devices and tokens,
cancels pending invitations for the member or issued by the member, revokes
associated grants and memberships, and suspends personal Host assignments.
The transaction also removes pending [connector](../docs/connectors.md) logins,
approvals and every member grant. `counts.connectors` reports the number of
grants removed. Encrypted provider revocation requests are queued in that same
transaction and sent after commit when the issuer supports revocation.
The append-only `user_offboarded` event records the actor, target and counts.
A failed audit write rolls the transaction back. The account retains its
historical charges. Shared Hosts remain available to their other members.

The response contains the updated `user`, revocation `counts` and
`pending_stops`. A positive count means that Org access has ended while
infrastructure retirement still needs confirmation. See the
[provisioner contract](docs/host-lifecycle.md) for retries. Manage credentials
stored outside Org, including independent device pairings, shared Host
credentials and personal CLI subscriptions, separately. Re-enabling the
account does not restore the old sessions, memberships or suspended Host.
