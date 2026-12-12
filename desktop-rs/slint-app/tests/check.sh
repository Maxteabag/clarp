#!/usr/bin/env bash
# A headless behaviour check of the Slint app against the fake Host (no
# display, private bus, scratch config): slint-app/tests/check.sh NAME [OUT]
set -uo pipefail
cd "$(dirname "$0")/../.."
# pair runs the command line, not the window (and runs on macOS too).
[ "$1" = pair ] && exec slint-app/tests/pair-check.sh "${2:-slint-app/docs/checks/pair}"
# screens-LANG: the main screens in one language, for translation review.
case $1 in screens-*) exec slint-app/tests/screens.sh "${1#screens-}" "${2:-slint-app/docs/checks/$1}" ;; esac
# Use the same viewer driver and assertions in each shipped language.
case $1 in codeblocks-en|codeblocks-nb|codeblocks-zh-Hans|codeblocks-hi|codeblocks-es|codeblocks-fr)
    export CLARP_LANGUAGE="${1#codeblocks-}"
    set -- codeblocks "${2:-slint-app/docs/checks/$1}"
esac
name=$1; out=$(realpath -m "${2:-slint-app/docs/checks}"); mkdir -p "$out"
case $name in
    themes)
        # run_stages gives each theme 15 seconds for both captures. Allow
        # another minute for launch and the three setup stages, keeping
        # the usual two-minute limit as a floor for individual theme shots.
        limit=$(/usr/bin/python3 - <<'PY'
import json, os
from pathlib import Path
selection = os.environ.get("CLARP_CHECK_THEMES")
if selection:
    count = len(selection.split(","))
else:
    catalogs = ("core/src/reading_themes.json", "core/src/personalities.json")
    count = sum(len(json.loads(Path(path).read_bytes())) for path in catalogs)
print(max(120, 60 + 15 * count))
PY
        ) || exit 1
        ;;
    artifacts|artifact-open|scroll-jump|live|row-overlap|frame-budget) limit=300 ;;
    artifact-keys|scrollbar) limit=600 ;;
    *) limit=120 ;;
esac
# desktop reports presence, which needs an unlocked login session: its own,
# not the machine's (a CI runner has none).
[ "$name" = desktop ] && export CLARP_TEST_LOGIN=unlocked
# notify-daemon sends popups over D-Bus to its own slow daemon on the
# private bus, not into the notification log.
[[ "$name" == notify-daemon || "$name" == notify-restart ]] && export CLARP_TEST_NOTIFY_DAEMON=1
# The null sink "plays" a clip this long, so a check can pause it.
case $name in artifacts|artifact-keys) export CLARP_TEST_SILENT_CLIP_MS=4000 ;; esac
# roster-stale lets a slow snapshot time out in 1.5 s, not a minute.
[ "$name" = roster-stale ] && export CLARP_SNAPSHOT_TIMEOUT_MS=1500
# A peer that goes away shows as unreachable after the outage grace (15 s).
[[ "$name" = all-hosts || "$name" = host-down ]] && export CLARP_OUTAGE_GRACE_MS=1500
scratch=$(mktemp -d /var/tmp/clarp-slint-check.XXXXXX)
trap 'kill "$host" ${third_party:-} 2>/dev/null; wait "$host" ${third_party:-} 2>/dev/null; rm -rf "$scratch"' EXIT
host_args=(); [ "$name" = startup ] && host_args=(--roster 100)
# frame-budget: a real fleet on a laptop's panel (2400x1500 px).
# explorer: a fleet longer than the explorer shows.
[ "$name" = explorer ] && host_args=(--roster 180)
[ "$name" = frame-budget ] && { host_args=(--roster 180); export CLARP_HEADLESS_SIZE=1600x1000@1.5; }
cp slint-app/docs/screens/markdown-paper.png "$scratch/photo.png"
# The "microphone": a second of tone, never the user's device.
/usr/bin/python3 -c "import math,struct,wave,sys; w=wave.open(sys.argv[1],'wb'); w.setnchannels(1); w.setsampwidth(2); w.setframerate(16000); w.writeframes(b''.join(struct.pack('<h',int(8000*math.sin(i/8))) for i in range(16000))); w.close()" "$scratch/voice.wav"
mkdir -p "$scratch/home" && mkdir -m 700 "$scratch/run"
# The video is long enough for a five-second seek without hitting EOF.
# A separate audio clip gives us time to observe playback and pause it.
if [[ "$name" == playback || "$name" == playback-audio ]]; then
    ffmpeg -loglevel error -y -f lavfi -i sine=frequency=660:sample_rate=48000 -t 6 "$scratch/audio.mp3" || exit 1
    export CLARP_TEST_AUDIO="$scratch/audio.mp3"
    if [ "$name" = playback ]; then
        ffmpeg -loglevel error -y -f lavfi -i testsrc2=size=320x240:rate=25 -f lavfi -i sine=frequency=440:sample_rate=48000 \
            -t 12 -c:v libx264 -profile:v high -pix_fmt yuv420p -c:a aac -b:a 96k -movflags +faststart "$scratch/clip.mp4" || exit 1
        export CLARP_TEST_VIDEO="$scratch/clip.mp4" CLARP_TEST_VIDEO_SOUND_FILE="$out/playback-sound.wav"
    fi
