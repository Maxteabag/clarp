---
name: pod-releases
description: Publish a verified software release.
---
# Releases
Publish with `pod-agent-artifacts create "$CLAUDE_PWA_SESSION" release TITLE SUMMARY JSON_PAYLOAD`.
Create type `release` with `version` and relevant `build`, `commit`, `repository`, `source_url`, and verification `content`.

## Pod Desktop on Windows x64

A successful Desktop build Windows job produces the
`pod-desktop-x86_64-windows` artifact. Check the commit and the ZIP's
SHA-256 sidecar before distributing it. Only main publishes release assets.
For a per-user install, extract the ZIP and run `.\install-pod-windows.ps1`
in PowerShell. Portable launches alone do not register the protocol.

On a Windows machine with this installer, `pod://org-join?...` opens an
invite for review. Keep the invite private and let the recipient confirm it.
`pod://sso` starts browser sign-in for the configured HTTPS organization.
These desktop links need no new personal Host contract. Use Organization
> Connect directly on older builds or when the protocol is unregistered.
