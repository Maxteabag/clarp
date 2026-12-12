# Pod 🐋 — Leave your desk. Keep your agents working.

[![Host release](https://img.shields.io/github/actions/workflow/status/Maxteabag/pod/host-release.yml?branch=main&style=flat-square&label=host%20release)](https://github.com/Maxteabag/pod/actions/workflows/host-release.yml)
[![Release](https://img.shields.io/github/v/release/Maxteabag/pod?include_prereleases&style=flat-square&label=release)](https://github.com/Maxteabag/pod/releases)
[![Platforms](https://img.shields.io/badge/platforms-Linux%20%7C%20macOS%20%7C%20iOS%20%7C%20Android-2f6feb?style=flat-square)](#install)
[![License](https://img.shields.io/badge/license-PolyForm%20Shield%201.0.0-informational?style=flat-square)](LICENSE.md)

Pod is a self-hosted workspace for AI coding agents. Start a fix on Desktop, ask a second agent to review it, then pick up the same conversations by voice or text on iOS or Android.

With **Personal Pod**, run Claude Code, Codex, Gemini via Antigravity, Grok and OpenCode in your own project directories. With **[Pod Organizations](#pod-organizations)**, give each teammate an isolated workspace and manage sign-in, models and budgets together.

[![Pod Desktop showing Mike’s checkout fix alongside Nova’s review of a late price response](docs/readme-media/desktop.png)](docs/readme-media/desktop.gif)

**See the fix and the review** · [Desktop GIF, 8 seconds](docs/readme-media/desktop.gif) · [Desktop MP4](docs/readme-media/desktop.mp4?raw=true) · [iPhone screenshot](docs/readme-media/ios.png) · [iPhone GIF](docs/readme-media/ios.gif) · [iPhone MP4](docs/readme-media/ios.mp4?raw=true)

The desktop recording uses scripted conversations in the native app. The iPhone recording uses the app’s built-in demo. Both use sample data.

## Install

Pick the Mac or Linux machine where your projects and coding tools live. This is your **Host**. It keeps the files, runs the tools and saves the conversation when you disconnect.

For the **90-second self-host quick start**, start with a supported CLI installed and signed in. The example uses Codex. Allow extra time for downloads and remote networking.

The Host runs on x86-64 and Arm64. You need Bash, curl and Python 3. Linux also needs a systemd user session and glibc 2.34 or newer. On macOS, Pod runs as a launchd user agent.

Run this as your regular user. The [installer](server-rs/tools/install-from-release) checks the [release](https://github.com/Maxteabag/pod/releases/tag/host-builds) checksums and starts the Host without sudo.

```bash
curl -fsSL https://raw.githubusercontent.com/Maxteabag/pod/main/server-rs/tools/install-from-release | bash
export PATH="$HOME/.local/bin:$PATH"
pod-admin doctor
```

Look for `OK    Host`. If the Host is unavailable, check that you installed it in a login session and that port 7690 is free. [Installation details, updates and recovery](docs/personal-host.md)

## Quick start

In a project you trust, give one agent the current directory.

```bash
pod-admin agent create Atlas --backend codex --cwd "$PWD"
pod-admin sessions
```

Look for **Atlas** in the list. Pick the connection you need.

**Desktop on this machine.** Get the latest [desktop build](https://github.com/Maxteabag/pod/releases/tag/desktop-builds) for your platform and verify it against the adjacent checksum. On Linux x86-64, decompress the `.gz` and make the binary executable. On Apple silicon, unzip the app. Open it and paste the following command’s one-use link into **Pairing code**.

```bash
pod-admin pair create --name Desktop --url http://127.0.0.1:7690 --allow-loopback
```

**Phone or another computer.** If both devices are on the same Tailscale network and the Host’s default HTTPS route is free, run these on the Host. Approve Serve if prompted.

```bash
tailscale serve --bg 7690
pod-admin pair create
```

Scan the one-use QR code in Pod. On iOS, choose **Connect a Server → Scan pairing QR code**. You can also use your own HTTPS proxy or a [relay you trust](docs/security/relay-authentication.md).

Open **Atlas** and ask “Where does this project define its tests? Show me the path and one command. Leave the files unchanged.” Once you have a second device paired, open the same chat there and ask “Which test would you run first?”

## Personal Pod

Keep the Host awake during a long job. To compare a patch and a review like the ones above, open one agent on Desktop, press **Ctrl+Alt+V** to split the window, then select another agent. Run different backends side by side or [move a conversation between backends](docs/personal-host.md#work-with-agents). Each CLI uses the accounts and permissions you give it.

Speak through a local speech recognizer or configure a speech service. Self-hosting controls where Pod runs. The model, speech and tool providers you choose can receive the data they process.

**Pair only trusted devices.** Agents run commands with your OS account’s privileges. The Host listens on `127.0.0.1:7690` by default. Keep pairing links private and [revoke lost devices](docs/personal-host.md#connect-another-device). A relay terminates TLS and can read traffic.

## Pod Organizations

A team can run the [organization service](org-rs/README.md) on premises or in its own cloud. Bring an OpenID Connect (OIDC) provider such as Microsoft Entra ID or Okta, your own infrastructure and your own inference endpoints. No particular cloud or model vendor is required.

### Give a teammate a workspace

Use [Members and Invites](org-rs/member-api.md) to assign roles and groups. Configure your [provisioner](org-rs/docs/host-lifecycle.md) to give each member an isolated **Managed Host** with a private workspace. A team can share a room without sharing a shell, login or project directory.

[Offboarding](org-rs/member-api.md#offboard-a-member) revokes organization access immediately. Devices, tokens, invitations and memberships are revoked together. Host shutdown can finish later. Check pending stops and retire any independent credentials separately.

### Choose where work goes and what it costs

The [example policy](org-rs/deploy/enterprise-pilot/README.md) maps **Local** to private inference, **Europe** to an approved regional deployment and **Global** to worldwide processing. Customize the tiers and verify the actual endpoints, fallback routes and egress rules. A region name alone cannot enforce residency.

The [Usage Ledger and Budgets](org-rs/docs/usage.md) break down model calls, transcription, speech synthesis and live voice. Set monthly limits per member or group. Soft limits warn. Hard limits can refuse new work. In-flight calls can still incur charges.

### Operate from the CLI

An administrator or an authorized agent can manage a group’s invitations, approved tools and budget in one file. [The `pod-ctl` CLI](org-rs/docs/pod-ctl.md) previews the changes with `apply --dry-run`, checks the result of each write and returns JSON for automation.

The [Model Context Protocol (MCP) registry and gateway](contract/org/SPEC.md) scope tools to groups and can require approval for specific actions.

**Generic OAuth 2.1 MCP connectors** let each member authorize their own account in a browser. Agents use `pod-connectors` to discover and call tools without copying provider tokens into chat. This requires a connector-enabled build. Look for `/v1/connectors` on an organization service or the `oauth_connectors` feature in `/server-info` on a personal Host.

## Development

Start with [Contributing](CONTRIBUTING.md) for the build and focused tests, [Architecture](ARCHITECTURE.md) for the [Rust Host](docs/architecture/host-modularization.md) and [Desktop](docs/architecture/desktop-modularization.md), or the [protocol](docs/protocol.md) and [compatibility history](docs/compatibility.md) for a new client.

[Agent skills](skills/) · [Wire fixtures](contract/README.md) · [Record the demos](docs/readme-media.md) · [Security](SECURITY.md) · [Contributor agreement](CLA.md)

## License

Pod is source-available under [PolyForm Shield 1.0.0](LICENSE.md), which restricts competing products and services. [Commercial licensing](COMMERCIAL_LICENSE.md) is available.