fi
# The terminal launcher an agent terminal needs (and a CLI); never run,
# since CLARP_TEST_TERMINAL_LOG records the launch instead.
mkdir -p "$scratch/bin"
for program in claude xdg-terminal-exec; do printf '#!/bin/sh\nexit 1\n' > "$scratch/bin/$program"; chmod +x "$scratch/bin/$program"; done
# artifact-open opens pages for real, in a fake default browser that
# fetches the page as a browser would, then logs its pid and arguments.
open_log="$scratch/urls"
if [ "$name" = artifact-open ]; then
    open_log=""
    export CLARP_TEST_BROWSER_LOG="$scratch/browser.log"
    printf '#!/bin/sh\necho fake-browser.desktop\n' > "$scratch/bin/xdg-settings"
    # The "third-party" web: every *.example.com name, over HTTPS with a
    # throwaway certificate; it logs each request's headers.
    export CLARP_TEST_THIRD_PARTY_LOG="$scratch/third-party.log"
    openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=example.com -addext "subjectAltName=DNS:*.example.com" \
        -keyout "$scratch/tp-key.pem" -out "$scratch/tp-cert.pem" 2>/dev/null
    cat > "$scratch/third_party.py" <<'PY'
import http.server, json, ssl, sys
class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args): pass
    def do_GET(self):
        with open(sys.argv[1], "a") as log:
            log.write(json.dumps({"path": self.path, "headers": dict(self.headers.items())}) + "\n")
        body = b"window.chart = 1" if self.path.startswith("/chart.js") else b"42"
        self.send_response(200)
        self.send_header("Access-Control-Allow-Origin", "*")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(sys.argv[2], sys.argv[3])
server.socket = context.wrap_socket(server.socket, server_side=True)
open(sys.argv[4], "w").write(str(server.server_address[1]))
server.serve_forever()
PY
    /usr/bin/python3 "$scratch/third_party.py" "$CLARP_TEST_THIRD_PARTY_LOG" "$scratch/tp-cert.pem" "$scratch/tp-key.pem" "$scratch/tp-port" &
    third_party=$!
    for _ in $(seq 50); do [ -s "$scratch/tp-port" ] && break; sleep 0.1; done
    export CLARP_TEST_THIRD_PARTY_PORT=$(cat "$scratch/tp-port")
    export CLARP_TEST_CHROME=$(command -v google-chrome-stable || command -v google-chrome || command -v chromium || true)
    cat > "$scratch/bin/google-chrome-stable" <<'SH'
