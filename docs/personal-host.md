# Run a personal Pod Host

The [quick start](../README.md#install) uses prebuilt binaries. The Host runs under your OS account and keeps working while the client is disconnected. Closing the laptop can still suspend the Host. On Linux the installer tries to enable user lingering so the service survives logout.

## Install and maintain the Host

[Read the release installer](../server-rs/tools/install-from-release) before running it. It downloads the Host, shim, skills and tools for one release. The SHA-256 sums travel with the binaries. They detect incomplete or corrupted downloads. You still trust the publisher and delivery channel.

Run the same installer to update an existing Host. It retains the CLI paths and other options previously selected. To name the machine on first install, pass `--name Studio` after `bash -s --` in the install pipeline. See the [installer options](../server-rs/tools/install-host) for the listen address, explicit CLI paths, speech, relay settings and rollback. For source builds, follow [the contributing guide](../CONTRIBUTING.md) and [Host build notes](../server-rs/REBUILD.md).

The installer writes the owner CLI under `~/.local/bin`. If the command is missing in a new terminal, add that directory to your shell’s PATH. Run `pod-admin paths` to find this installation’s configuration, database, logs, service and tools. The share directory holds binaries under `bin/`, conversations and SQLite state under `data/`, and rollback files under `releases/`. Protect the configuration and data as you would the projects themselves.

If `pod-admin doctor` cannot reach the service, check the installer output, user session and chosen port. A healthy Host can still lack a usable model login. Run the selected provider’s CLI as the same user in the same project first.

## Work with agents

Choose a backend with `--backend` when creating an agent. Use `claude` for Claude Code, `codex` for Codex, `agy-acp` for Gemini through Antigravity, `grok` for Grok Build or `opencode` for OpenCode. The Host also accepts `deepseek` through OpenCode and `muse` through Muse Code.

Use `pod-admin sessions` to find a session. `pod-admin agent fork --help` shows how to branch a conversation. `pod-admin agent transit --help` shows how to change backends. Review which conversation data the destination provider will receive before a move. `pod-admin schedule list` lists recurring prompts.

Local transcription needs a Python environment with faster-whisper and model files. The installer accepts an explicit Python path with `--whisper`. Cloud transcription and spoken replies use separately configured providers. Available adapters include ElevenLabs, Deepgram and Google for speech input and Cartesia, ElevenLabs, Deepgram, Gemini and Google for output. See [speech architecture](architecture/s7-voice.md).

## Connect another device

Create a new pairing for each device. A phone cannot reach a computer at the phone’s own loopback address. Use a private HTTPS route such as Tailscale Serve, or pass your own reachable HTTPS origin with `--url` to `pod-admin pair create`. A Host configured for a [connection relay](../relay/README.md) also accepts `--relay`. The installer leaves that relay off by default.

Keep the QR code and its one-use link private. After pairing, the device has its own token. Use `pod-admin pair list` to find the device ID and `pod-admin pair revoke` with that ID to withdraw access. See [authentication boundaries](security/relay-authentication.md#authentication-boundaries) before choosing a relay operator.

## Before changing a running installation

Review `pod-admin backup create --help` and `pod-admin backup verify --help`. Keep a verified backup outside the machine. Review the [rollback procedure](../server-rs/tools/install-host) before an upgrade. An older binary may need its matching database state.
