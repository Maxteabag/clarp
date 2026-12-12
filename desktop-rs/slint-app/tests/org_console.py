#!/usr/bin/env python3
"""Run the e2e-feature desktop against isolated loopback Host and organization fixtures.

From desktop-rs on the build machine:
    python3 slint-app/tests/org_console.py target/org-check 640x520
    python3 slint-app/tests/org_console.py target/org-wide 1280x800
"""
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import subprocess
import sys
import tempfile
from threading import Thread
import time


def person(key, role):
    return dict(id=key, display_name=key.title(), email=f"{key}@example.test",
                role=role, active=True, groups=["design", "research"], created_at=1,
                managed_host_id="h-" + key, managed_host_name="Blue")


class Fixture:
    def __init__(self, scratch):
        self.scratch = scratch
        self.users = {name: person(name, role) for name, role in [
            ("owner", "org_owner"), ("admin", "org_admin"), ("sky", "member"),
            ("guest", "external_guest"), ("lead", "group_admin")]}
        self.users["guest"].update(active=False, managed_host_name=None, managed_host_id=None)
        self.invites = [
            dict(id=status, email=f"{status}@example.test", display_name=status.title(),
                 role="member", groups=[], expires_at=1, status=status)
            for status in ("expired", "accepted", "revoked")]
        self.budgets = {"sky": dict(user_id="sky", group_slug=None, enforcement="soft",
                                    monthly_usd=10, spent_usd=2, exceeded=False)}
        self.calls = Counter()
        self.errors = []
        self.writes = []
        self.after_offboard = []

    def respond(self, verb, path, token, body):
        assert path.startswith("/team/")
        path = path.removeprefix("/team")
        if self.calls["POST", "/v1/users/sky/offboard"]:
            self.after_offboard.append((verb, path))
        self.calls[verb, path] += 1
        if (verb, path) == ("GET", "/healthz"):
            assert token is None
            return 200, dict(ok=True, org_id="team", org_name="Example team")
        if (verb, path) == ("POST", "/v1/auth/join"):
            assert token is None
            key = body["code"]
            return 200, dict(access_token="test-" + key, device_id="fixture", user=self.users[key])
        assert token and token.startswith("Bearer test-")
        key = token.removeprefix("Bearer test-")
        if (verb, path) == ("POST", "/v1/me/host"):
            assert body == {} and key == "owner" and self.calls[verb, path] == 1
            (self.scratch / "preparing").touch()
            return 503, {"error": "host_preparing"}
        if path == "/v1/me":
            if (self.scratch / "demote").exists() and key == "admin":
                self.users[key]["role"] = "member"
            return 200, self.users[key]
        assert self.users[key]["role"] in ("org_owner", "org_admin")
        if verb != "GET":
            self.writes.append((verb, path, key, body))
        if path == "/v1/users" and verb == "GET":
            return 200, dict(users=list(self.users.values()))
        if path == "/v1/invites" and verb == "GET":
            if self.calls[verb, path] == 1:
                return 503, {}
            if (self.scratch / "hold").exists() and key == "owner":
                (self.scratch / "hold").unlink()
                (self.scratch / "waiting").touch()
                end = time.monotonic() + 30
                while not (self.scratch / "release").exists():
                    assert time.monotonic() < end
                    time.sleep(.02)
                return 200, dict(invites=[dict(self.invites[0], id="stale")])
            if (self.scratch / "deny").exists():
                return 403, {}
            return 200, dict(invites=self.invites)
        if path == "/v1/invites" and verb == "POST":
            assert body == dict(email="new@example.test", display_name="New",
                                role="group_admin", groups=["design", "research"])
            assert self.calls[verb, path] == 1
            self.invites.append(dict(body, id="fresh", status="pending", expires_at=4102444800000))
            return 201, dict(invite_id="fresh", code="once+&", join_url="clarp://org-join?url=old&code=old")
        if path == "/v1/invites/fresh" and verb == "DELETE":
            self.invites[-1]["status"] = "revoked"
            return 204, None
        if path == "/v1/users/sky" and verb == "PATCH":
            assert body in ({"role": "group_admin"}, {"active": False}, {"active": True})
            self.users["sky"].update(body)
            return 200, dict(user=self.users["sky"])
        if path == "/v1/users/sky/offboard" and verb == "POST":
            assert body == {} and self.users["sky"]["active"]
            self.users["sky"].update(active=False, managed_host_id=None, managed_host_name=None)
            # The response does not carry a member. Both lists must be read again.
            self.invites.append(dict(id="withdrawn", email="sky@example.test", display_name="Sky",
                                     role="member", groups=[], expires_at=1, status="revoked"))
            return 200, {"ignored": True}
        if path == "/v1/usage/summary?window=30d" and verb == "GET":
            return 200, dict(rows=[
                dict(user_id="sky", group_slug="design" if i else None,
                     input_units=20, output_units=8, cached_units=3, service=service,
                     cost_usd=0.25, cost_nok=2.5)
                for i, service in enumerate(("llm", "live_voice", "tts", "stt"))])
        if path == "/v1/usage/budgets":
            if verb == "GET":
                return 200, dict(budgets=list(self.budgets.values()))
            assert verb == "PUT"
            assert body in [dict(group_slug="design", monthly_usd=0, enforcement="hard"),
                            dict(user_id="sky", monthly_usd=3.5, enforcement="soft")]
            target = body.get("user_id") or body["group_slug"]
            row = dict(user_id=None, group_slug=None, spent_usd=2, exceeded=body["monthly_usd"] < 2)
            row.update(body)
            self.budgets[target] = row
            return 200, dict(budget=row)
        raise AssertionError((verb, path))

    def verify(self):
        assert not self.errors, self.errors
        assert self.calls["POST", "/v1/invites"] == 1
        assert self.calls["POST", "/v1/me/host"] == 1
        assert self.calls["DELETE", "/v1/invites/fresh"] == 1
        assert self.calls["PUT", "/v1/usage/budgets"] == 2
        assert self.calls["PATCH", "/v1/users/sky"] == 3
        assert self.calls["POST", "/v1/users/sky/offboard"] == 1
        assert self.after_offboard[:2] == [("GET", "/v1/users"), ("GET", "/v1/invites")]
        assert len(self.writes) == 8 and all(w[2] == "owner" for w in self.writes)
        assert not self.users["sky"]["active"] and self.users["sky"]["role"] == "group_admin"
        assert self.budgets["sky"]["monthly_usd"] == 3.5
        assert self.budgets["design"]["monthly_usd"] == 0
        assert (self.scratch / "released").is_file()
        print("ok  authenticated mutations, no duplicate invite or unintended writes")