#!/bin/sh
for url; do :; done
page="$CLARP_TEST_BROWSER_LOG.page$$"
/usr/bin/python3 -c 'import sys, urllib.request as u
r = u.build_opener(u.ProxyHandler({})).open(sys.argv[1], timeout=5)
open(sys.argv[2], "w").write("HTTP/1.1 %d\r\n%s\r\n%s" % (r.status, r.headers, r.read().decode()))' "$url" "$page"
# A page that reaches the third-party web is also rendered by a real,
# headless Chrome (its own profile), *.example.com pointing at the fake web.
if grep -q 'chart.js?from=' "$page" && [ -n "$CLARP_TEST_CHROME" ]; then
    timeout 30 "$CLARP_TEST_CHROME" --headless=new --no-sandbox --disable-gpu --no-first-run \
        --user-data-dir="$page.profile" --ignore-certificate-errors \
        --host-resolver-rules="MAP *.example.com 127.0.0.1:$CLARP_TEST_THIRD_PARTY_PORT" \
        --virtual-time-budget=4000 --dump-dom "$url" > "$page.dom" 2> "$page.chrome-log"
fi
echo "$$ $*" >> "$CLARP_TEST_BROWSER_LOG"
SH
    # Links go to the opener: a fake one logs what it was handed.
    export CLARP_TEST_OPENER_LOG="$scratch/opener.log"
    printf '#!/bin/sh\necho "$*" >> "$CLARP_TEST_OPENER_LOG"\n' > "$scratch/bin/xdg-open"
    chmod +x "$scratch/bin/xdg-settings" "$scratch/bin/google-chrome-stable" "$scratch/bin/xdg-open"
    mkdir -p "$scratch/d/applications"
    printf '[Desktop Entry]\nName=Fake browser\nExec=%s --ozone-platform=wayland %%U\n' "$scratch/bin/google-chrome-stable" > "$scratch/d/applications/fake-browser.desktop"
fi
fixture=tests/fake_host.py
if [ "$name" = tiers ]; then
    fixture=tests/tier_host.py
    name=composer-buttons
    export CLARP_TEST_TIERS=1
fi
/usr/bin/python3 "$fixture" --port-file "$scratch/port" --log "$scratch/host.log" "${host_args[@]}" &
host=$!
for _ in $(seq 300); do
    [ -s "$scratch/port" ] && break
    kill -0 "$host" 2>/dev/null || break
    sleep 0.1
done
if [ ! -s "$scratch/port" ]; then
    echo "FAIL fake Host did not publish its listening port" >&2
    exit 1
fi
# all-hosts: a second paired Host, read beside the first.
if [ "$name" = all-hosts ]; then
    /usr/bin/python3 tests/fake_host.py --port-file "$scratch/peer-port" --log "$scratch/peer.log" --peer &
    third_party=$!
    for _ in $(seq 50); do [ -s "$scratch/peer-port" ] && break; sleep 0.1; done
    export CLARP_TEST_PEER_URL="http://127.0.0.1:$(cat "$scratch/peer-port")" CLARP_TEST_PEER_LOG="$scratch/peer.log" CLARP_PEER_TOKEN=cld_probe_paired_device
fi
# A check runs the app once; startup runs it twice, with an empty portrait
# cache and then with the one the first run filled (a usual launch).
# CLARP_CHECK_PROFILE=release runs the release build.
# CLARP_CHECK_WRAP runs the app under a command (perf record ... --).
wrap=(); [ -n "${CLARP_CHECK_WRAP:-}" ] && read -ra wrap <<< "$CLARP_CHECK_WRAP"
passes=(once); [ "$name" = startup ] && passes=(cold warm)
# Restart with the same scratch settings to verify the saved bindings,
# font or Studio theme. Most checks keep settings in memory.
settings=off; case $name in keymap|fonts|theme-studio) passes=(once restart); settings="$scratch/settings.json" ;; esac
# customize edits its settings file by hand, as a person would.
[ "$name" = customize ] && settings="$scratch/settings.json"
# chat-zoom zooms, then starts again (restart) to find the zoom kept.
[ "$name" = chat-zoom ] && { passes=(once restart); settings="$scratch/settings.json"; }
# form-events runs it twice too: what the first run queued is delivered by
# the second (the scratch data folder and the fake Host outlive the app).
[ "$name" = form-events ] && passes=(first second)
expected=E2E_PASS
if [ "$name" = notify-restart ]; then
    # The wrapper keeps one private bus alive across two app processes.
    expected=$'E2E_PASS\nE2E_PASS'
    export CLARP_RESTART_LOG="$scratch/daemon.jsonl" CLARP_TRANSCRIPT_CACHE="$scratch/d/notification-cache"
    wrap=(/usr/bin/python3 "$PWD/slint-app/tests/restart-notifications.py" "${wrap[@]}")
