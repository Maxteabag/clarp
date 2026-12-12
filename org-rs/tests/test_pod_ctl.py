"""End-to-end command tests with the real local binaries and throwaway TLS."""
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import secrets
import socket
import ssl
import subprocess
import tempfile
import threading
import time
import unittest

ROOT = Path(__file__).resolve().parents[2]
CLI = ROOT / "scripts/pod-ctl"


class Proxy(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def handle_api(self):
        backend = HTTPConnection("127.0.0.1", self.server.backend, timeout=10)
        try:
            headers = {k: v for k, v in self.headers.items() if k.lower() in ("authorization", "content-type", "if-match")}
            backend.request(self.command, self.path, self.rfile.read(int(self.headers.get("Content-Length", 0))), headers)
            response = backend.getresponse()
            data = response.read()
            if self.command != "GET":
                self.server.writes += 1
            elif self.server.hide_groups and self.server.writes and self.path == "/v1/groups":
                obj = json.loads(data)
                obj["groups"] = []
                data = json.dumps(obj).encode()
            self.send_response(response.status)
            if response.getheader("ETag"):
                self.send_header("ETag", response.getheader("ETag"))
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        finally:
            backend.close()

    do_GET = do_PUT = do_PATCH = do_POST = handle_api


class Control(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.file = self.root / "desired.json"
        cert, key = self.root / "server.crt", self.root / "server.key"
        subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                        "-subj", "/CN=localhost", "-addext", "subjectAltName=IP:127.0.0.1",
                        "-keyout", key, "-out", cert], check=True, capture_output=True)
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(cert, key)
        self.proxy = HTTPServer(("127.0.0.1", 0), Proxy)
        self.addCleanup(self.proxy.server_close)
        self.proxy.socket = tls.wrap_socket(self.proxy.socket, server_side=True)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            self.proxy.backend = sock.getsockname()[1]
        bootstrap = secrets.token_hex(32)
        self.env = {"PATH": str(ROOT / "desktop-rs/target/debug") + ":" + os.environ["PATH"],
                    "SSL_CERT_FILE": str(cert), "POD_ORG_URL": f"https://127.0.0.1:{self.proxy.server_port}"}
        host = subprocess.Popen([ROOT / "org-rs/target/debug/pod-org-host", "serve", "--data", self.root,
                                 "--listen", f"127.0.0.1:{self.proxy.backend}"],
                                env=dict(self.env, POD_ORG_BOOTSTRAP_TOKEN=bootstrap), stdout=subprocess.DEVNULL)
        self.addCleanup(host.wait, 10)
        self.addCleanup(host.terminate)
        for _ in range(100):
            try:
                with socket.create_connection(("127.0.0.1", self.proxy.backend)):
                    break
            except OSError:
                time.sleep(0.03)
        owner = self.api("auth/bootstrap", dict(bootstrap_token=bootstrap, device_name="test",
                         email="owner@example.invalid", display_name="Owner"))
        self.env["POD_ORG_TOKEN"] = owner["access_token"]
        self.owner = owner["user"]["id"]
        self.proxy.hide_groups = False
        self.proxy.writes = 0
        thread = threading.Thread(target=self.proxy.serve_forever, args=(0.05,))
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(self.proxy.shutdown)

    def api(self, path, body, token=None):
        client = HTTPConnection("127.0.0.1", self.proxy.backend, timeout=10)
        try:
            headers = {"Content-Type": "application/json"}
            if token:
                headers["Authorization"] = "Bearer " + token
            client.request("POST", "/v1/" + path, json.dumps(body), headers)
            response = client.getresponse()
            self.assertIn(response.status, (200, 201))
            return json.loads(response.read())
        finally:
            client.close()

    def ctl(self, *args, ok=True):
        cmd = subprocess.run([CLI, *args, "--json"], env=self.env, capture_output=True, text=True, timeout=30)
        self.assertNotIn(self.env["POD_ORG_TOKEN"], cmd.stdout + cmd.stderr)
        self.assertNotIn("pod://org-join", cmd.stdout + cmd.stderr)
        self.assertEqual(cmd.returncode, 0 if ok else 1, cmd.stdout + cmd.stderr)
        return json.loads(cmd.stdout)

    def test_apply_and_feedback(self):
        invite = self.api("invites", dict(email="member@example.invalid", display_name="Member"), self.env["POD_ORG_TOKEN"])
        member = self.api("auth/join", dict(code=invite["code"], device_name="test"))
        doc = {"schema": "pod.apply/1", "groups": [{"slug": "pilot", "name": "Pilot"}],
               "members": [{"id": member["user"]["id"], "role": "group_admin"}],
               "invites": [{"email": "second@example.invalid", "display_name": "Second", "groups": ["pilot"]}],
               "tiers": {"managed_mode": True, "gateway_url": "https://org.example.org",
                         "profiles": [{"id": "europe", "label": "Europe", "default": True}]},
               "budgets": [{"group_slug": "pilot", "monthly_usd": 5.125001, "enforcement": "soft"}],
               "skills": [{"scope": "org", "version": "1", "name": "starter", "content": "# Example"}],
               "mcps": [{"id": "sample", "scope": "org", "name": "Example", "auth_mode": "none",
                         "url": "https://mcp.example.org/mcp", "allowed_tools": ["search"]}]}
        self.file.write_text(json.dumps(doc))
        args = ("apply", "-f", self.file, "--invite-dir", self.root)
        preview = self.ctl(*args, "--dry-run")
        self.assertEqual(self.proxy.writes, 0)
        self.assertEqual(len(preview["operations"]), 7)
        applied = self.ctl(*args)
        self.assertEqual(self.proxy.writes, 7)
        self.assertTrue(all(op["verified"] for op in applied["operations"]))
        self.assertEqual(len(list(self.root.glob("inv_*"))), 1)
        self.assertEqual(self.ctl(*args)["revision"], applied["revision"])
        self.assertEqual(self.proxy.writes, 7)
        self.file.write_text(json.dumps(dict(doc, etag=preview["etag"])))
        self.assertEqual(self.ctl(*args, ok=False)["error"], "stale_etag")
        self.assertTrue(self.ctl("compliance-snapshot")["audit_chain"]["ok"])
        device = self.api("auth/device/start", {"host_name": "test"})
        self.api("auth/device/approve", {"user_code": device["user_code"]}, self.env["POD_ORG_TOKEN"])
        token = self.api("auth/device/poll", {"device_code": device["device_code"]})["host_token"]
        self.api("usage/events", dict(event_id="e1", user_id=self.owner, service="llm", input_units=10,
                 output_units=1, cached_units=0, cost_usd=0.110001, cost_nok=1.252501), token)
        self.assertEqual(self.ctl("feedback-events")["events"][0]["event_id"], "e1")
        feedback = ("value-feedback", "--event-id", "e1", "--minutes-saved", "90")
        self.assertFalse(self.ctl(*feedback)["duplicate"])
        self.assertTrue(self.ctl(*feedback)["duplicate"])
        row, = self.ctl("roi")["rows"]
        self.assertEqual((row["cost_usd"], row["cost_nok"], row["hours_saved"]), (0.110001, 1.252501, 1.5))

    def test_invalid_late_resource_does_not_leave_an_earlier_write(self):
        self.file.write_text('{"schema":"pod.apply/1","groups":[{"slug":"a","name":"First"}],'
                             '"budgets":[{"group_slug":"a","monthly_usd":1.00000000000000000001,'
                             '"enforcement":"hard"}]}')
        error = self.ctl("apply", "-f", self.file, ok=False)
        self.assertEqual(error["error"], "invalid_budget")
        self.assertEqual(self.proxy.writes, 0)

    def test_failed_readback_stops_plan(self):
        self.proxy.hide_groups = True
        self.file.write_text(json.dumps({"schema": "pod.apply/1", "groups": [
            {"slug": "a", "name": "First"}, {"slug": "b", "name": "Second"}]}))
        self.assertEqual(self.ctl("apply", "-f", self.file, ok=False)["error"], "readback_mismatch")
        self.assertEqual(self.proxy.writes, 1)

    def test_portable_preferences(self):
        settings = self.root / "settings.json"
        settings.write_text('{"connection/token":"local-only"}')
        schema = self.ctl("settings-schema")
        key = next(k for k, v in schema["properties"].items() if v.get("type") == "boolean")
        desired = {"clarpSettingsVersion": 1, key: True}
        self.file.write_text(json.dumps(desired))
        args = ("settings-import", "--settings", settings, "-f", self.file)
        self.assertTrue(self.ctl(*args, "--dry-run")["changed"])
        self.assertNotIn(key, json.loads(settings.read_text()))
        self.assertTrue(self.ctl(*args)["verified"])
        self.assertFalse(self.ctl(*args)["changed"])
        self.assertEqual(self.ctl("settings-export", "--settings", settings), desired)
        self.file.write_text('{"clarpSettingsVersion":1,"credentials/command":"bad"}')
        self.ctl(*args, ok=False)
        self.assertEqual(json.loads(settings.read_text())["connection/token"], "local-only")


if __name__ == "__main__":
    unittest.main()
