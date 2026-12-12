# Managed speech on the Rust Host

A Host advertising `audio_central` accepts a computer claim from an owner or
full device using a bearer token. The Host sends speech to the pinned Worker
only when explicitly selected or when the owner requests a managed preview.
The Worker holds the provider credentials. Personal speech keys and voice
assignments remain separate.

## Operator settings

Set these environment variables for the Host process at startup.

- `CLARP_AUDIO_CENTRAL_URL` pins one canonical HTTPS origin, including a
  nonstandard port if needed. Use the same origin as the subscribing app.
  Paths, query strings, user information and redirects are refused. With no
  pin, a phone cannot supply a destination.
- `CLARP_AUDIO_CENTRAL_PROVIDER` selects `deepgram` (default), `google`,
  `azure` or `cartesia`.
- `CLARP_AUDIO_CENTRAL_MODEL` selects a Deepgram `flux-*` voice (default
  `flux-haley-en`), Google `nb-NO-Chirp3-HD-Aoede`, Azure
  `nb-NO-PernilleNeural` or the explicit Cartesia voice ID configured on
  the Worker. Cartesia requires an ID. The other providers default to the
  indicated voice.
- `CLARP_AUDIO_CENTRAL_LANGUAGE` is a BCP 47 language tag with optional
  script and region. Match the voice and Worker configuration. The default
  locale follows the model. Google supports the `-Chirp3-HD-Aoede` suffix
  for `nb-NO`, `en-US`, `en-GB`, `sv-SE`, `da-DK`, `fr-FR`, `de-DE`, `es-ES`,
  `hi-IN` and `cmn-CN`. Azure also offers `nb-NO-FinnNeural`,
  `nb-NO-IselinNeural` and `en-US-AvaMultilingualNeural` for English,
  Norwegian, Swedish or Danish. Do not configure `en-US-Ava:DragonHDLatestNeural`
  unless the Norway East subscription and regional inventory both support HD.
  The Worker checks regional availability before any HD synthesis.
- Each request accepts up to 4,000 Unicode code points. Google also
  limits UTF-8 input to 5,000 bytes. No automatic retry or billable split.
  The catalog marks these voices as AI-generated. Disclose this to listeners.

For isolated tests only, replace the HTTPS setting with
`CLARP_AUDIO_CENTRAL_TEST_URL` set to an HTTP loopback IP origin. Setting
both is invalid. Provider availability and regional entitlements must be
verified on the intended deployment separately.

## Connection and selection

1. Use `server_id` from `GET /server-info` when requesting a claim code.
   Send `claim_code` and `central_url` to `POST /audio-central/claim`.
   A successful claim returns `connected`, `computer_id`, `account_id` and
   `restart_scheduled: false`. The Host atomically replaces its private
   `audio-central.json` in its data directory. Protect it like a password.
2. Read `GET /audio-central/status`. It reports `configured` for the local
   connection and `selected` for the primary speech setting. A usage probe
   can return an `error` without losing the link on transient failure.
   A rejected computer credential clears the link.
3. To use the subscription for speech, send
   `{"provider":"audio-central","fallback":"none"}` to `POST /tts/providers`.
   The equivalent owner file selection is `[tts]` with
   `provider = "audio-central"`. App selections take precedence. Existing
   agent provider overrides and restrictions on cloud speech still apply.
4. A managed preview may consume quota. Read the model and preview URL from
   `GET /voice-catalog`. For a text preview send the model as `voice_id` and
   the words as `text` to `POST /preview`, then fetch the returned `url`.
   Identical text previews for the same session and voice use the same
   Worker idempotency key. A Worker that already accepted a request may
   return a conflict instead of replaying audio. The Host never resubmits
   a failed charge with a fresh key or tries another billing path.
5. Send `{}` to `POST /audio-central/disconnect` to revoke the computer.
   If the Worker cannot confirm revocation, speech stops and a pending
   record remains across restarts. Repeat disconnect before reconnecting.
   Disconnect before changing account or origin. Disconnect leaves the
   selected engine in place until an owner chooses a different one.
