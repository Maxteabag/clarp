#!/usr/bin/env bash
# Called by check.sh from desktop-rs. The standalone manager has no chat
# engine. Give it a catalog helper so it must exercise the real dispatch.
set -euo pipefail
out=$(realpath -m "$1")
scratch=$(mktemp -d /var/tmp/pod-preview-check.XXXXXX)
trap 'rm -rf -- "$scratch"' EXIT
export HOME="$scratch/home" XDG_RUNTIME_DIR="$scratch/run"
export XDG_CONFIG_HOME="$scratch/config" XDG_CACHE_HOME="$scratch/cache"
export XDG_DATA_HOME="$scratch/data" XDG_STATE_HOME="$scratch/state"
export CLARP_SETTINGS=off CLARP_KEYRING=off CLARP_TEST_SHOT="$out/preview-02-manager.png"
unset DISPLAY WAYLAND_DISPLAY XDG_SESSION_ID CLARP_TEST_PREVIEW_FIXTURE
helper="$HOME/.local/lib/clarp-desktop-preview"
mkdir -p "$out" "$helper"
mkdir -m 700 "$XDG_RUNTIME_DIR"
cat > "$helper/auto_update.py" <<'PY'
import json
import sys
from pathlib import Path

assert sys.argv[1:] == ["--catalog"]
(Path.home() / "catalog-requested").touch(exist_ok=False)
print(json.dumps({"current": "new", "latest": "new", "versions": [
    {"hash": "new", "label": "v1.1.3 · abcd1234"},
    {"hash": "old", "label": "v1.1.2 · 1234abcd"},
]}))
PY
timeout 120 dbus-run-session --config-file="$PWD/tests/private-bus.conf" -- \
    "target/${CLARP_CHECK_PROFILE:-debug}/clarp-slint" --preview-versions --headless 2>&1 | tee "$out/app.log"
test -e "$HOME/catalog-requested"
test -s "$CLARP_TEST_SHOT"
grep -q '^ok   the manager lists 2 versions' "$out/app.log"
echo E2E_PASS
