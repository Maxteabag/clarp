# Optional developer Host

Use this option only for a named member who needs to run CLI backends with their **own accounts**. The [managed pilot](../README.md) stays on its existing image. The developer image adds executables, with no model subscription, grant, repository, signing key or login baked in. It runs one member's Rust Host and shim as `pod` (UID and GID 10001).

Run the examples from `org-rs/deploy/enterprise-pilot`. Keep the developer Compose project separate from the managed pilot and other developers. Use a local Linux Docker engine and Compose v2.

## Grant access to one member

1. Apply the [managed policy](../routing.example.json) with raw access explicitly off. Check the signed policy for an ordinary member and confirm only the configured profiles appear on their Host.
2. As an **organization owner on a device**, read `GET /v1/groups/dev/raw-models`. Use the actual group slug and the active member's ID from `GET /v1/users`. The PUT replaces the entire list. Coordinate edits and preserve any existing approved IDs. For an initially empty group allowlist, the request looks like this.

   ```http
   PUT /v1/groups/dev/raw-models
   Content-Type: application/json

   {"allow_raw_models":true,"user_ids":["usr_example"]}
   ```

3. Read back the list and policy revision. Confirm the member's signed `GET /v1/bundle` has the expected organization, user ID, revision, `routing.managed_mode: true` and `routing.allow_raw_models: true`. Check a second member in the same group still receives false. A group denial overrides the grant. See [grant semantics](../../../docs/developer-routing.md).
4. Keep ingress closed until the new Host has verified and applied the expected revision. A grant allows direct CLI traffic outside managed routing, DLP and usage controls. Determine permitted destinations and billing with the member before sign-in.

## Build and verify without accounts

```bash
docker build -t pod-developer-host:local ./developer
docker run --rm --network none --read-only --tmpfs /tmp \
  --cap-drop ALL --security-opt no-new-privileges \
  --entrypoint /usr/local/bin/check-tools pod-developer-host:local
```

The context allowlist includes only the recipe, scripts and [version lock](versions.json). Each Linux amd64 or arm64 download must match its checked-in SHA-256 or SHA-512 **before** installation. The check runs only `--version` in temporary empty homes. It fails if an installed executable is absent, resolves outside `/usr/local/bin` or reports a different version. Version checks establish neither authentication nor model availability.

Review each update against the publisher's distribution, then update the version, URLs and both platform hashes together.