fi
failed=0
logs=()
for pass in "${passes[@]}"; do
    [ "$pass" = once ] || echo "perf pass: $pass"
    log="$scratch/$pass.log"
    logs+=("$log")
    CLARP_EXPLORER_FAILURE_OUT="$out" CLARP_CHECK_PASS=$pass env -u WAYLAND_DISPLAY -u DISPLAY -u XDG_SESSION_ID CLARP_BASE_URL="http://127.0.0.1:$(cat "$scratch/port")" CLARP_TOKEN=probe-token CLARP_SETTINGS="$settings" \
        HOME="$scratch/home" XDG_RUNTIME_DIR="$scratch/run" \
        XDG_CONFIG_HOME="$scratch/c" XDG_CACHE_HOME="$scratch/k" XDG_DATA_HOME="$scratch/d" XDG_STATE_HOME="$scratch/s" \
        CLARP_AUDIO_OUTPUT=null CLARP_AUDIO_INPUT="file:$scratch/voice.wav" CLARP_KEYRING=off \
        CLARP_TEST_OPEN_URL="$open_log" CLARP_TEST_HOST_LOG="$scratch/host.log" \
        CLARP_TEST_ATTACH_FILE="$scratch/photo.png" CLARP_TEST_NOTIFY_LOG="$scratch/notifications" \
        CLARP_TEST_FOREGROUND=1 CLARP_TEST_CLIPBOARD="$scratch/clipboard" \
        CLARP_TEST_TERMINAL_LOG="$scratch/terminal.jsonl" PATH="$scratch/bin:$PATH" \
        timeout "$limit" dbus-run-session --config-file="$PWD/tests/private-bus.conf" -- \
        "${wrap[@]}" "target/${CLARP_CHECK_PROFILE:-debug}/clarp-slint" --check "$name" --out "$out" 2>&1 | tee "$log" | grep -E "^(ok|FAIL|E2E|perf)|panicked"
    pipeline=("${PIPESTATUS[@]}")
    # A restart must pass on its own. A crash after printing E2E_PASS
    # still fails the check, as does a missing, extra or failed verdict.
    if ! verdict=$(grep -E '^E2E_(PASS|FAIL)' "$log") || [[ $verdict != "$expected" ]] ||
        (( pipeline[0] || pipeline[1] || pipeline[2] )); then
        printf 'FAIL %s (%s) process=%s tee=%s filter=%s verdict=%q\n' "$name" "$pass" "${pipeline[@]}" "$verdict" >&2
        failed=1
    fi
done
# The app's whole log beside the shots, to read when a stage times out.
cat "${logs[@]}" > "$out/app.log" || exit 1
# What the fake Host was asked, and when.
cp "$scratch/host.log" "$out/host.log" 2>/dev/null
# artifact-open: what the third-party web saw, and what Chrome rendered.
[ -f "$scratch/third-party.log" ] && cp "$scratch/third-party.log" "$scratch"/browser.log.page*.dom "$out/" 2>/dev/null
if [ "$name" = notify-restart ]; then
    cp "$CLARP_RESTART_LOG" "$out/daemon.jsonl"
fi
exit "$failed"
