# Record the README walkthroughs

Both walkthroughs show the native apps with sample data. Desktop uses the [scripted Host](../desktop-rs/tests/fake_host.py) on a random loopback port. The iPhone shows the app’s built-in demo in Simulator. The two clips are independent. They do not demonstrate a live conversation syncing across devices.

## Refresh Desktop

Use **Actions → Update README media → Run workflow** on `main` and check `update_readme_media`. The [workflow](../.github/workflows/update-readme-media.yml) has no push, PR or scheduled trigger. It reads the most recent commit touching `desktop-rs/`, verifies the matching Linux release archive against its published checksum, records the native window, and opens a PR for three files in `docs/readme-media/`. If that release is missing, wait for its build. The recorder will not substitute a different revision.

The repository needs a `README_MEDIA_TOKEN` Actions secret for the PR step. Use a short-lived or expiring fine-grained credential scoped to this repository with **Contents** and **Pull requests** read/write. Keep the default workflow token read-only. Only the separate publish job pushes a new branch. If nothing changed, it opens no PR.

The iPhone recording runs in the iOS repository, where the Mac runner and the app source live. Its combined workflow can refresh both demos here. The public workflow never runs on a self-hosted machine and needs no access to private source.

## Record locally

From a checkout with complete history on Ubuntu 24.04 x86-64, install the [workflow’s Linux dependencies](../.github/workflows/update-readme-media.yml). They include Xvfb, xauth, xdotool, a private D-Bus session and FFmpeg with libx264. Use Python 3 and Bash.

```bash
scripts/readme-media/desktop.sh .qa/readme/raw
scripts/readme-media/encode.sh desktop .qa/readme/raw .qa/readme/media
```

For an exported source tree without Git history, pass the full desktop build commit as the second argument to `desktop.sh`. To use an already verified binary instead of downloading, run `python3 scripts/readme-media/desktop.py /path/to/binary .qa/readme/raw`.

The [recorder](../scripts/readme-media/desktop.py) creates a virtual display, a private bus and a temporary home. It opens Mike’s chat, splits the pane, opens Nova’s review and types a follow-up without sending it. The scenario, viewport, theme and sample times are fixed. Rendering and event timing can vary with the runner. A missing chat or an incomplete recording fails the run.

## Review before merging

Inspect the still at full size and play the complete clip. Check both panes, the draft and the absence of real data, permission prompts, terminal output and personal details. A valid container alone cannot prove this.

The [encoder](../scripts/readme-media/encode.sh) strips audio and source metadata, writes H.264 MP4 with fast start, and produces a small looping GIF and PNG stills. It checks the duration and scene change and rejects images of 500,000 bytes or more and clips of 2,000,000 bytes or more. For a manual refresh copy only `desktop.png`, `desktop.mp4` and `desktop.gif` from the output into `docs/readme-media/`. Keep raw captures, logs and credentials out of Git.
