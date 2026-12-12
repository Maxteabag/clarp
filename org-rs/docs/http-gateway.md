# Organization speech and chat gateway

An enrolled Host sends each request to the **organization origin** with one
`Authorization: Bearer <organization Host token>` header. The base URL has no
`/v1` suffix. Keep this credential scoped to the individual user and this
origin. Never send an organization token to the model service. The Host token
returned by `POST /v1/auth/device/poll` after member approval is one such
credential. A private Host's own client login may be a different credential.

The three POSTs also accept a current organization device access token.
Guest, runner, refresh, revoked, expired, disabled and unbound credentials
are ineligible. The gateway uses the token's current internal user, device
or Host binding and group memberships. It ignores forwarded identity,
session, pricing and profile headers. Omit query strings and browser Origin.
Use TLS at the organization edge. Disable body, header, frame and protocol
trace logging on both hops, including intermediaries.

[Live WebSocket sessions](live-proxy.md) have their own protocol and settings.

## Configure the private adapters

Set `POD_ORG_GATEWAY` on the organization process to a JSON string at startup.
Any omitted service is unavailable. Absent or malformed configuration enables
no HTTP adapter. The following rates, endpoints and identifiers are synthetic.
Replace them with approved values for every enabled service.

```json
{
  "stt": {
    "base_url": "https://listen.example.invalid",
    "token_file": "/run/credentials/listen",
    "usd": 6000,
    "nok": 60000
  },
  "tts": {
    "base_url": "https://speak.example.invalid",
    "token_file": "/run/credentials/speak",
    "model": "pilot-voice",
    "usd": 15000000,
    "nok": 150000000
  },
  "llm": [
    {
      "profile": "europe",
      "model": "model-eu",
      "base_url": "https://chat.example.invalid",
      "token_file": "/run/credentials/chat",
      "usd": {"input": 2000000, "output": 4000000, "cached": 500000},
      "nok": {"input": 20000000, "output": 40000000, "cached": 5000000}
    },
    {
      "profile": "local",
      "model": "model-local",
      "local_only": true,
      "base_url": "https://private.example.invalid",
      "private_ip": "10.10.0.8",
      "token_file": "/run/credentials/local-chat",
      "usd": {"input": 1000000, "output": 2000000, "cached": 0},
      "nok": {"input": 10000000, "output": 20000000, "cached": 0}
    }
  ]
}
```

- Each `base_url` is a trusted HTTPS origin without credentials, path, query
  or fragment. Each POST uses the same fixed path on both hops. There is no
  redirect, ambient proxy, client-chosen target or provider fallback. For
  public DNS, all answers must pass organization outbound address checks and
  the HTTP client is pinned to the validated addresses for that request.
- To reach a private service, specify a DNS name with a valid TLS certificate
  and pin `private_ip` to one reviewed RFC 1918, RFC 6598
  (100.64.0.0/10), or IPv6 unique-local address.
  The name must pass the usual outbound URL checks. DNS is overridden for
  this client only. Production `local_only` adapters require this pin. The
  operator must also enforce local processing and prevent onward cloud
  egress at that adapter. A private IP alone cannot establish data residency.
- Only in an isolated test with synthetic credentials, set the top-level
  `"mock_loopback": true` and use literal HTTP loopback origins such as
  `http://127.0.0.1:9000` for **all** adapters. Omit `private_ip` in this
  mode. Never use the mock setting with production data.
- `token_file` is an absolute path to a regular file in an operator-controlled
  directory. Use mode 0400 or 0600 on Unix, no symlink, up to 8192 bytes of
  bearer token with optional trailing newline. Use a dedicated secret for
  each trust boundary. Rotate by atomic replacement. Every call rereads
  its file. A value found in the organization token store is refused. The
  gateway builds a fresh upstream Bearer header and omits all inbound
  authorization, cookies, pricing and forwarded identity headers.
- The provider must implement the following successful response contract.
  Translate native provider formats on the private adapter. Restrict it to
  the configured deployment, voices and tariff. Do not accept caller-specified
  providers, alternate credentials, remote asset fetches or extra billable
  modalities. Report final billable units from the actual service. Do not
  return secrets or protocol diagnostics in generated content.

## Profiles and policy

An administrator can set `PUT /v1/routing/org` with a body such as

