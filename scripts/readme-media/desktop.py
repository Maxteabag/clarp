#!/usr/bin/env python3
"""Film the release desktop against a loopback-only, scripted storefront project."""

import argparse
from datetime import datetime, timezone
import json
import os
import select
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
from urllib.parse import parse_qs, urlsplit

ROOT = Path(__file__).resolve().parents[2]
TESTS = ROOT / "desktop-rs/tests"
sys.path.insert(0, str(TESTS))
import fake_host as demo

WIDTH, HEIGHT = 1360, 820


def storefront():
    # A standalone instance of the desktop protocol fixture. No saved accounts.
    demo.host_name = "Storefront"
    demo.agents.clear()
    demo.turns.clear()
    demo.attention.clear()
    demo.teams.clear()
    demo.turn_queue.clear()
    demo.artifacts.clear()
    today = datetime.now(timezone.utc).replace(hour=9, minute=41, second=0, microsecond=0)

    def chat(name, backend, *messages):
        session = name.lower()
        index = len(demo.agents)
        demo.agents.append(dict(
            session=session, agent_id=f"agent-{index}", persona=name, backend=backend,
            latest_state="idle", alive=True, focused=index == 0, cwd="~/Projects/storefront",
            last_activity=int(today.timestamp() * 1000) - 12 * index * 60000,
            conversation_id="chat-" + session, head_revision=len(messages),
            avatar_url=f"/static/avatars/{session}.png", last_message=messages[-1],
        ))
        demo.turns[session] = [
            dict(id=f"{session}-{i}", revision=i, timestamp=f"{today.date()}T09:{20+i*4:02d}:00Z",
                 role="assistant" if (len(messages) - i) % 2 == 0 else "user", text=text)
            for i, text in enumerate(messages, 1)
        ]

    chat("Mike", "claude",
         "Checkout fails about one time in five. Can you reproduce it?",
         "I caught it on the fourth run. A slow price lookup lets the coupon land before the cart has a total.",
         "Fix it and show me how you checked the slow path.",
         "## Checkout is green\n\nI moved the coupon calculation after the price lookup. "
         "The cart now applies the discount exactly once, even when a retry arrives.\n\n"
         "- Added a regression test that delays the price response\n"
         "- Replayed the failing checkout **20 times** with no failures\n\n"
         "The patch is ready for review in `cartReducer.ts`.")
    chat("Nova", "codex",
         "What would you check before shipping Mike’s patch?",
         "## One more case\n\nA shopper can clear the cart while the price request is in flight. "
         "I’ll check that a late response leaves the empty cart alone.",
         "Run that against the patch.",
         "The cart stayed empty in all 10 runs. I added the case to `checkout.test.ts`. "
         "Both checkout tests pass.")
    chat("Arnold", "grok", "Watching the nightly build. I’ll flag the first failure.")
    chat("Bella", "agy-acp", "The mobile checkout walkthrough is ready.")
    chat("Cipher", "opencode", "No duplicate orders in the retry logs.")


def run(*args, timeout=30):
    return subprocess.check_output(args, text=True, timeout=timeout).strip()


def capture(binary, out):
    storefront()
    loaded = {name: threading.Event() for name in ("mike", "nova")}

    class StorefrontHandler(demo.Handler):
        def do_GET(self):
            url = urlsplit(self.path)
            if url.path == "/agent-conversations" and self.authorized():
                # The test fixture's default rooms belong to a different roster.
                return self.reply(200, {"conversations": []})
            super().do_GET()
            if url.path == "/log" and self.authorized():
                name = parse_qs(url.query).get("session", [""])[0]
                if name in loaded:
                    loaded[name].set()

    with tempfile.TemporaryDirectory() as work, demo.Server(("127.0.0.1", 0), StorefrontHandler) as server:
        home = Path(work)
        demo.log_path = home / "requests.jsonl"
        threading.Thread(target=server.serve_forever, daemon=True).start()
        settings = home / "settings.json"
        settings.write_text(json.dumps({"appearance/uiScale": 1.2, "layout/explorerWidth": 272,
                                        "appearance/shortcutsVisible": False}))
        env = dict(os.environ, HOME=work, XDG_RUNTIME_DIR=work, CLARP_SETTINGS=str(settings),
                   CLARP_BASE_URL=f"http://127.0.0.1:{server.server_port}", CLARP_TOKEN=demo.TOKEN,
                   CLARP_AUDIO_OUTPUT="null", CLARP_KEYRING="off", SLINT_BACKEND="winit-software",
                   SLINT_SCALE_FACTOR="1.18")
        app = subprocess.Popen([binary, "--no-new-agent", "--theme", "studio-dark"], env=env)
        try:
            window = run("xdotool", "search", "--sync", "--onlyvisible",
                         "--pid", str(app.pid), timeout=120).splitlines()[0]
            run("xdotool", "windowmove", window, "0", "0", "windowsize", window, str(WIDTH), str(HEIGHT),
                "windowfocus", window, "mousemove", "0", "0")
            if not loaded["mike"].wait(10):
                raise RuntimeError("Mike's demo transcript did not load")
            time.sleep(1)
            grab = ("ffmpeg", "-v", "error", "-y", "-f", "x11grab", "-draw_mouse", "0",
                    "-video_size", f"{WIDTH}x{HEIGHT}", "-framerate", "24", "-i", os.environ["DISPLAY"])
            # A fixed take with one real split, a second chat and an unsent draft.
            movie = out / "desktop.mov"
            with subprocess.Popen([*grab, "-progress", "pipe:1", "-t", "8", "-c:v", "libx264",
                                   "-preset", "ultrafast", "-crf", "12", movie],
                                  stdout=subprocess.PIPE) as recorder:
                if not select.select([recorder.stdout], [], [], 60)[0] or not recorder.stdout.readline():
                    raise RuntimeError("No desktop frames received")
                time.sleep(1.2)
                run("xdotool", "key", "ctrl+alt+v")
                time.sleep(0.5)
                # Second sidebar row in this fixed Xvfb viewport.
                run("xdotool", "mousemove", "140", "317", "click", "1", "mousemove", "0", "0")
                if not loaded["nova"].wait(3):
                    raise RuntimeError("Nova's review did not open")
                time.sleep(0.7)
                run("xdotool", "type", "--delay", "50", "What if two tabs share a cart?")
                if recorder.poll() is not None or app.poll() is not None:
                    raise RuntimeError("The desktop take ended before the draft")
                if recorder.wait(timeout=60) != 0:
                    raise RuntimeError("Desktop recording failed")
            run(*grab, "-frames:v", "1", out / "desktop.png", timeout=60)
        finally:
            app.terminate()
            app.wait(timeout=10)
            server.shutdown()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    # Always use a new display, session bus and HOME, even when called from a desktop.
    subprocess.run([
        "xvfb-run", "-a", "-s", f"-screen 0 {WIDTH}x{HEIGHT}x24",
        "dbus-run-session", "--config-file=" + str(TESTS / "private-bus.conf"), "--",
        sys.executable, "-c", "import desktop, sys; desktop.capture(*map(desktop.Path, sys.argv[1:]))",
        args.binary.resolve(), args.output.resolve()
    ], check=True, cwd=Path(__file__).parent,
       env={"PATH": os.environ["PATH"], "LANG": "C.UTF-8", "TZ": "UTC",
            "LD_LIBRARY_PATH": os.environ.get("LD_LIBRARY_PATH", "")})
