"""Exercise the public executable, including the browser callback and MCP pipes.

Only a loopback API fixture and a disposable HOME are used. No Host, provider,
agent program or real credential is needed.
"""

import hashlib
import http.client
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import select
import shlex
import shutil
import subprocess
import tempfile
import threading
import unittest
from urllib.parse import urlencode, urlsplit


ROOT = Path(__file__).resolve().parents[3]
CLI = ROOT / "server-rs/tools/pod-connectors"
CONFIG = {"id": "notes", "name": "Notes", "url": "https://notes.example/mcp",
          "client_id": "public", "scopes": ["read", "write"], "read_only_tools": ["lookup"],
          "require_approval_for_writes": True}
ROW = {**CONFIG, "connected": True, "expires_at": 1893456000}
DETAIL = {**ROW, "tools": ["lookup", "save"], "granted_scopes": ["read"]}
TOOLS = {"tools": [{"name": "lookup", "inputSchema": {
    "type": "object", "properties": {"code": {"type": "string"}}}}]}
RESULT = {"content": [{"type": "text", "text": "line one\nline two"}],
          "structuredContent": {"code": "receipt"}, "isError": False}
PENDING = {"status": "approval_required", "approval_id": "approval-7"}


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def handle_api(self):
        raw = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        body = json.loads(raw) if raw else None
        self.server.calls.append((self.command, self.path, body, self.headers))
        status, value = self.answer(body)
        self.send_response(status)
        if status == 302:
            self.send_header("Location", "/unexpected-redirect")
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        try:
            self.wfile.write(value if isinstance(value, bytes) else json.dumps(value).encode())
        except ConnectionError:
            # The CLI can close as soon as it knows a reply was refused.
            pass

    do_GET = do_DELETE = do_PUT = do_POST = handle_api

    def answer(self, body):
        if self.server.override:
            return self.server.override
        if self.path.endswith("/connectors"):
            return 200, {"connectors": [] if self.server.removed else [ROW], "can_manage": True}
        if self.path.endswith("/audit"):
            return 200, {"events": [{"tool": "save", "token": "private", "code": "private"}]}
        if self.path.endswith("/connect"):
            state = f"private+state &{len(self.server.calls)}"
            query = urlencode({"redirect_uri": body["redirect_uri"], "state": state})
            return 200, {"authorization_url": "https://signin.example/auth?" + query, "state": state,
                         "code_verifier": "private-verifier"}
        if self.path.endswith("/callback"):
            return 200, {"connected": True, "code": body["code"], "state": body["state"],
                         "refresh_token": "private-refresh", "access_token": "private-access"}
        if self.path.endswith("/tools"):
            return 200, TOOLS
        if self.path.endswith("/call"):
            if body["name"] == "save":
                if "approval_id" not in body:
                    return 200, PENDING
                if not self.server.approved or body["approval_id"] != PENDING["approval_id"]:
                    return 403, {"message": "private refusal"}
            return 200, RESULT
        if self.command == "DELETE":
            if self.server.removed:
                return 404, {}
            self.server.removed = True
        if self.command == "GET":
            return 200, DETAIL
        return 200, {"ok": True}