```json
{
  "managed_mode": true,
  "gateway_url": "https://org.example.invalid",
  "allow_raw_models": false,
  "dlp_fallback_profile": "local",
  "profiles": [
    {"id": "local", "label": "Local", "local_only": true, "upstream_model": "model-local"},
    {"id": "europe", "label": "Europe", "default": true, "supports_effort": true, "upstream_model": "model-eu"}
  ]
}
```

The Host selects a profile after applying its session policy and DLP rules.
Use the effective signed profiles from `GET /v1/bundle`. The organization
checks the request's exact `model` profile ID against current effective
organization and group profiles and the operator's unique `llm` bindings.
`local_only` must agree on both sides and any policy `upstream_model` must
match the pinned adapter model. A group cannot select an arbitrary provider.
Even members allowed to use personal services must choose a listed profile
on these routes. The routing policy URL never defines the upstream.

Absent `supports_effort` means false. False is omitted from serialized
profiles to preserve signed forms. A profile that advertises true accepts
`reasoning_effort` of `low`, `medium` or `high`. The Host chooses the default.

Organization or group `require_local_stt` disables both remote speech calls.
`confidential_local` also blocks remote chat. Only an explicitly configured
local profile can serve chat under that classification. The Host must also
honor individual session speech restrictions before submitting any audio or
text. Neither speech request carries a client-selected chat profile.

## Wire protocol

All successful upstream replies are HTTP 200 with exactly one Content-Type.
Use identity encoding, no Content-Encoding. Send JSON as `application/json`.
Bounded JSON bodies are at most 8 MiB, audio at most 32 MiB and one SSE
event at most 4 MiB. Upstream requests have a 120 second deadline.
The gateway constructs its own no-store responses and strips provider headers.

### POST /v1/audio/transcriptions

Send a nonempty **raw clip** with its real audio MIME type, for example
`audio/wav`, `audio/mp4`, `audio/x-m4a`, `audio/mpeg` or `audio/ogg`. The
adapter receives the original bytes and validated audio Content-Type.
It must return JSON such as

```json
{"text":"test","usage":{"duration_ms":1500}}
```

The gateway returns `{"text":"test"}`. The positive integer duration is
the service's billable milliseconds, including any provider billing quantum.
No byte-count, transcript-length or wall-clock estimate is used.

### POST /v1/audio/speech

Send JSON such as

```json
{"input":"hello","voice":"pilot","model":"pilot-voice","language":"en","response_format":"mp3"}
```

Language is optional. The operator's configured model replaces the caller's
model on the provider hop. The adapter must return nonempty raw MP3 bytes
as `audio/mpeg` with one `X-Pod-Billable-Characters: 5` header, a positive
decimal integer. The count is final when headers are sent. Report the
service's exact billable characters including normalization or exclusions.
The client receives MP3 bytes without the billing header.

### POST /v1/chat/completions

Send a text or function-call completion, for example

```json
{"model":"europe","messages":[{"role":"user","content":"hello"}],"stream":true,"stream_options":{"include_usage":true},"reasoning_effort":"medium"}
```

The adapter receives the pinned model. For streaming the gateway always sets
`stream_options.include_usage` to true. Text messages, text parts and function
tools are supported. Optional generation fields are `tool_choice`,
`parallel_tool_calls`, `max_tokens`, `max_completion_tokens`, `temperature`,
`top_p`, `response_format` and `stop`. Do not send caller pricing or identity.

A nonstreaming call, or a streaming call with JSON fallback, returns one
JSON object with choices and authoritative top-level usage, for example

```json
{"choices":[{"message":{"role":"assistant","content":"Hello"}}],"usage":{"prompt_tokens":10,"completion_tokens":4,"prompt_tokens_details":{"cached_tokens":2},"total_tokens":14}}
```

Otherwise send `text/event-stream` with blank-line-delimited JSON events.
Send one final report before the sentinel. For example

```text
data: {"choices":[{"delta":{"content":"Hello"}}],"usage":null}

data: {"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":4,"prompt_tokens_details":{"cached_tokens":2}}}

data: [DONE]

```

Report all three integer counters, including explicit zero for no cache.
Prompt tokens include cache hits. Completion tokens include all billable
output tokens. If present, total_tokens must equal prompt plus completion.
Normal chunks omit usage or send null. A repeated identical final counter
report without choices is ignored. Conflicting totals or additional content
after the final report terminate the stream. The client receives individual
JSON events, including function calls, with the selected profile ID in
`model`. Disable proxy buffering. Treat a stream ending without `[DONE]` as
incomplete. Content already streamed can precede a later accounting failure.