- [Claude Code](https://code.claude.com/docs/en/setup) uses the native `linux-x64` or `linux-arm64` binary and the publisher's [version manifest](https://downloads.claude.ai/claude-code-releases/2.1.332/manifest.json).
- [Codex](https://github.com/openai/codex#installing-and-running-codex-cli) uses the exact Linux artifact specified by [`@openai/codex`](https://registry.npmjs.org/@openai/codex/0.177.3), including its companion executables and resources. The lock stores npm's SHA-512 integrity digest as hex.
- [Antigravity CLI](https://antigravity.google/docs/getting-started/) uses the archive and SHA-512 in Google's [amd64](https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests/linux_amd64.json) and [arm64](https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests/linux_arm64.json) manifests. Install its `antigravity` member as `agy`.
- [Grok Build](https://docs.grok.com/build/overview) uses the unified release's `agent-host` binary and the adjacent `.sha256`, installed as `grok`.
- [Muse Code](https://dev.meta.ai/docs/muse-code) uses the public [stable channel](https://api.meta.ai/muse-code/channels/muse-stable) and its versioned release manifest. The native binary avoids a launcher fetching a different release at first use.
- [OpenCode V1](https://opencode.ai/v1/docs/) uses the Linux dependency of [`opencode-ai`](https://registry.npmjs.org/opencode-ai/1.19.6) and the npm SHA-512 digest. This version uses the Host's `serve` and `auth.json` integration.

No installer is piped to a shell. For platforms without a listed artifact, the build skips that tool. If a publisher restricts access, build explicitly with e.g. `--build-arg OMIT_TOOLS=muse`. Absence then appears as optional. A bad digest or unexpected download failure still fails the build. Never substitute a similarly named registry package. To provide a missing executable, verify the official binary and its publisher digest on trusted infrastructure. Bind only that binary read-only at `/usr/local/bin/<name>`, include the same bind in the offline check and require the pinned version. Omit the tool if it cannot be verified. Keep the image private and check redistribution permissions before sharing artifacts.

## Prepare one Host

Use a verified pair of Linux `clarp-host` and `clarp-shim` binaries from the same release and architecture in a dedicated read-only release directory. Mount the binaries at runtime. Never use the source checkout or an installed user's home as the build context or release directory.

Provision a dedicated LUKS volume per member outside Docker. Store unlock keys separately. Use ext4 or XFS directly on the unlocked mapper device and mount it at a private path, such as `/srv/encrypted/usr_example`. The entrypoint checks the home mount, ownership, permissions, member marker and the kernel's LUKS device identifier. A plain Docker volume, an unreadable device identifier and layered storage without a direct LUKS mapping fail closed. No privileged container or in-container unlock is needed.

For a **new** volume, after the storage administrator has unlocked it, run these provisioning commands as an administrator. Set the ID to the one returned by the organization. Never relabel another member's directory.

```bash
set -euo pipefail
member=usr_example
root=/srv/encrypted/usr_example
mountpoint -q "$root"
test "$(lsblk -dnro TYPE "$(findmnt -nro SOURCE --mountpoint "$root")")" = crypt
test ! -e "$root/home"
test ! -e "$root/settings"
install -d -m 0700 -o 10001 -g 10001 "$root/home"
install -d -m 0750 -o root -g 10001 "$root/settings"
printf '%s\n' "$member" > "$root/home/.pod-member"
chown 10001:10001 "$root/home/.pod-member"
chmod 0600 "$root/home/.pod-member"
install -m 0440 -o root -g 10001 developer-config.example.toml "$root/settings/config.toml"
```

Populate the settings directory using protected runtime files readable only by the administrator and this container account. Use a protected parent directory on the Docker host. Never pass tokens as build arguments, command-line options or Compose interpolation variables.

- `host-token` is the unique local Host administrator secret. Provide a separate revocable paired device credential to clients.
- `org-token` is the organization Host token for this member. Start `POST /v1/auth/device/start` with `{"host_name":"Workspace","mode":"personal"}` for a user-bound enrollment. Have the intended member approve the returned user code at `POST /v1/auth/device/approve`. Poll `POST /v1/auth/device/poll` with the device code until approved. Verify the returned `user_id` before storing `host_token`. The enrollment mode identifies a human principal. The signed policy keeps the Host managed.
- `org-user-id` contains the approved `user_id` returned alongside `host_token`. The launcher checks it against the member marker and the deployment ID to catch a settings directory from another Host.
- `org-public-key` is the organization's independently verified Ed25519 public key in standard Base64. Match it against the enrollment response.
- `config.toml` keeps managed mode on and raw access off before the first verified bundle. Add the member's scoped inference virtual key as `api_key` under `[gateway]`. Leave endpoints and profiles to signed policy. The Host settings mount is read-only, so change its settings at the source and recreate this service.

Copy [developer.env.example](../developer.env.example) to a protected path outside the checkout and adjust the ID, port, host paths and organization URL. The project name and loopback port must be unique per member. Do not add upstream cloud keys, a Docker socket, other users' directories or the operator's keyring. Plan separate backups for the encrypted home and settings.

```bash
dev=(docker compose -p pilot-dev-01 --env-file /etc/pod/developer.env \
  -f compose.developer.yml --profile developer-host)
"${dev[@]}" config --quiet
"${dev[@]}" run --rm --no-deps pod-host-developer --check-home
"${dev[@]}" up -d --no-build pod-host-developer
```

The service binds to loopback on the Docker host. Use a per-member HTTPS ingress, allow only required outbound destinations and use a trusted private HTTPS origin for inference. Register the Host for this user only, as in [Assign a Host](../README.md#assign-a-host). Before opening access, confirm the Host logged the expected verified policy revision, `GET /server-info` reports managed mode and the correct profiles, and `GET /agent-model-options` includes the approved CLI choices alongside those profiles. Check the user's assignment via `POST /v1/me/host`. A running container alone does not confirm the grant.

## Sign in and verify persistence

Give the member a private terminal as `pod` in this container. An operator can open it with `"${dev[@]}" exec pod-host-developer bash`. Do not grant the member Docker daemon access. Inside, set `umask 077` and use only the chosen tool's own interactive sign-in. Follow device or browser prompts privately. Never paste codes or credentials into chat, build logs or a shared shell.

- Claude Code uses `claude auth login`, `~/.claude` (including `.credentials.json`) and `~/.claude.json`.
- Codex uses `codex login --device-auth` and `~/.codex` (including `auth.json`).
- Antigravity uses `agy` for interactive sign-in. The Host runs `agy acp` for `agy-acp`. Keep `~/.gemini`, including `antigravity-cli`, `~/.config/gcloud` and any account-specific keyring under this home. If the CLI requires a keyring, use a private session or leave it signed out.
- Grok uses `grok login --device-auth` and `~/.grok`.
- Muse Code uses `muse` and its sign-in prompt, `~/.config/muse/auth.json` and `~/.local/share/muse`.
- OpenCode uses `opencode auth login`, `~/.config/opencode` and `~/.local/share/opencode/auth.json`. The Host also resolves DeepSeek through `opencode`.

The entire `/home/pod` persists, including new credential locations, XDG configuration, caches, data and state, the workspace and Host stores. Keep all CLI home overrides inside this mount. The read-only image and ephemeral `/tmp` do not store persistent credentials. Encryption protects a locked volume. A process running as the member on a live Host can access that member's files and logins.

After setup, recreate only this container and verify the same workspace, Host identity and tool's signed-in status without sending a prompt. Check that another member cannot see that workspace or login. A tool's version by itself cannot establish either property.

## Roll back access

1. Close that member's ingress and suspend new work. On the owner's device, remove only this ID from the current group allowlist, preserving all other grants. When the last entry goes, PUT `{"allow_raw_models":false,"user_ids":[]}`. Check other group grants as well.
2. Verify the new signed revision and the Host's managed-only choices. Failed polling can leave an older verified bundle active. Keep the Host isolated if the update has not arrived. Revocation alone does not stop existing turns or invalidate provider sessions.
3. Drain work, sign out through each tool or revoke provider sessions, and revoke the paired device and virtual key. Stop only this developer project with `"${dev[@]}" down`. Lock the encrypted volume after all writers stop. Retain or dispose of data according to the member's retention policy.
4. Restore the member's prior managed assignment and device credential, then verify the resolved Host ID and model options. Leave the developer home detached. For an image-only rollback, pin the previous trusted image and matching release, check storage compatibility and rerun the offline checks before reconnecting it.

## Regression checks

Run the offline tests from the pilot directory on Python 3.11 or newer. The Docker smoke also needs the standard all-tools image, a local Linux engine and a writable scratch directory on a direct LUKS filesystem. Supply an empty test location outside any member's home. The smoke creates disposable fixtures, disables networking for tool execution and exercises container replacement with synthetic files.

```bash
python3 -B tests/test_developer.py -v
POD_SMOKE_LUKS_DIR=/srv/encrypted/scratch python3 -B tests/smoke_developer.py -v
```