class Connectors(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.api = HTTPServer(("127.0.0.1", 0), Fixture)
        cls.worker = threading.Thread(target=cls.api.serve_forever, daemon=True)
        cls.worker.start()
        cls.address = f"127.0.0.1:{cls.api.server_port}"

    @classmethod
    def tearDownClass(cls):
        cls.api.shutdown()
        cls.api.server_close()
        cls.worker.join()

    def setUp(self):
        self.api.calls = []
        self.api.approved = self.api.removed = False
        self.api.override = None
        home = tempfile.TemporaryDirectory()
        self.addCleanup(home.cleanup)
        self.home = Path(home.name)
        self.clean = {"HOME": home.name, "PATH": "/usr/bin:/bin", "LANG": "C.UTF-8",
                      "XDG_CONFIG_HOME": str(self.home / "config"),
                      "XDG_CACHE_HOME": str(self.home / "cache"),
                      "XDG_DATA_HOME": str(self.home / "data")}
        self.env = {**self.clean, "CLARP_HOST_ADDR": self.address, "CLARP_TOOL_TOKEN": "tool-credential",
                    "CLARP_PROVIDER_TURN": "turn-one", "CLAUDE_PWA_SESSION": "notes-agent"}

    def cli(self, *args, stdin="", fails=False, env=None, executable=CLI):
        proc = subprocess.run([executable, *args], text=True, env=env or self.env, input=stdin,
                              capture_output=True, timeout=10)
        self.assertEqual(proc.returncode != 0, fails, (proc.returncode, proc.stderr))
        self.assertEqual(proc.stderr, "")
        return proc.stdout

    def command(self, *args, **kwargs):
        return json.loads(self.cli(*args, "--json", **kwargs))

    def requests(self):
        return [request[:3] for request in self.api.calls]

    def launch(self, *args):
        proc = subprocess.Popen([CLI, *args], env=self.env, text=True,
                                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)

        def close():
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)
            for stream in (proc.stdin, proc.stdout, proc.stderr):
                if stream:
                    stream.close()

        self.addCleanup(close)
        return proc

    def line(self, proc):
        self.assertTrue(select.select([proc.stdout], [], [], 5)[0], "no CLI response")
        return json.loads(proc.stdout.readline())

    def test_status_scopes_expiry_audit_and_turn_headers(self):
        self.env["CLARP_HOST_TOKEN"] = "owner-credential"
        self.env["CLARP_PROVIDER_TURN_FILE"] = str(self.home / "absent")
        self.assertEqual(json.loads(self.cli("--json", "list")), {"can_manage": True, "connectors": [ROW]})
        self.assertEqual(self.command("status")["connectors"], [ROW])
        for verb in ("inspect", "status", "show"):
            self.assertEqual(self.command(verb, "notes"), DETAIL)
        self.assertEqual(self.command("scopes", "notes"),
                         {"id": "notes", "scopes": ["read", "write"], "granted_scopes": ["read"]})
        self.assertEqual(self.command("expiry", "notes")["expires_at"], ROW["expires_at"])
        self.assertIn("2030-01-01T00:00:00+00:00", self.cli("expiry", "notes"))
        self.assertEqual(self.command("audit", "notes"), {"events": [{"tool": "save"}]})
        self.api.override = (200, {"id": "notes", "connected": False})
        self.assertIsNone(self.command("expiry", "notes")["expires_at"])
        self.assertEqual(self.requests(), [("GET", "/connectors", None)] * 2
                         + [("GET", "/connectors/notes", None)] * 6
                         + [("GET", "/connectors/notes/audit", None), ("GET", "/connectors/notes", None)])
        for _, _, _, headers in self.api.calls:
            self.assertEqual(headers.get("Authorization"), "Bearer tool-credential")
            self.assertEqual(headers.get("X-Clarp-Turn"), "turn-one")
            self.assertNotIn("X-Clarp-Owner-Mode", headers)

    def test_org_agent_uses_its_host_with_signed_turn_and_requires_org(self):
        self.env["CLARP_HOST_ADDR"] = self.address.replace("127.0.0.1", "0.0.0.0")
        self.command("--org", "list")
        method, path, _, headers = self.api.calls[0]
        self.assertEqual((method, path), ("GET", "/connectors"))
        self.assertEqual(headers["X-Pod-Require-Org"], "1")
        self.assertEqual(headers["X-Clarp-Turn"], "turn-one")
        self.assertEqual(headers["Authorization"], "Bearer tool-credential")
        self.assertEqual(self.command("inspect", "approvals"), DETAIL)
        self.command("approve", "notes", "red", fails=True)
        self.assertEqual(len(self.api.calls), 2)

    def test_admin_and_org_remain_separate(self):
        admin = {**self.clean, "CLARP_SERVER_URL": "http://" + self.address + "/",
                 "CLARP_HOST_TOKEN": "owner-credential"}
        self.command("policy", "notes", "off", env=admin)
        headers = self.api.calls[-1][3]
        self.assertEqual(headers["X-Clarp-Owner-Mode"], "1")
        self.assertEqual(headers["Authorization"], "Bearer owner-credential")
        self.assertNotIn("X-Clarp-Turn", headers)
        self.command("list", "--org", env=admin, fails=True)
        self.assertEqual(len(self.api.calls), 1)
        self.env.update(POD_ORG_URL="http://" + self.address + "/", POD_ORG_TOKEN="org-credential")
        self.command("--org", "list")
        self.command("policy", "notes", "--require-approval-for-writes", "true", "--org")
        self.command("call", "notes", "lookup", "--org")
        self.assertEqual(self.requests(), [
            ("POST", "/connectors/notes/policy", {"require_approval_for_writes": False}),
            ("GET", "/v1/connectors", None),
            ("POST", "/v1/connectors/notes/policy", {"require_approval_for_writes": True}),
            ("POST", "/v1/connectors/notes/call", {"name": "lookup", "arguments": {}, "session": "notes-agent"}),
        ])
        for _, _, _, headers in self.api.calls[1:]:
            self.assertEqual(headers["Authorization"], "Bearer org-credential")
            self.assertNotIn("X-Clarp-Turn", headers)
            self.assertNotIn("X-Clarp-Owner-Mode", headers)

    def test_register_update_policy_disconnect_and_idempotent_remove(self):
        self.command("register", "notes", "--name", "Notes", "--url", CONFIG["url"],
                     "--client-id", "public", "--scope", "read", "--scope", "write",
                     "--read-only-tool", "lookup", "--require-approval-for-writes", "on")
        self.command("update", "notes", "--file", "-", stdin=json.dumps(CONFIG))
        self.command("policy", "notes", "off")
        self.command("policy", "notes", "off")
        self.command("disconnect", "notes")
        self.command("remove", "notes")
        self.assertFalse(self.command("remove", "notes")["changed"])
        self.assertEqual(self.requests(), [("PUT", "/connectors/notes", CONFIG)] * 2
                         + [("POST", "/connectors/notes/policy", {"require_approval_for_writes": False})] * 2
                         + [("POST", "/connectors/notes/disconnect", {})]
                         + [("DELETE", "/connectors/notes", None)] * 2 + [("GET", "/connectors", None)])
        self.api.override = (404, {})
        self.assertEqual(self.command("remove", "notes", fails=True)["status"], 404)

    def test_catalog_is_validated_before_one_declarative_apply(self):
        path = self.home / "catalog.toml"
        path.write_text("[[connectors]]\n" + "\n".join(f"{k} = {json.dumps(v)}" for k, v in CONFIG.items()))
        self.command("apply", path)
        self.command("apply", "-", "--prune", stdin=json.dumps({"connectors": [CONFIG]}))
        self.command("apply", "-", stdin=json.dumps([CONFIG]))
        self.assertEqual(self.requests(), [
            ("POST", "/connectors/apply", {"connectors": [CONFIG], "prune": prune})
            for prune in (False, True, False)])
        for bad in ({"wrong": []}, {"connectors": [CONFIG, CONFIG]},
                    [{**CONFIG, "client_secret": "private"}], [{**CONFIG, "scopes": "read"}],
                    [{**CONFIG, "require_approval_for_writes": "false"}], [CONFIG, {"id": "no-url"}]):
            self.command("apply", "-", "--prune", stdin=json.dumps(bad), fails=True)
        self.command("apply", "-", "--prune", stdin='{"connectors":[],"connectors":[]}', fails=True)
        self.command("update", "other", "--file", "-", stdin=json.dumps(CONFIG), fails=True)
        for bad in ("..", "notes/../other", "%2f", "notes?x=y", "notes#test"):
            self.command("remove", bad, fails=True)
        self.assertEqual(len(self.api.calls), 3)

    def test_deep_link_matches_pending_target_and_claims_state_once(self):
        auth = self.command("connect", "notes")
        self.assertEqual(set(auth), {"authorization_url", "state"})
        self.assertEqual(self.requests(), [
            ("POST", "/connectors/notes/connect", {"redirect_uri": "pod://connector-callback"})])
        files = list((self.home / "cache/pod-connectors").iterdir())
        self.assertEqual(len(files), 1)
        self.assertEqual(files[0].stat().st_mode & 0o077, 0)
        self.assertNotIn("private", files[0].read_text())
        self.assertNotIn("credential", files[0].read_text())
        fields = {"code": "private-code", "iss": "https://issuer.example", "state": auth["state"]}
        for wrong in (dict(fields, state="wrong"), dict(fields, redirect_uri="pod://connector-callback/"),
                      {"url": "pod://other?" + urlencode(fields)}, {"state": auth["state"]}):
            self.command("callback", "notes", stdin=json.dumps(wrong), fails=True)
        self.command("callback", "other", stdin=json.dumps(fields), fails=True)
        self.command("callback", "notes", stdin=json.dumps(fields),
                     env={**self.env, "CLARP_TOOL_TOKEN": "another"}, fails=True)
        self.assertEqual(len(self.api.calls), 1)
        url = "pod://connector-callback?" + urlencode(fields)
        self.assertEqual(self.command("callback", "notes", stdin=json.dumps({"url": url})), {"connected": True})
        self.command("callback", "notes", stdin=json.dumps(fields), fails=True)
        self.assertEqual(self.requests()[1:], [("POST", "/connectors/notes/callback", fields)])
        self.assertFalse(files[0].exists())

    def test_explicit_redirect_uri_and_json_callback_fields(self):
        uri = "http://127.0.0.1:8123/connector-callback"
        self.command("connect", "notes", "--redirect-uri", uri + "?x=y", fails=True)
        first = self.command("connect", "notes", "--redirect-uri", uri)
        fields = {"state": first["state"], "code": "private-code"}
        self.assertEqual(self.command("callback", "notes", stdin=json.dumps(fields)), {"connected": True})
        self.assertEqual(self.requests()[-1], ("POST", "/connectors/notes/callback", fields))
        second = self.command("connect", "notes", "--redirect-uri", uri)
        query = urlencode(dict(fields, state=second["state"]))
        self.command("callback", "notes", stdin=json.dumps(uri.replace("8123", "8124") + "?" + query), fails=True)
        self.command("callback", "notes", stdin=json.dumps(uri + "?" + query))
        self.assertEqual(len(self.api.calls), 4)

    def test_plaintext_remote_never_receives_the_bearer(self):
        self.command("list", env={**self.env, "CLARP_HOST_ADDR": "http://example.org"}, fails=True)
        self.command("--org","list",env={**self.env,"POD_ORG_URL":"http://example.org",
                     "POD_ORG_TOKEN":"private"},fails=True)
        self.assertEqual(self.api.calls, [])

    def test_parallel_callbacks_can_claim_the_org_request_only_once(self):
        self.env.update(POD_ORG_URL="http://" + self.address, POD_ORG_TOKEN="org-credential")
        state = self.command("--org", "connect", "notes")["state"]
        body = {"state": state, "code": "private-code"}
        self.command("callback", "notes", stdin=json.dumps(body), fails=True)
        clients = [self.launch("callback", "notes", "--org", "--json") for _ in range(2)]
        for client in clients:
            client.stdin.write(json.dumps(body))
            client.stdin.close()
            client.stdin = None
        for client in clients:
            out, err = client.communicate(timeout=5)
            self.assertEqual(err, "")
            if client.returncode:
                self.assertEqual(json.loads(out)["error"], "state_mismatch")
            else:
                self.assertEqual(json.loads(out), {"connected": True})
        self.assertEqual(sorted(p.returncode for p in clients), [0, 1])
        self.assertEqual(self.requests()[1:], [("POST", "/v1/connectors/notes/callback", body)])
        self.assertNotIn("X-Clarp-Turn", self.api.calls[-1][3])

    def browser(self, uri, query, *, host=None, path=None):
        connection = http.client.HTTPConnection(uri.hostname, uri.port, timeout=5)
        try:
            connection.request("GET", (path or uri.path) + "?" + query, headers={"Host": host or uri.netloc})
            response = connection.getresponse()
            self.assertEqual(response.getheader("Cache-Control"), "no-store")
            self.assertNotIn(b"private", response.read())
            return response.status
        finally:
            connection.close()

    def test_listener_checks_exact_uri_state_and_issuer_and_writes_no_request_log(self):
        proc = self.launch("connect", "notes", "--listen", "--json", "--timeout", "10")
        auth = self.line(proc)
        uri = urlsplit(auth["redirect_uri"])
        self.assertEqual((uri.scheme, uri.hostname, uri.path), ("http", "127.0.0.1", "/connector-callback"))
        self.assertGreater(uri.port, 0)
        fields = {"state": auth["state"], "code": "private+code", "iss": "https://issuer.example/"}
        query = urlencode(fields)
        self.assertEqual(self.browser(uri, query, host="wrong.example"), 404)
        self.assertEqual(self.browser(uri, query, path="//connector-callback"), 404)
        self.assertEqual(self.browser(uri, query, path="/connector-callback/"), 404)
        self.assertEqual(self.browser(uri, "state=wrong&code=wrong"), 400)
        self.assertEqual(self.browser(uri, query + "&code=second"), 400)
        self.assertEqual(self.browser(uri, query + "&state=second"), 400)
        self.assertEqual(len(self.api.calls), 1)
        self.assertEqual(self.browser(uri, query), 200)
        out, err = proc.communicate(timeout=5)
        self.assertEqual((proc.returncode, err, json.loads(out)), (0, "", {"connected": True}))
        self.assertEqual(self.requests(), [
            ("POST", "/connectors/notes/connect", {"redirect_uri": uri.geturl()}),
            ("POST", "/connectors/notes/callback", fields),
        ])

    def test_listener_denial_and_timeout_do_not_exchange_codes(self):
        for reason in ("authorization_failed", "timeout"):
            proc = self.launch("connect", "notes", "--listen", "--json", "--timeout", "1")
            auth = self.line(proc)
            if reason == "authorization_failed":
                query = urlencode({"state": auth["state"], "error": "denied", "error_description": "private"})
                self.assertEqual(self.browser(urlsplit(auth["redirect_uri"]), query), 400)
            out, err = proc.communicate(timeout=5)
            self.assertEqual((proc.returncode, err, json.loads(out)["error"]), (1, "", reason))
            self.assertNotIn("private", out)
        self.assertEqual([call[1] for call in self.api.calls],
                         ["/connectors/notes/connect", "/connectors/notes/cancel"] * 2)

    def test_listener_reports_exchange_failure_to_browser_and_cli_without_retry(self):
        proc = self.launch("connect", "notes", "--listen", "--json")
        auth = self.line(proc)
        self.api.override = 409, {"message": "private"}
        query = urlencode({"state": auth["state"], "code": "private"})
        self.assertEqual(self.browser(urlsplit(auth["redirect_uri"]), query), 502)
        out, err = proc.communicate(timeout=5)
        self.assertNotIn("private", out)
        self.assertEqual((proc.returncode, err, json.loads(out)["status"]), (1, "", 409))
        self.assertEqual(len(self.api.calls), 2)

    def test_tools_and_explicit_approved_retry(self):
        self.assertEqual(self.command("tools", "notes"), TOOLS)
        arguments = {"title": "Sample", "options": {"enabled": False}}
        call = ("call", "notes", "save", "--args", "-", "--session", "origin")
        self.assertEqual(self.command(*call, stdin=json.dumps(arguments)), PENDING)
        self.assertEqual(len(self.api.calls), 2)
        self.api.approved = True
        self.assertEqual(self.command(*call, "--approval-id", "approval-7", stdin=json.dumps(arguments)), RESULT)
        self.assertEqual(self.command("call", "notes", "lookup", '{"code":"a"}'), RESULT)
        body = {"arguments": arguments, "session": "origin", "name": "save"}
        self.assertEqual(self.requests(), [
            ("POST", "/connectors/notes/tools", {}),
            ("POST", "/connectors/notes/call", body),
            ("POST", "/connectors/notes/call", {**body, "approval_id": "approval-7"}),
            ("POST", "/connectors/notes/call",
             {"arguments": {"code": "a"}, "session": "notes-agent", "name": "lookup"}),
        ])
        for invalid in ("null", "42", "[{}]", "not-json", '{"x":1,"x":2}', '{"x":NaN}'):
            self.command("call", "notes", "save", "--arguments", invalid, fails=True)
        self.assertEqual(len(self.api.calls), 4)

    def test_mcp_stdio_negotiates_preserves_schema_and_refreshes_turn_for_each_request(self):
        token = self.home / "turn"
        token.write_text("lane-one\n")
        self.env.pop("CLARP_PROVIDER_TURN")
        self.env.update(CLARP_PROVIDER_TURN_FILE=str(token), CLARP_SESSION="active")
        proc = self.launch("mcp", "notes")

        def rpc(method, params=None, number=1):
            frame = {"jsonrpc": "2.0", "method": method, "params": params or {}}
            if number is not None:
                frame["id"] = number
            proc.stdin.write(json.dumps(frame) + "\n")
            proc.stdin.flush()
            if number is not None:
                reply = self.line(proc)
                self.assertEqual((reply["id"], reply["jsonrpc"]), (number, "2.0"))
                return reply

        init = rpc("initialize", {"protocolVersion": "2025-06-18"})["result"]
        self.assertEqual(init["capabilities"], {"tools": {}})
        self.assertEqual(init["protocolVersion"], "2025-06-18")
        rpc("notifications/initialized", number=None)
        rpc("tools/call", {"name": "save"}, number=None)
        self.assertEqual(rpc("ping", number="ready")["result"], {})
        self.assertEqual(len(self.api.calls), 0)
        self.assertEqual(rpc("tools/list", number=2)["result"], TOOLS)
        self.assertEqual(self.api.calls[-1][3]["X-Clarp-Turn"], "lane-one")
        token.write_text("lane-two\n")
        params = {"name": "save", "arguments": {"code": "anything", "approval_id": "tool-data"}}
        pending = rpc("tools/call", params, 3)["result"]
        self.assertTrue(pending["isError"])
        self.assertEqual(pending["structuredContent"], PENDING)
        self.assertEqual(self.api.calls[-1][3]["X-Clarp-Turn"], "lane-two")
        body = {**params, "session": "active"}
        self.assertEqual(self.requests()[-1], ("POST", "/connectors/notes/call", body))
        self.api.approved = True
        approved = {**params, "_meta": {"pod/approval_id": "approval-7"}}
        self.assertEqual(rpc("tools/call", approved, 4)["result"], RESULT)
        self.assertEqual(self.requests()[-1], ("POST", "/connectors/notes/call",
                                               {**body, "approval_id": "approval-7"}))
        token.unlink()
        self.assertEqual(rpc("tools/list", number=5)["error"]["code"], -32000)
        self.assertEqual(rpc("tools/call", {"arguments": []}, 6)["error"]["code"], -32602)
        self.assertEqual(rpc("unexpected", number=7)["error"]["code"], -32601)
        proc.stdin.write("not-json\n")
        proc.stdin.flush()
        self.assertEqual(self.line(proc)["error"]["code"], -32700)
        self.assertEqual(rpc("ping", number=8)["result"], {})
        self.assertEqual(proc.communicate(timeout=5), ("", ""))
        self.assertEqual(proc.returncode, 0)
        self.assertEqual(len(self.api.calls), 3)

    def test_failures_never_echo_private_inputs_redirect_or_retry_a_write(self):
        private = "https://signin.example/auth?code=private&state=private"
        for status in (302, 403, 500, 200):
            self.api.override = status, private.encode() if status == 200 else {"message": private}
            out = self.cli("call", "notes", "save", "--json", fails=True)
            self.assertNotIn("private", out)
            self.assertNotIn("credential", out)
            self.assertIn("error", json.loads(out))
        self.api.override = 200, {"authorization_url": private, "state": "different"}
        self.assertNotIn("private", self.cli("connect", "notes", "--json", fails=True))
        self.assertNotIn("private", self.cli("call", "notes", "save", "--args", private, "--json", fails=True))
        self.assertNotIn("private", self.cli("callback", "notes", private, "--json", fails=True))
        self.assertEqual(len(self.api.calls), 5)

    def test_release_tool_and_skill_reach_agent_path_and_user_wrapper(self):
        # Stage the files actually listed by the tools archive. Omit the optional artwork.
        workflow = (ROOT / ".github/workflows/host-release.yml").read_text().replace("\\\n", " ")
        published = next(x for x in workflow.splitlines() if "tar -czf assets/clarp-host-tools.tar.gz" in x)
        stage = self.home / "release"
        for source in shlex.split(published)[3:]:
            if (ROOT / source).is_file():
                (stage / source).parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(ROOT / source, stage / source)
        self.assertTrue((stage / "server-rs/tools/pod-connectors").is_file())
        self.assertIn("tar -czf assets/clarp-skills.tar.gz skills", workflow)
        shutil.copytree(ROOT / "skills", stage / "skills")
        dist = stage / "server-rs/dist"
        dist.mkdir()
        version = "a" * 40
        (dist / "COMMIT").write_text(version + "\n")
        sums = []
        for binary in ("clarp-host", "clarp-shim"):
            path = dist / binary
            path.write_text('#!/bin/sh\n[ "$1" = tool-token ] || exit 1\necho installed-tool-token\n')
            path.chmod(0o755)
            sums.append(f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {binary}\n")
        (dist / "SHA256SUMS").write_text("".join(sums))
        stub = self.home / "no-services"
        stub.mkdir()
        for name in ("systemctl", "launchctl", "journalctl", "curl"):
            script = stub / name
            script.write_text('#!/bin/sh\ncase "$*" in *is-active*) echo inactive ;; *is-enabled*) echo disabled ;; '
                              '*show*) echo "PATH=/usr/bin:/bin" ;; *) touch "$HOME/unexpected"; exit 1 ;; esac\n')
            script.chmod(0o755)
        env = {**self.clean, "PATH": str(stub) + ":/usr/bin:/bin"}
        proc = subprocess.run(["bash", stage / "server-rs/tools/install-host", "--files-only",
                               "--listen", self.address, "--whisper", "off", "--seats-tool", "off",
                               "--speech-keys", "off", "--push-keys", "off", "--push-relay", "off",
                               "--relay-config", "off"], env=env, capture_output=True, text=True, timeout=30)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertFalse((self.home / "unexpected").exists())
        share = self.home / "data/clarp-host"
        installed = share / "tools/pod-connectors"
        self.assertEqual(CLI.read_bytes(), installed.read_bytes())
        self.assertTrue(os.access(installed, os.X_OK))
        skills = share / "releases" / version[:12] / "skills"
        manifest = json.loads((skills / "manifest.json").read_text())
        entry, = [row for row in manifest["skills"] if row["id"] == "pod-connectors"]
        self.assertEqual((entry["pack"], entry["requires"]), ("optional", ["pod-connectors"]))
        self.assertIs(entry["default_enabled"], True)
        self.assertIn("oauth_connectors", (skills / "pod-connectors/SKILL.md").read_text())
        unit = (self.home / "config/systemd/user/clarp-host.service").read_text()
        path = next(line.split("PATH=")[1].rstrip('"') for line in unit.splitlines()
                    if line.startswith('Environment="PATH='))
        self.assertEqual(shutil.which("pod-connectors", path=path), str(installed))
        env = {**self.env, "CLARP_SHARE_DIR": str(share), "PATH": path}
        self.assertEqual(self.command("tools", "notes", executable="pod-connectors", env=env), TOOLS)
        wrapper = self.home / ".local/bin/pod-connectors"
        self.command("list", executable=wrapper, env=env)
        self.command("list", executable=wrapper, env=self.clean, fails=True)
        self.assertEqual([call[3]["Authorization"] for call in self.api.calls],
                         ["Bearer tool-credential", "Bearer tool-credential"])


if __name__ == "__main__":
    unittest.main()
