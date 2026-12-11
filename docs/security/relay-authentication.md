# Relay setup and authentication

Pod owns its relay connector as part of the HTTP service. It starts and stops
with that service, reconnects after network interruptions, and does not require
a separately installed Python program or user service. Relay access can coexist
with Tailscale, LAN, or an existing HTTPS proxy.

## Pair a phone

Use `pod-admin pair create --relay` to display a one-use QR code and Pod
pairing link. The code expires after ten minutes by default. The phone exchanges
it for its own device credential; the Host stores only its hash. Normal app
connections remain automatic. List and revoke devices with `pod-admin pair
list` and `pod-admin pair revoke DEVICE_ID`. Revocation closes that device's
active HTTP/event-stream/WebSocket connections as well as rejecting new requests.

Passkeys, passwords, and recurring MFA prompts are not part of this setup.
Existing device credentials remain valid after the connector migration.

The Pair iPhone screen offers the primary connection and the managed relay when
both are available. It waits for the relay to connect before enabling Generate QR.

![Pairing screen with example relay addresses](relay-pairing.png)

## Configure the connector

The relay operator supplies an HTTPS origin, a Host ID and a connector key.
Follow [the relay operator guide](../../relay/README.md#point-a-host-at-it) to
create the private `relay.json` next to the Host’s `config.toml`. Keep the key
out of command arguments, screenshots and source control.

The Rust Host runs the connector as part of its service. Its installer accepts
`--relay on` and `--relay off`. A service owner can also provide a separate
configuration with `--relay-config`. See the [installer options](../../server-rs/tools/install-host).
These are deployment choices. Pairing an app does not enable the connector.

Use the app’s relay status display or the authenticated `GET /network/relay`
route to check the connection. The Rust binary also provides `clarp-host network
relay status` for an administrator with the service environment. See
[relay diagnostics](../relay-connection-diagnostics.md).

When migrating from an older connector, preserve the Host ID, key and app
pairings, and keep a private backup. Only one connector can serve a particular
Host ID at a time. Coordinate the switch with the service owner.

## Authentication boundaries

- The administrator token is accepted only on direct loopback requests. Requests
  carrying proxy/relay metadata or coming from another browser origin do not
  gain administrator access merely because their socket reaches localhost.
- The managed connector always marks HTTP and WebSocket traffic as remote.
  Tailscale/HTTPS proxy metadata also prevents local-admin authentication.
  Other reverse proxies must preserve forwarding metadata; an unmarked proxy
  that deliberately impersonates a direct local client cannot be distinguished
  by an HTTP server sharing that listener.
- Remote clients authenticate with their paired-device bearer token or cookie.
  URL query credentials are accepted only for direct local bootstrap use.
- Remote networking refuses to start without configured authentication. A
  non-loopback listener without authentication is rejected, not merely warned.
- Failed authentication and failed pairing are limited per client source to
  twenty failures per minute, then return 429 with Retry-After. Valid credentials
  and valid pairing codes still work, so an attacker cannot lock out a paired
  phone just by exhausting that source's failure budget. This is failure
  throttling, not a general HTTP connection/resource rate limit.
- Access logs and request diagnostics redact token, access/refresh token,
  connector key and pairing-code query parameters. Transport errors expose only
  the exception class, never the credential-bearing connector URL.
- The connector bounds concurrent streams, buffered request bodies and response
  queues. Cancellation closes the local upstream socket; old connections cannot
  emit stale response frames through a new relay connection.

## Trust and compatibility

TLS terminates at the relay Worker. The relay operator can see forwarded request
content and device bearer credentials; this is not end-to-end encryption or
proof-of-possession authentication. Keep the Worker under a trusted operator.
Device credentials remain revocable bearer credentials; this change does not
introduce access/refresh-token rotation or claim to prevent replay of a stolen
valid device token.

Older remote clients configured with the shared administrator token must use
one-time device pairing. Check audio, events and terminal access through both
Tailscale and the relay when rolling out the stricter authentication policy.
