# Organization usage and monthly budgets

The [HTTP gateway](http-gateway.md) and [Live proxy](live-proxy.md) settle their own calls using configured rates. Do not submit their charges again. For a separate charge through the events API, the writer supplies authoritative amounts in both currencies and uses one unique, opaque event ID per charge across the organization. Keep personal details, secrets, audio and prompts out of IDs.

## Submit a charge

Send JSON to `POST /v1/usage/events` with one `Authorization: Bearer <token>` header over TLS.

- An enrolled Host uses its current organization Host token. Its active, internal user binding must match `user_id`. Device access tokens, refresh tokens, guests and runner credentials cannot write charges.
- A trusted server-side gateway may meter active internal users. Set `POD_ORG_USAGE_TOKEN` on the organization server and gateway only. Generate a dedicated secret from 32 cryptographically random bytes encoded as hex. At router startup the gateway path stays disabled for absent, short, whitespace-containing or repetitive values. The validation accepts 32–512 printable non-space ASCII characters with at least 12 distinct characters and rejects repeated patterns. The operator is responsible for randomness and separate credentials. Never distribute this secret to devices. It grants no summary or budget access.

Example request with synthetic amounts

```json
{
  "event_id": "meter-019",
  "user_id": "usr_123",
  "group_slug": "research",
  "service": "llm",
  "input_units": 10,
  "output_units": 4,
  "cached_units": 2,
  "cost_usd": 0.03125,
  "cost_nok": 0.325
}
```

- `event_id` is 1–256 UTF-8 bytes without control characters or surrounding whitespace. `service` is `llm`, `live_voice`, `tts` or `stt`. The group may be absent or null. A supplied slug must belong to the user.
- All three counts are nonnegative signed 64-bit integers. Currency amounts are nonnegative JSON numbers exactly representable in millionths. The maximum per amount and monthly USD accumulator is 9,223,372,036,854.775807. Finer fractions, invalid numeric values and overflow fail without a charge.
- The server assigns the receipt time. A new accepted charge returns 201 and a body such as `{"duplicate":false,"exceeded":false,"hard_exhausted":false}`. An identical retry returns 200 with `duplicate:true` and **current** limit flags. It adds no spend or second success audit. A reused accepted ID with changed identity, group, service, units or amounts returns 409 `event_conflict`.
- An insufficient hard budget returns 429 `budget_exceeded` without inserting a charge. Missing or invalid credentials return 401 and insufficient privileges return 403. Invalid payloads return a 4xx response.

## Read usage

`GET /v1/usage/summary?window=30d` accepts whole days from `1d` through `30d` and defaults to `30d`. It includes events strictly after the rolling cutoff through the current instant. Owners and organization administrators see all users. Other internal members see only their own usage. Guests and runners have no summary access.

```json
{"rows":[{"user_id":"usr_123","group_slug":"research","service":"llm","input_units":10,"output_units":4,"cached_units":2,"cost_usd":0.03125,"cost_nok":0.325}]}
```

Each charge contributes once to its original user, optional group and service. Null group remains null. Membership changes do not reassign historical rows.

## Manage budgets

Only an organization owner or administrator can read or update budgets. Use the current account's bearer credential. Responses use `Cache-Control: no-store`. Clients should clear old rows and discard in-flight responses when the account or privileges change.

`PUT /v1/usage/budgets` takes one existing user ID or group slug, a monthly USD amount and `soft` or `hard` enforcement. Example requests

```json
{"user_id":"usr_123","monthly_usd":50,"enforcement":"soft"}
```

```json
{"group_slug":"research","monthly_usd":100,"enforcement":"hard"}
```

The response is 200 with the updated row under `budget`. `GET /v1/usage/budgets` returns every configured row under `budgets`.

```json
{"budgets":[{"user_id":null,"group_slug":"research","monthly_usd":100,"enforcement":"hard","spent_usd":0.03125,"exceeded":false}]}
```

Spend resets at midnight UTC on the first of each calendar month. Changing a cap retains the month's spend, including charges before a cap was configured. Each charge counts once toward the user and once toward **every** group the user belongs to at receipt time, regardless of the reporting slug. These overlapping budget totals must never be summed to calculate organization cost.

A soft cap warns at or above the limit. A hard cap permits a charge that lands exactly on the limit, rejects charges that would cross it and blocks further admissions once exhausted. Zero is an immediate limit. The `exceeded` flag includes equality for both modes. An event reports whether any applicable limit has been reached and whether a hard limit has been reached.

## Provider reservations and settlement

Before an HTTP provider call or Live dial, the server takes an immediate SQLite transaction. It checks current spend and pending calls for the user and every current group, and registers the call before releasing the writer. The provider reports the price after dispatch, so a call holds the full remaining balance of each hard budget. Another call sharing any of those budgets cannot start. This includes different members of a hard-capped group. Soft caps and unrelated users allow parallel work. New direct usage events cannot consume a held hard balance. Identical retries of settled events remain idempotent.

HTTP contention returns 429. Live contention after upgrade closes the socket before provider dial. A hold is not spend. It lasts through the final bill or call failure, including detached streaming work. To recover after a process crash, a hold expires after the request timeout or configured session duration plus one minute. New reservations remove expired rows. All processes sharing the database must run this version.

Admission prevents simultaneous claims on the same hard balance. It cannot guarantee an invoice ceiling for a single call or usage increment without an upstream bound. Already-incurred charges remain payable even when a cap is lowered or memberships change. Reconcile missing reports and interrupted calls against provider billing.

## Voice settlement and persistence

The live router calls `check_live_budget` before admission with the authenticated user ID. Inactive or ineligible users, local-only speech policies and exhausted hard caps block remote voice. The Live relay reserves after receiving setup and before dialing. Each already-incurred increment needs its own stable ID and verified integer microcurrency amounts. `record_live_usage` settles even a crossing increment and returns true when the caller must stop for a hard limit.

On startup, SQLite adds `usage_ledger`, `usage_budgets`, `usage_inflight` and `usage_monthly_spend` to new and existing databases. Each write uses an immediate transaction. The ledger, membership-based totals and audit entry commit together. The audit chain records budget updates as `usage.budget.upsert` and accepted charges and hard denials as `usage.event`.
