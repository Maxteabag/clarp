# Pod desktop (Rust, Slint)

The native Pod desktop client: a Rust app with a Slint UI, no Qt.

| Crate | What it is |
|---|---|
| `core` | protocol types, reducers, conversation sync, settings, launch options |
| `net` | HTTP/SSE client for the Host and keyring credentials |
| `engine` | UI-neutral app state and commands on top of `core`/`net` |
| `slint-app` | the window (`clarp-slint`): Slint views over `engine` plus the desktop platform (audio, tray, MPRIS, notifications) |

## Settings

Every preference (typography, layout, colours per reading theme,
behaviour) is one entry in `core/src/prefs.rs`: a short name, its key in the
settings file, a label, a one-line description, aliases, a section, a kind
and a default. Ctrl+K (`+`/`-` step the selected one), the Settings view
(Left/Right or `-`/`+` step, Enter edits, Backspace resets, Shift+Backspace
resets the section), `:set name=value`, export/import and the settings
file's JSON schema and reference are all made from that list, so a new
setting is added there once; `core/tests/prefs.rs` refuses one without a
description or two aliases. The window reloads the settings file
(`~/.config/MaxTeaBag/ClarpSlint/settings.json`) when it changes and reports
invalid values instead of applying them. `slint-app/src/look.rs` applies the
values; `--check customize` exercises them.

Chat zoom (`chatzoom`, 60–250% in 10% steps, kept in the settings file) draws
the chats' text, code, cards and spacing larger or smaller apart from the
window: Ctrl+= (or Ctrl++), Ctrl+- and Ctrl+0, or Ctrl+wheel over a chat; the
rows are measured again and the reader keeps their place. The whole window's
scale (the chats with it) is Ctrl+Alt+PageUp / Ctrl+Alt+PageDown / Ctrl+Alt+0.

Slint's rich text has no line height: "Paragraph spacing" (alias line
spacing) sets the space between a message's paragraphs, lists, code and
headings, while lines inside one paragraph keep the font's own spacing.
"Text weight" reaches interface text without a weight of its own; message
text keeps the face's regular weight.

## Conversation view

On a Host with the `chat_view` feature (contract 145, issue 702) a chat is
drawn in Conversation or Session view, as in the iOS app
(`clarp_core::chat_view`, `engine/src/chat_view.rs`). Conversation keeps the
user's messages, the agent's posts, each turn's final reply and cards; the
rows the Host tags `session` (commentary, tools, turns between agents) leave.
A working agent is one Running box (the live step and its clock; opened, its
steps), with the agent's own turn as a quiet second line while a conversation
fork answers (`main_turn`, contract 153). A turn another agent started reads
"Working with <Name>" with only the kind of step under it, and does not open. A
stalled turn (#249) reads "Seems stuck · no progress for N min" in the box,
with Stop inside it, in place of the pane's own stalled line. A finished turn's
reply offers Show work (its hover button, a right-click, W for the message the
keyboard is on or the latest turn, or vim's `zo`/`zc`/`za`), which opens the
turn's left-out rows in place; W on the Running box opens its steps. The chat's
⋯ menu and its profile pick its view (kept on this device and written to the
Host's agent setting; C in the chat shows the other one); Settings › Clean chat
puts every chat without its own choice in Conversation. `--check
conversation-view` exercises it.

## Build and run

```sh
cargo build --release -p clarp-slint
./target/release/clarp-slint            # connects to the Host in your settings
./target/release/clarp-slint --help
```

## Check

Never point checks at the real Host: they connect, select and send. The
checks below run against `tests/fake_host.py` (fixtures in `tests/fixtures/`)
with no display, a private bus (`tests/private-bus.conf`) and scratch config.

```sh
cargo build --workspace && cargo test --workspace
slint-app/tests/check.sh NAME [OUT]      # e.g. startup, artifacts, scroll, transcript, composer,
                                         # panes, sidebar, updates, launch, profile, extras, voice
slint-app/tests/shot.sh OUT.png SESSION  # one screenshot
slint-app/tests/perf.sh [RUNS]           # launch-to-first-chat time and memory (release build)
net/tests/run-keyring-tests.sh           # keyring against a throwaway gnome-keyring
```

`check.sh` prints `ok`/`FAIL` lines; read those, not the exit code alone.
Screenshots land in `slint-app/docs/checks/` by default.

## Windows (x86_64-pc-windows-msvc)

Dispatch **Desktop build** on the branch with **windows_only** selected.
The Windows job runs workspace Clippy and tests, checks the configuration
without WebView2 and builds the release with embedded previews enabled.
It installs the extracted package twice and exercises a second launch.
Download the `pod-desktop-x86_64-windows` artifact and extract its inner ZIP.
[Windows installation and sign-in](windows/README.txt) covers portable
use, Start menu installation and the per-user protocol handler.

Windows uses DPAPI for the default credential backend and a local named
pipe to pass launches to the running app. The window controls replace the
Linux tray. The audio journal uses a file lock. Windows toasts support
replacement and dismissal by chat. MPRIS, D-Bus notification buttons and
Unix signal stack traces are unavailable on Windows.

## macOS (Apple Silicon)

`desktop.yml` publishes `Clarp.app`, ad-hoc signed and zipped, to the
[`desktop-builds`](https://github.com/Maxteabag/pod/releases/tag/desktop-builds)
release as `clarp-slint-<sha>-aarch64-macos.zip` (with a `.sha256`) for every
desktop change on `main`. Install it, then pair it with a Host over SSH, no
screen needed (`--pair` exchanges the Host's one-time code and exits):

```sh
ditto -x -k clarp-slint-<sha>-aarch64-macos.zip /Applications
xattr -dr com.apple.quarantine /Applications/Clarp.app
/Applications/Clarp.app/Contents/MacOS/clarp-slint --pair https://host.tailnet.ts.net CODE
open /Applications/Clarp.app
```

The device token goes to the login Keychain (service `com.maxteabag.Clarp`,
account the Host URL), stored through `/usr/bin/security` so an updated app
reads it without a prompt. Over SSH the login Keychain is usually locked to
that session: `--pair` checks it can write there before it spends the code,
and if not it fails saying the code was not used. Then either run
`security unlock-keychain ~/Library/Keychains/login.keychain-db` in the SSH
session (it asks for the Mac's login password) and pair again, or run the
pairing in the Mac's own login session: write the command to a `.command`
file and `open` it, which runs it in Terminal there.

Settings and pane layouts live in
`~/Library/Application Support/com.maxteabag.Clarp.desktop/`, caches in
`~/Library/Caches/com.maxteabag.Clarp.desktop/`. Not `Application
Support/Clarp`: that is the Clarp server's install, and macOS paths ignore
case. Early builds wrote `settings.json` there; the app moves it out on
start. The XDG variables still win when set.

What differs from Linux: no tray (the Dock shows and quits the app), no
MPRIS media keys, notifications through Notification Center (via
`osascript`), presence from the window's focus and input alone (no logind),
the font picker lists the system's font folders instead of asking
`fc-list`, and one voice player per Host by a
file lock instead of the session bus. `--pair` works the same on Linux,
against the Secret Service. The macOS CI job runs the unit tests and
`check.sh pair`; the window checks run on Linux only (on a macOS runner
`send` and `composer` time out opening a chat, not yet looked into).
