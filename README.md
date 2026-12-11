# Pod 🐋 — Run coding agents on your own computer

[![Host release](https://img.shields.io/github/actions/workflow/status/Maxteabag/pod/host-release.yml?branch=main&style=flat-square&label=host%20release)](https://github.com/Maxteabag/pod/actions/workflows/host-release.yml)
[![Desktop checks](https://img.shields.io/github/actions/workflow/status/Maxteabag/pod/desktop-checks.yml?branch=main&style=flat-square&label=desktop%20checks)](https://github.com/Maxteabag/pod/actions/workflows/desktop-checks.yml)
[![Release](https://img.shields.io/github/v/release/Maxteabag/pod?include_prereleases&style=flat-square&label=release)](https://github.com/Maxteabag/pod/releases)
[![Platforms](https://img.shields.io/badge/platforms-Linux%20%7C%20macOS%20%7C%20iOS%20%7C%20Android-2f6feb?style=flat-square)](#install)
[![License](https://img.shields.io/badge/license-PolyForm%20Shield%201.0.0-informational?style=flat-square)](LICENSE.md)

Pod runs coding agents in your project directories. Use a phone, tablet or desktop to give an agent work, read its replies, approve decisions and open the files it produces. The Host keeps session history on the computer where the CLI runs. Providers you use for inference or speech receive the data needed for those requests.

## Choose how to connect

- **Your organization runs the Host.** Open **Add Managed Host** on iOS or Desktop, or **Sign in with a managed Host** on Android. Enter the work domain your administrator gave you. Complete sign-in in the browser and return to Pod. The organization supplies the Host address.
- **You run the Host.** Install it on the computer that has your projects and coding tools, then pair your client. Each device gets its own credential.
- **You administer a workspace.** Start with [Pod organizations](org-rs/README.md) for membership, single sign-on and Host assignments. A personal Host works independently.

## Install

Choose either a prebuilt release or a source build. Install once per Host computer.

### Linux and macOS (prebuilt release)

Run the installer from the account that will run the Host. Linux needs a `systemd` user session and `glibc` 2.34 or later. macOS uses `launchd` on Apple Silicon and Intel.

```bash
curl -fsSL https://raw.githubusercontent.com/Maxteabag/pod/main/server-rs/tools/install-from-release | bash
```

The installer downloads the latest `host-builds` release for Linux or macOS (`x86_64`/`aarch64`), verifies `SHA256SUMS`, installs the Host, matching skills, and `pod-admin` CLI into `~/.local/share/clarp-host/`, `~/.config/clarp-host/`, and `~/.local/bin/`, and starts the `systemd` user unit or `launchd` LaunchAgent. It requires `curl` and `python3` and never uses `sudo`.

Pass options for `install-host` after `bash -s --` (for example `| bash -s -- --name Studio`), and re-run the same command to update in place. Release checksums come from the same release as the binaries, guarding against corrupt or torn downloads rather than tampering.

### From source

Use a current stable Rust toolchain, Git, Python 3 and the system build tools. The build script uses local Cargo on an ordinary checkout and supports a configured remote build machine.

```bash
git clone https://github.com/Maxteabag/pod.git && cd pod
server-rs/tools/build release         # builds clarp-host and clarp-shim into server-rs/dist
server-rs/tools/install-host --start  # installs binaries, skills, and service unit
```

The header of [`server-rs/tools/install-host`](server-rs/tools/install-host) documents all install options (listen address, CLI binary paths, speech engines, relay configuration, and `--rollback`).

### Runtime paths

```text
~/.config/clarp-host/config.toml        # Host settings
~/.config/clarp-host/env                # Private service environment
~/.local/share/clarp-host/bin/          # clarp-host and clarp-shim binaries
~/.local/share/clarp-host/data/         # SQLite state and conversation history
~/.local/share/clarp-host/releases/     # Versioned binaries, skills, and rollback state
~/.local/bin/pod-admin                  # Owner CLI wrapper
```

## Quick start

Sign in to a supported coding CLI on the Host computer first. This example uses the `claude` backend and an existing project directory. For remote access, both devices must be able to reach each other. The example uses [Tailscale Serve](https://tailscale.com/docs/reference/tailscale-cli/serve) with the default Host port.

```bash
# 1. Confirm the Host is running on loopback (127.0.0.1:7690)
pod-admin doctor

# 2. Expose over Tailscale (recommended) and display a one-use QR + pairing link
tailscale serve --bg 7690
pod-admin pair create

# 3. From the project directory, create an agent and find it in the list
pod-admin agent create Atlas --backend claude --cwd "$PWD"
pod-admin sessions
```

On your phone, scan the pairing QR code. On Desktop, paste the pairing link into the pairing code field. Open Atlas and ask which directory it is working in. The answer should name the directory where you created the agent.

- **Managed relay (no VPN):** configure a relay and pair with `pod-admin pair create --relay` (see [relay setup](docs/security/relay-authentication.md)).
- **Private LAN.** Use a reachable HTTPS address or see [local connections](docs/security/local-connections.md) for pairing on a trusted network. The default listener is loopback only.

### Everyday CLI commands

| Command | Purpose |
| --- | --- |
| `pod-admin doctor` | Check Host health, binaries, skills, and service state |
| `pod-admin pair list` / `revoke <id>` | Inspect or revoke paired device credentials |
| `pod-admin url` | Inspect the primary Host address |
| `pod-admin agent fork` / `transit` | Branch a conversation into a helper or move it across backends |
| `pod-admin schedule list` | Manage recurring scheduled agent prompts |
| `pod-admin backup create` | Snapshot Host configuration and state |
| `pod-admin update` / `rollback` | Upgrade to a newer Host build or revert to the last steady release |

## Why this exists

A human body should not be a meat proxy between an idea and the world. We should not spend our lives doing repetitive manual work with our thumbs and our hands just to make a machine understand us. Pod is an attempt to decouple our limbs from the part of human existence that actually matters: information, creativity, joy, excitement, emotion — the interface through which we express our intentions and reach for what we want.

Nobody should need their eyes and their fingers to make a computer do something. Intention should become action with as little friction as is physically possible, and the goal is to close that distance as far as a machine will allow.

That means removing the need for a desk. For a keyboard. For a mouse. It also means removing the repetitive junk we are forced to filter out by hand — the noise we have to look at and listen to before we reach anything real. We should be exposed to as much novel information as possible and as little repetition as we can manage, so that our intentions are fulfilled with the least friction there is.

## How it works

```mermaid
flowchart LR
    subgraph Clients["Clients"]
        mobile["iOS & Android"]
        desktop["Rust Desktop (Slint)"]
    end

    subgraph Transport["Private Network"]
        net["Tailscale Serve · Managed relay · HTTPS"]
    end

    subgraph Machine["Your Machine"]
        host["Local Rust Host (127.0.0.1:7690)"]
        clis["Claude Code · Codex · Antigravity (Gemini) · OpenCode"]
        voice["Local Whisper / Cloud STT · Streaming TTS"]
    end

    mobile <--> net
    desktop <--> net
    net <--> host
    host <--> clis
    host <--> voice
```

Clients connect to the Host that runs the coding CLIs. Speech recognition can run locally or use a configured service. Pod is designed for [Tailscale](https://tailscale.com/) so your phone and Host communicate without exposing ports to the public internet, though nothing in the protocol is Tailscale-specific.

## Core capabilities

### AI CLI backends

Each turn executes the selected CLI on your machine and streams live output, tool activity, and artifacts to every connected client.

| Backend | CLI flag (`--backend`) | Program |
| --- | --- | --- |
| Claude Code | `claude` | `claude` |
| Codex CLI | `codex` | `codex` |
| Antigravity (Gemini) | `agy` | `agy` |
| OpenCode (incl. DeepSeek) | `opencode` / `deepseek` | `opencode` |
| Grok Build | `grok` | `grok` |
| Muse Code | `muse` | `muse` |

### Voice and transcription

- **Voice in (STT):** local `faster-whisper` (`local`), or cloud engines you explicitly configure — ElevenLabs Scribe, Deepgram Nova, Google Chirp, or custom adapters.
- **Voice out (TTS):** streaming MP3 synthesis via Cartesia, ElevenLabs, Deepgram, Gemini, Google, a custom adapter, or off. A paid fallback is never implicit.

Run `pod-admin transcription discover` to see which speech recognition engines are available on this Host. Configure voice output and provider credentials in the app’s voice settings. Check provider pricing before enabling a paid service.

### Clients and protocol

The native Rust desktop app (`desktop-rs/`, built with Slint) and the iOS and Android apps speak the same additive HTTP/SSE/WebSocket protocol documented in [docs/protocol.md](docs/protocol.md) and versioned in [docs/compatibility.md](docs/compatibility.md). Prebuilt Linux and macOS desktop binaries are published under the rolling `desktop-builds` release.

### Modular architecture

- **Rust Host (`server-rs/`):** a Cargo workspace (Rust edition 2024) structured in strict acyclic layers — foundation wire types and feature SDK, storage and speech adapters, execution kernel, standalone Layer 3 domain crates with zero HTTP/Axum dependencies, and the `clarp-host` / `clarp-shim` composition root. Read [Host modularization](docs/architecture/host-modularization.md).
- **Rust Desktop (`desktop-rs/`):** a Rust/Slint workspace where protocol, networking, modal Vim/keymap input, engine state, and headless view-model presenters carry zero GUI toolkit dependencies, keeping logic fast to test without Slint. Read [Desktop modularization](docs/architecture/desktop-modularization.md).

### Repository layout

| Path | Description |
| --- | --- |
| `server-rs/` | Rust Host workspace (`clarp-host`, `clarp-shim`) — start with [server-rs/REBUILD.md](server-rs/REBUILD.md) |
| `desktop-rs/` | Native Rust + Slint desktop client |
| [`org-rs/`](org-rs/README.md) | Organization service for sign-in, managed Hosts, shared rooms and policy |
| `relay/` | Optional Cloudflare Worker + Durable Object connection relay ([relay/README.md](relay/README.md)) |
| `contract/` | Shared wire schemas, fixtures, and catalogs ([contract/README.md](contract/README.md)) |
| `skills/` | Agent skills linked by the Host at runtime |
| `static/` | Avatar assets served by the Host |
| `docs/` | [Protocol](docs/protocol.md), [compatibility matrix](docs/compatibility.md), architecture, and security guides |

## Security model

- **Loopback-first:** the Host listens on `127.0.0.1:7690` by default and accepts its administrator token only on direct loopback connections. Non-loopback listeners without configured authentication are refused.
- **Per-device pairing:** remote clients reaching the Host through Tailscale Serve, the managed relay or an HTTPS reverse proxy exchange a short-lived, one-use pairing code for a revocable bearer token; the Host stores only its hash (`pod-admin pair list`, `pod-admin pair revoke <device_id>`).
- **Execution boundary:** any caller who can send a message to an agent can make it run code as the OS user running the Host. When using a relay, TLS terminates at the relay Worker — run your own or use an operator you trust.

See [authentication boundaries and relay trust](docs/security/relay-authentication.md#authentication-boundaries) and [local connections](docs/security/local-connections.md).

## Development

```bash
server-rs/tools/test-feature stories   # isolated Layer 3 domain crate test (no clarp-host compile)
server-rs/tools/test-feature --all     # all standalone Host feature crates
desktop-rs/tools/test-fast             # headless Desktop tests (zero Slint compile)
server-rs/tools/build check            # Host workspace type-check
server-rs/tools/build clippy           # Host workspace lints (-D warnings, unsafe_code forbidden)
```

Read [CONTRIBUTING.md](CONTRIBUTING.md) and [ARCHITECTURE.md](ARCHITECTURE.md) for the full development loop, wire compatibility contract, and [CLA](CLA.md).

## License

Pod is source-available under the [PolyForm Shield License 1.0.0](LICENSE.md). It may not be used to provide a competing agent-control product or service. Separate [commercial licensing](COMMERCIAL_LICENSE.md) is available for uses outside that grant.
