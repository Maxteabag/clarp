"""Loopback Organization fixture for the headless Slint sign-in checks."""

import base64
import hashlib
import http.client
import json
import threading
import urllib.parse
import os
import socket
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

scratch = Path(sys.argv[1])
profile = {
    "id": "test-owner",
    "email": "member@example.org",
    "display_name": "Sample member",
    "role": "org_owner",
    "groups": ["design"],
    "admin_groups": ["design"],
}


def await_marker(name):
    deadline = time.monotonic() + 15
    while not (scratch / name).exists():
        if time.monotonic() >= deadline:
            raise TimeoutError(name)
        time.sleep(0.01)


challenges = {}


def browser(uri, state, attempt):
    # Follow the app's *actual* callback listener on loopback. The
    # authorization page is recorded by the test browser, never fetched.
    u = urllib.parse.urlsplit(uri)
    assert u.scheme == "http" and u.hostname == "127.0.0.1" and u.path == "/callback"

    def redirect(tag):
        conn = http.client.HTTPConnection(u.hostname, u.port, timeout=4)
        try:
            conn.request("GET", f"/callback?code=example%2Bcode&state={tag}")
            return conn.getresponse().status
        finally:
            conn.close()

    await_marker(f"return-{attempt}")
    if attempt == 1 and not (scratch / "unpaired").exists():
        try:
            redirect(state)
        except (ConnectionRefusedError, ConnectionResetError):
            (scratch / "cancelled").touch()
        return
    assert redirect("older") == 400
    assert redirect(state) == 200
    (scratch / f"returned-{attempt}").touch()


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, payload, status=200, *, etag=None):
        data = json.dumps(payload).encode()
        self.send_response(status)
        if etag:
            self.send_header("ETag", etag)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def room_events(self):
        if self.headers.get("Last-Event-ID") == "0":
            (scratch / "empty-cursor").touch()
        if self.headers.get("X-Pod-Room-State") == "1":
            (scratch / "state-requested").touch()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()

        def event(kind, **data):
            payload = json.dumps(dict(room_id="design", **data))
            self.wfile.write(f"event: {kind}\ndata: {payload}\n\n".encode())
            self.wfile.flush()

        event("room-stopped", stopped=False, snapshot=True)
        event("message", id="first", seq=1, body="First row")
        await_marker("pause-room")
        event("room-stopped", stopped=True, stopped_by="other")
        await_marker("resume-room")
        event("room-stopped", stopped=False, stopped_by="other")
        event("message", id="second", seq=2, body="Second row")
        await_marker("room-checked")

    def policy(self):
        if (scratch / "guest").exists() or (scratch / "profile-unavailable").exists():
            (scratch / "unexpected-membership-read").touch()
            return self.reply({}, 403)
        if self.path == "/v1/users":
            return self.reply({"users": [profile]})
        if self.path == "/v1/skills":
            return self.reply({"skills": [{"id": "guide", "name": "Guide", "version": "1"}]})
        if (scratch / "hold-policy").exists() and not (scratch / "policy-requested").exists():
            (scratch / "policy-requested").touch()
            await_marker("return-policy")
            self.reply({"revision": 4, "signature": "sample"}, etag='"r4"')
            (scratch / "policy-returned").touch()
            return
        revision = 5 if (scratch / "hold-policy").exists() else 3
        etag = f'"r{revision}"'
        if self.headers.get("If-None-Match") == etag:
            (scratch / "policy-unchanged").touch()
            self.send_response(304)
            self.send_header("ETag", etag)
            self.end_headers()
            return
        self.reply({"revision": revision, "signature": "sample"}, etag=etag)

    def do_GET(self):
        if self.path in ("/healthz", "/v1/me") and (scratch / "no-assignment").exists():
            with (scratch / "account-reads").open("a") as log:
                print(self.path, file=log)
        if self.path in ("/v1/users", "/v1/skills", "/v1/bundle"):
            return self.policy()
        if self.path == "/v1/rooms":
            return self.reply({"rooms": [{"room_id": "design", "name": "Design", "stopped": False}]})
        if self.path.startswith("/v1/rooms/design/history"):
            return self.reply({"messages": []})
        if self.path == "/v1/rooms/design/events":
            return self.room_events()
        if self.path == "/v1/agents":
            return self.reply({"agents": [{"agent_id": name, "name": name} for name in ("a", "b")]})
        if self.path == "/v1/agents?group_slug=other":
            return self.reply({"agents": [{"agent_id": "c", "name": "Third"}]})
        if self.path == "/v1/artifacts/first":
            (scratch / "first-requested").touch()
            await_marker("send-first")
            self.reply({"id": "first", "content": "earlier"})
            (scratch / "first-sent").touch()
            return
        if self.path == "/v1/artifacts/second":
            return self.reply({"id": "second", "content": "latest"})
        if self.path == "/.well-known/pod-org.json":
            return self.reply({"org_id": "example", "org_name": "Example Studio",
                               "oidc_enabled": True, "managed_mode": True})
        if self.path == "/healthz":
            return self.reply({"ok": True, "org_id": "example", "org_name": "Example Studio"})
        if self.path == "/v1/me":
            if (scratch / "guest").exists():
                return self.reply(dict(profile, role="external_guest", groups=[], admin_groups=[]))
            if (scratch / "profile-unavailable").exists():
                return self.reply({"message": "Profile temporarily unavailable"}, 503)
            if (scratch / "hold-profile").exists():
                (scratch / "profile-requested").touch()
                await_marker("send-profile")
                self.reply(profile)
                (scratch / "profile-sent").touch()
                return
            if self.headers.get("Authorization") == "Bearer superseded":
                return self.reply(dict(profile, id="old-user", display_name="Old profile"))
            return self.reply(profile)
        self.reply({}, 404)

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path == "/v1/invites":
            # The service knows its organization ID, not the public proxy
            # address through which this client signed in.
            return self.reply({"invite_id": "i", "code": "sample",
                               "join_url": "pod://org-join?org_id=example&code=sample"}, 201)
        if self.path == "/v1/agents/a/turns":
            (scratch / "turn-requested").touch()
            await_marker("send-turn")
            self.reply({"agent_id": "a", "turn_id": "one", "attributed_prompt": "example"})
            (scratch / "turn-sent").touch()
            return
        if self.path == "/v1/auth/oidc/start":
            attempt = len(challenges) + 1
            state = f"test-{attempt}"
            assert body["code_challenge_method"] == "S256"
            challenges[state] = body["code_challenge"]
            threading.Thread(target=browser, args=(body["redirect_uri"], state, attempt), daemon=True).start()
            return self.reply({"state": state, "authorization_url": f"https://signin.example.org/{attempt}"})
        if self.path == "/v1/auth/oidc/callback":
            state = body["state"]
            proof = hashlib.sha256(body["code_verifier"].encode()).digest()
            assert base64.urlsafe_b64encode(proof).decode().rstrip("=") == challenges[state]
            assert body["code"] == "example+code"
            with (scratch / "exchanged").open("a") as f:
                print(state, file=f)
            return self.reply({
                "user": profile, "device_id": "sample-desktop",
                "access_token": "sample-access", "refresh_token": "sample-refresh",
            })
        if self.path == "/v1/me/host":
            assert self.headers.get("Authorization") == "Bearer sample-access"
            with (scratch / "assigned").open("a") as f:
                print("assigned", file=f)
            if (scratch / "no-assignment").exists():
                return self.reply({"error": "managed_host_not_assigned", "message": "No matching assignment"}, 404)
            port = (scratch.parent / "port").read_text().strip()
            return self.reply({"host_mode": "managed", "host_name": "Project Host",
                               "org_name": "Example Studio", "host_url": f"http://127.0.0.1:{port}",
                               "session_token": "probe-token"})
        if self.path == "/v1/auth/join" and body.get("code") == "example":
            return self.reply({
                "user": profile, "device_id": "sample-desktop",
                "access_token": "sample-access", "refresh_token": "sample-refresh",
            })
        if self.path == "/v1/auth/refresh" and body.get("refresh_token") == "sample-refresh":
            (scratch / "refresh-requested").touch()
            await_marker("send-refresh")
            self.reply({"access_token": "sample-next", "refresh_token": "sample-later"})
            (scratch / "refresh-sent").touch()
            return
        self.reply({}, 404)