## Pricing and settlement

Supply independent nonnegative integer rates in **millionths of USD and
NOK** per stated quantity. Only an explicit cached rate may be zero. There
is no currency conversion or price lookup. For each currency separately,
use checked integer arithmetic and round up once to the next whole millionth
for the call. With the synthetic inputs above

- `stt` records 1500 input milliseconds. Multiply duration by the per-minute
  rate and divide by 60000. This gives 150 USD and 1500 NOK millionths.
- `tts` records 5 input characters. Multiply count by the per-million
  character rate and divide by 1000000. This gives 75 USD and 750 NOK millionths.
- `llm` records 10 input tokens, 4 output tokens and 2 cached tokens.
  Sum 8 times the input rate, 4 times the output rate and 2 times the cached
  rate, then divide by 1000000. This gives 33 USD and 330 NOK millionths.

Inspect `GET /v1/usage/summary?window=30d` with the member credential.
An administrator can set a zero hard cap through `PUT /v1/usage/budgets`
with `{"user_id":"usr_example","monthly_usd":0,"enforcement":"hard"}`.
See [organization usage](usage.md) for membership aggregation and visibility.

The gateway rechecks eligibility and hard budgets before dispatch and
rechecks access before returning results. Each actual upstream call gets
one server-generated ledger ID. Neither client-supplied IDs nor provider
completion IDs affect settlement. The ledger records units and costs. The
audit records the attributed user, service and costs. Neither contains
prompts, transcripts or audio. Do **not**
submit a second usage event for a gateway call.

Before dispatch, each call [reserves the remaining hard balance](usage.md#provider-reservations-and-settlement)
for the user and all current groups. Competing calls receive 429. A single
bill can exceed the remaining balance. Charges still commit after deactivation. After provider dispatch the server continues reading a final
bill if the caller disconnects. Slow consumers can lose stream delivery
while metering continues. A new POST is a new billable call. Reconcile
uncertain results before retrying.

Bad credentials return 401, policy denials 403, invalid requests 4xx and
disabled configuration or ledger failure 503. Invalid provider responses
return 502 or break an already started stream. No estimate substitutes for
missing, malformed or overflowing usage. A server crash, lost upstream
report, failed ledger write or timeout may leave a charge to reconcile
against provider billing. Synthetic loopback checks establish protocol and
ledger behavior only. Verify adapter rates, billing, TLS, locality and
retention with the operator before enabling a deployment.

## Check a spoken conversation offline

Use a disposable Linux builder with a local Docker daemon. Build the Host,
shim and Org integration test from one checkout for the same architecture.
With the remote build wrapper, run these commands from the repository root.

```sh
buildbox-cargo server-rs build --locked -p clarp-host -p clarp-shim --bin clarp-host --bin clarp-shim
buildbox-cargo org-rs test --locked -p org-server --test managed_voice --no-run
```

On the builder, set `ORG_TEST` to the exact executable printed by the
second command and `HOST` to the matching `server-rs/target/debug/clarp-host`.
Keep `clarp-shim` beside it. From the repository root on that machine run

```sh
set -eu
image="pod-voice-check:$(date +%s)-$$"
docker build --tag "$image" - < org-rs/tests/managed-voice.Dockerfile
trap 'docker image rm "$image"' EXIT
org-rs/tests/run-managed-voice "$ORG_TEST" "$HOST" "$image"
```

The image build fetches public packages. The [runner](../tests/run-managed-voice)
starts with no external network, account files or provider keys. The test
invites two members and checks the provisioner request for the speaker. It
launches the matching Host with its own Org grant, pairs a simulated phone
and sends Norwegian speech through transcription, the Europe tier and
synthesis. The phone
locates the completed message, downloads its MP3 and decodes it with FFmpeg.
The test compares the owner's and speaker's summaries with the three SQLite
charges. The second member must see an empty summary. A cached retry must
avoid a second transcription. With the group cap set to zero, Org must
receive a new request with the same Host grant and reject it with 429.

The provisioner and upstream APIs are local fixtures. eSpeak NG produces
the WAV and spoken reply. The adapters require the expected recording,
model and answer before returning synthetic usage. The mock synthesis
service reports a minimum of 24 billable characters for a 20-character
reply. This makes the test sensitive to estimating cost from the text.
It checks authentication, delivery, decoding and metering. The Host and
Org share one isolated test container. This exercise does not measure
model quality, verify deployment isolation or drive a client loudspeaker.
