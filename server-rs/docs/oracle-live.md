# Oracle with centralized Gemini Live

The Host can use a managed Gemini Live socket without a personal Gemini or
OpenAI key. Gemini becomes the default when no voice was chosen. Explicit phone and
owner choices still win. Other voices retain their existing key requirements. A policy that prohibits
cloud speech prevents cloud calls.

## Configuration

For a managed organization, set the following in the Host configuration.
Use an individual, revocable organization Host credential for the signed-in
user. The example values are placeholders.

```toml
[gateway]
enabled = true
managed_mode = true
base_url = "https://org.example.test"
api_key = "<user-bound Host credential>"
```

Pin the canonical origin, without a path or `/v1`. If enrolled with `--org`,
the Host waits for its verified policy and requires the same origin. A signed
routing update cannot move the credential. Changes to gateway credentials or
the pin end existing calls. The new configuration takes effect at Host startup.

For a subscription, follow [Audio Central](audio-central.md) to pin the
Worker and claim the computer. There is no need to select it for TTS. Set
`use_subscription = false` under `[oracle]` to opt out of centralized Live.
This ends an active call. A saved managed choice cannot silently switch to
personal billing. Disconnect or replace a claim through the claim API.

A managed organization takes precedence over a computer claim. Both precede
personal Gemini. The Host uses one bearer at the selected origin on
`GET /v1/live/gemini/ws`. It sends no browser Origin or query. Upgrade,
authorization, quota and setup failures end the attempt. Server disconnects
and go-away events end the call. There is no paid fallback or resumption.
The picker describes local configuration. Only the proxy can authorize an
upgrade and enforce expiry and budget.

## Phone protocol

Use full-device bearer authentication on the Host. Read
`GET /oracle/voice-provider?provider_models=1`. If `available` contains
`gemini`, inspect `gemini.source` for `org` or `audio-central`. Select it with
`POST /oracle/voice-provider` and `{"provider":"gemini"}`. Check
`GET /oracle/status` for `v2.available` and `v2.voice_provider`.

Open `/oracle/v2` without a query. Managed Gemini routes directly to the
primary contact and reports `oracle_v2.routing_mode` with
`operator_model_called: false`. The optional `?delegation_strategy=direct_contact`
selects the same mode. No personal operator model is called.

Both managed links require the Oracle profile. The Host sends only
`{"setup":{"podOracle":{"version":1,"instructions":"…"}}}`. Instructions
include available history and are limited to 32768 UTF-8 bytes. The proxy
owns the model, voice, compression, transcription and tool declaration.
The first reply must contain both `setupComplete` and `podOracleReady: 1`
in one frame. Missing or split acknowledgments end the call. The Host
accepts only `delegate_to_agent` and sends correlated function responses
and Host context. A denial or approval requirement for that tool or
`investigate_with_oracle` makes managed Oracle unavailable. The empty
setup supported by the proxy for generic clients is never an Oracle fallback.

No WebSocket subprotocol is needed. Wait for `session.started`. Send
`{"type":"session.input_text.append","text":"hello"}` or
`{"type":"session.input_audio.append","audio":"<base64>"}`. Phone audio
is mono signed 16-bit little-endian PCM at 24 kHz. The Host filters and
resamples it to 16 kHz for the gateway. End a microphone stream with
`{"type":"session.input_audio.end"}`. Playback in `session.output_audio.delta`
is 24 kHz PCM in `delta`. The Host forwards input and output transcription
deltas when supplied by the proxy. Send `{"type":"session.close"}` to finish.

See `tools/tests/oracle_live_loopback.py` for simulated connections in a
network namespace with loopback only. They do not establish regional
availability, entitlements, invoice accuracy or physical device behavior.
