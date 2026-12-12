#!/usr/bin/env python3
"""Drive the e2e desktop from an empty profile and an isolated organization.

From desktop-rs on Buildbox, after an e2e build, run
python3 slint-app/tests/onboarding.py target/onboarding [locale] [size].
The time is an automated sample render with no human reading time.
"""
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
from threading import Thread
import time
from http.server import ThreadingHTTPServer

from org_console import Fixture, Handler


class Team(Fixture):
    def respond(self, verb, path, token, body):
        if (verb, path) == ("GET", "/team/v1/rooms"):
            assert token == "Bearer test-sky"
            self.calls[verb, "/v1/rooms"] += 1
            return 200, {"rooms": []}
        return super().respond(verb, path, token, body)


def run(out, lang, size):
    out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as temp, socket.socket() as closed, \
            ThreadingHTTPServer(("127.0.0.1", 0), Handler) as team:
        closed.bind(("127.0.0.1", 0))
        team.fixture = Team(Path(temp))
        worker = Thread(target=team.serve_forever)
        worker.start()
        try:
            env = dict(PATH=os.environ["PATH"], HOME=temp, LANG="C.UTF-8",
                       CLARP_TEST_ORG=f"http://127.0.0.1:{team.server_port}/team",
                       CLARP_BASE_URL=f"http://127.0.0.1:{closed.getsockname()[1]}",
                       CLARP_SETTINGS="off", CLARP_KEYRING="off", CLARP_AUDIO_OUTPUT="null",
                       CLARP_HEADLESS_SIZE=size, CLARP_OUTAGE_GRACE_MS="300", CLARP_LANGUAGE=lang)
            started = time.time()
            run = subprocess.run(["dbus-run-session", "--config-file=tests/private-bus.conf", "--",
                                  "target/debug/clarp-slint", "--check", "onboarding", "--out", str(out)],
                                 env=env, capture_output=True, text=True, timeout=70)
            log = run.stdout + run.stderr
            (out / "app.log").write_text(log)
            assert run.returncode == 0 and "E2E_PASS" in run.stdout, log[-1600:]
            elapsed = (out / "sample.png").stat().st_mtime - started
            assert 0 < elapsed < 45, elapsed
            assert not team.fixture.errors, team.fixture.errors
            assert team.fixture.calls["POST", "/v1/auth/join"] == 1
            assert team.fixture.calls["GET", "/v1/rooms"] == 1
            assert not team.fixture.writes
            print(f"ok  {lang} {size} launch to sample {elapsed:.2f} s, one join, rooms loaded")
        finally:
            team.shutdown()
            worker.join()
    subprocess.run(["bash", "slint-app/tests/check.sh", "first-draft", str(out / "draft")],
                   env={**os.environ, "CLARP_LANGUAGE": lang, "CLARP_HEADLESS_SIZE": size}, check=True)


if __name__ == "__main__":
    run(Path(sys.argv[1]).resolve(), sys.argv[2] if len(sys.argv) > 2 else "en",
        sys.argv[3] if len(sys.argv) > 3 else "1280x800")