class Handler(BaseHTTPRequestHandler):
    def request_fixture(self):
        fixture = self.server.fixture
        try:
            data = self.rfile.read(int(self.headers.get("Content-Length", 0)))
            body = json.loads(data) if data else None
            code, result = fixture.respond(self.command, self.path, self.headers.get("Authorization"), body)
        except Exception as exc:
            fixture.errors.append((self.command, self.path, repr(exc)))
            code, result = 500, {}
        payload = json.dumps(result).encode() if result is not None else b""
        delayed = bool(result and result.get("invites") and result["invites"][0]["id"] == "stale")
        try:
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
        except (BrokenPipeError, ConnectionResetError):
            if not delayed:
                raise
        finally:
            if delayed:
                (fixture.scratch / "released").touch()

    do_GET = do_PATCH = do_DELETE = do_PUT = do_POST = request_fixture


def run(scratch, out, size):
    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        server.fixture = Fixture(scratch)
        worker = Thread(target=server.serve_forever)
        worker.start()
        try:
            wrapper = scratch / "checked"
            wrapper.write_text(
                '#!/bin/sh\n"$@"\nrc=$?\necho "$rc" > "$CLARP_ORG_CONTROL/exit"\nexit "$rc"\n'
            )
            wrapper.chmod(0o700)
            env = dict(CLARP_CHECK_WRAP=str(wrapper), PATH="/usr/local/bin:/usr/bin:/bin", HOME=str(scratch), LANG="C.UTF-8",
                       CLARP_TEST_ORG=f"http://127.0.0.1:{server.server_port}/team",
                       CLARP_ORG_CONTROL=str(scratch), CLARP_HEADLESS_SIZE=size, CLARP_LANGUAGE="en")
            result = subprocess.run(["bash", "slint-app/tests/check.sh", "org-console", str(out)], env=env)
            status = (scratch / "exit").read_text().strip()
            print("desktop exit", status)
            assert result.returncode == 0 and status == "0", (result.returncode, status, server.fixture.errors)
            server.fixture.verify()
        finally:
            server.shutdown()
            worker.join()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as root:
        run(Path(root), Path(sys.argv[1]).resolve(), sys.argv[2])
