# Grant raw model selection to named developers

Start with managed routing enabled and raw models off in the organization policy. The exception is tied to both a user and an existing group membership. It grants no subscription, login or provider key.

An organization owner using a device session can read or replace the allowlist with `GET` and `PUT /v1/groups/{slug}/raw-models`. To approve two active internal members, send the complete set of their user IDs.

```json
{"allow_raw_models":true,"user_ids":["usr_one","usr_two"]}
```

The response contains the group slug, the stored selection, the sorted list of IDs and the policy revision. An unchanged replacement leaves the revision alone. Every actual replacement and its audit entry commit together. To revoke the exception send `{"allow_raw_models":false,"user_ids":[]}`.

A group administrator cannot widen organization policy. A user added to the group later gets no automatic grant. Removing membership, disabling the account or making it a guest removes the grant. Rejoining requires new approval. A runner cannot inherit the exception from a list of group names. An explicit denial in any of the user's groups takes precedence.

Verify the effective `routing.allow_raw_models` in the user's signed `GET /v1/bundle` before enabling the optional workspace. A policy stored for a group does not prove that any given Host applied the signed update. Verify the revision again after revocation. Disabling raw selection does not terminate external provider logins or running work.
