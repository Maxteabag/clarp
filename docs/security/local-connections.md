# Connecting a device on the same network

## Current Rust Host

The default listener is `127.0.0.1:7690`. A second device cannot reach that
address on your computer. Use [the pairing instructions](../../README.md#quick-start)
with a private HTTPS endpoint or [a configured relay](relay-authentication.md).

If you already operate an HTTPS proxy, use its address when creating the
one-time link. For example, replace the example hostname with the one your
phone can reach.

```sh
pod-admin pair create --url https://host.example.org
```

The `--allow-local` option permits a private LAN address in an explicit
pairing URL. It does not open a listener, issue a certificate or turn HTTP
into HTTPS. Keep the administrator credential on the Host. Check that the
client can reach the intended address and that the Host owner has configured
the listener and transport before issuing a link.

## Compatibility with Hosts that advertise local TLS

The current Rust Host returns `local_connection.enabled = false` in
`/server-info`. It does not advertise a Bonjour listener. The following
behavior applies to clients paired with a Host version that offers and
enables that capability. Keep its trusted primary address and existing
certificate pin when upgrading.

On these Hosts, pair first using a trusted HTTPS address. The iPhone learns
the local certificate fingerprint from authenticated `/server-info` over
that connection. Allow iOS Local Network access when using **Prefer local
connection**. Wi-Fi client isolation can prevent discovery.

The app discovers and probes local addresses, verifies the remembered certificate
before sending a device token, and chooses direct HTTPS when it is reachable.
The computer may be on Ethernet while the phone uses Wi-Fi on the same LAN.

When local connectivity disappears, the app returns to the original configured
Tailscale or relay address. It never disables the VPN globally or creates a
second Computer entry. Route changes reconnect live events while keeping their
replay cursor. An operation already submitted is not automatically replayed on
another route: a failed write may have reached the Host.

The initial trusted HTTPS connection is required to learn the local identity.
After that, remembered local credentials work even if Internet access is down.
Bonjour alone does not establish identity; its announcements are untrusted.
Neither an identical Wi-Fi name nor an advertised server ID is authentication.

The LAN endpoint always requires device authentication, including requests from
loopback. The administrator credential stays on the original loopback endpoint.
API, live events, WebSockets and media retain encryption and certificate checking.
A LAN request never falls back to plaintext HTTP to bypass a certificate failure.

The key/certificate file lives in `local-tls/identity.pem` beside config.toml,
with mode 0600. Keep it in the Host's private backups. It persists across upgrades;
a missing identity generates a new one, so clients must refresh their remembered
identity through the trusted remote connection. Conflicting pins fail closed;
restart the app after a deliberate certificate replacement. Certificates are
valid for ten years; expiry fails closed and requires explicit renewal.

Local discovery currently advertises private IPv4 interfaces and `.local` names.
IPv6-only LANs and networks that block discovery/direct access use the configured
remote connection. The relay remains a trusted endpoint during initial enrollment
and remote operation; this feature does not change its existing trust model.