def credential(operation):
    # Never access a real OS credential store. The scratch file only records
    # whether a write is present, and never its contents.
    if not os.environ.get("CLARP_SERVER_URL", "").startswith("org-session:"):
        return
    present = scratch / "present"
    if operation == "store":
        assert json.load(sys.stdin)["access_token"].startswith("sample-")
        (scratch / "store-started").touch()
        await_marker("finish-store")
        present.touch()
        (scratch / "store-finished").touch()
    elif operation == "remove":
        present.unlink(missing_ok=True)
        (scratch / "remove-finished").touch()
    elif operation == "lookup" and (scratch / "old-lookup").exists():
        (scratch / "lookup-started").touch()
        await_marker("finish-lookup")
        print(json.dumps({"access_token": "superseded"}))
        (scratch / "lookup-finished").touch()


if __name__ == "__main__" and len(sys.argv) == 3:
    credential(sys.argv[2])
elif __name__ == "__main__":
    if os.environ.get("CLARP_TEST_FIRST_RUN"):
        # Reserve a local port without accepting connections. A new desktop
        # must reach sign-in when no personal Host has ever answered.
        unpaired = socket.socket()
        unpaired.bind(("127.0.0.1", 0))
        (scratch / "unpaired").write_text(f"http://127.0.0.1:{unpaired.getsockname()[1]}")
    server = ThreadingHTTPServer(("127.0.0.1", 0), Fixture)
    (scratch / "base").write_text(f"http://127.0.0.1:{server.server_port}")
    server.serve_forever()
