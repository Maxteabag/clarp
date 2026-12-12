"""End-to-end connector checks. Run via the two oauth_loopback Rust test targets.
Credentials are synthetic and stay in temporary homes and loopback HTTP bodies.
"""
import concurrent.futures
import contextlib
import http.client
import json
import os
import pathlib
import subprocess
import sys
import shutil
import time
import tempfile
import threading
from urllib.parse import parse_qsl, urlsplit

from oauth_provider import Provider, random

BACKENDS = ("claude", "codex", "agy", "grok", "muse", "opencode")
ROOT = pathlib.Path(__file__).resolve().parents[1]
CLI = ROOT / "server-rs/tools/pod-connectors"


def request(url, data=None, token=None, expected=(200,), method=None):
    u = urlsplit(url)
    assert u.hostname == "127.0.0.1"
    conn = http.client.HTTPConnection(u.hostname, u.port, timeout=30)
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    try:
        conn.request(method or ("POST" if data is not None else "GET"),
                     u.path + ("?" + u.query if u.query else ""),
                     json.dumps(data) if data is not None else None, headers)
        response = conn.getresponse()
        body = response.read()
        assert response.status in expected, (u.path, response.status, expected)
        if response.status == 302:
            return response.getheader("Location")
        return json.loads(body) if body else None
    finally:
        conn.close()


@contextlib.contextmanager
def host(binary, home, env, probe="oauth_backend_probe.py"):
    log = []
    env.setdefault("CLARP_HOST_TOKEN", random())
    env.update(POD_CONNECTOR_TEST_LOOPBACK="1",
               CLARP_HEARTBEATS_DISABLED="1")
    shutil.copy(CLI, home / "pod-connectors")
    for backend in BACKENDS:
        program = home / backend
        shutil.copy(ROOT / "tests" / probe, program)
        program.chmod(0o700)
        env[f"CLARP_{backend.upper()}_PROGRAM"] = str(program)
    args = [binary, "--listen", "127.0.0.1:0", "--data", home / "data", "--run",
            home / "run", "--cwd", home, "--launcher", "direct",
            "--network-down-file", home / "offline", "--no-lane-pressure"]
    child = subprocess.Popen(args, cwd=home, env=env, stderr=subprocess.PIPE,
                             stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
    try:
        for line in child.stderr:
            if line.startswith(b"clarp-host listens on "):
                env["CLARP_HOST_ADDR"] = line.decode().strip().split()[-1]
                break
        else:
            raise RuntimeError("Disposable Host did not start")
        reader = threading.Thread(target=lambda: log.extend(child.stderr), daemon=True)
        reader.start()
        url = "http://" + env["CLARP_HOST_ADDR"]
        assert request(url + "/peers", token=env["CLARP_HOST_TOKEN"]) == []
        yield url, log
    finally:
        child.terminate()
        child.wait(timeout=15)


def exercise(home, env, base, org, log, restart=None):
    provider = Provider()
    prefix = base + ("/v1/connectors" if org else "/connectors")
    admin = env["POD_ORG_TOKEN" if org else "CLARP_HOST_TOKEN"]
    user = os.environ["TEST_MEMBER_TOKEN"] if org else admin

    def cli(*args, token=admin, data=None, fail=False):
        child_env = dict(env)
        if org:
            child_env["POD_ORG_TOKEN"] = token
        cmd = [sys.executable, CLI, *(["--org"] if org else []), *args, "--json"]
        result = subprocess.run(cmd, input=json.dumps(data) if data else "", env=child_env,
                                cwd=home, capture_output=True, text=True, timeout=45)
        assert (result.returncode != 0) == fail, (args[0], result.returncode, result.stderr[:250])
        log.append(result.stdout.encode())
        log.append(result.stderr.encode())
        return json.loads(result.stdout or result.stderr)

    def api(path, body=None, status=(200,), token=user):
        return request(prefix + "/demo" + path, body, token, status)

    def consent():
        start = cli("connect", "demo", token=user)
        callback = request(start["authorization_url"], expected=(302,))
        fields = dict(parse_qsl(urlsplit(callback).query))
        assert fields["state"] == start["state"]
        return fields

    try:
        config = dict(id="demo", name="Demo", url=provider.resource, scopes=["read", "write"],
                      read_only_tools=["read"])
        source = home / "demo.json"
        source.write_text(json.dumps(config))
        cli("register", "demo", "--file", source)
        cli("register", "demo", "--file", source)
        assert cli("status", "demo")["require_approval_for_writes"]
        catalog = home / "catalog.toml"
        catalog.write_text('[[connectors]]\nid="demo"\nname="Demo"\nurl="' + provider.resource +
                           '"\nscopes=["read","write"]\nread_only_tools=["read"]\n')
        cli("apply", catalog)
        cli("policy", "demo", "off")
        assert not api("")["require_approval_for_writes"]
        cli("policy", "demo", "on")
        bad = {"connectors": [dict(config, name="changed"), dict(config, id="other", url="file:///tmp")]}
        request(prefix + "/apply", bad, admin, (400,))
        assert api("")["name"] == "Demo"
        if org:
            api("/policy", {"require_approval_for_writes": False}, (403,))
        else:
            info = request(base + "/server-info", token=admin)
            assert "oauth_connectors" in str(info)
            agent = request(base + "/agents", {"name": "Connector test", "backend": "codex"}, admin)
            env["CLARP_SESSION"] = agent["session"]
        provider.s256 = False
        api("/connect", {"redirect_uri": "pod://connector-callback"}, (502,))
        provider.s256 = True
        wrong = consent()
        api("/callback", dict(wrong, iss=provider.issuer + "/"), (403,))
        assert not provider.issued
        callback = consent()
        if org:
            api("/callback", callback, (403,), admin)
        assert cli("callback", "demo", token=user, data=callback)["connected"]
        api("/callback", callback, (403,))
        assert api("")["granted_scopes"] == ["read", "write"]
        if org:
            assert not api("", token=admin)["connected"]
            api("/tools", {}, (403,), admin)
        with concurrent.futures.ThreadPoolExecutor(6) as pool:
            lists = list(pool.map(lambda _: api("/tools", {}), range(6)))
        assert provider.rotations == 1
        request(provider.resource, {}, provider.issued[0], (401,))
        assert all([t["name"] for t in result["tools"]] == ["read", "write"] for result in lists)
        assert api("")["tools"] == ["read", "write"]
        read = {"name": "read", "arguments": {}}
        assert api("/call", read)["content"][0]["text"] == "ok"
        if not org:
            for backend in BACKENDS:
                session = "probe-" + backend
                request(base + "/agents", {"name": session, "session": session, "backend": backend}, admin)
                request(base + "/send", {"session": session, "text": "probe", "client_msg_id": session,
                                         "synthesize_audio": False}, admin, (200, 202))
            until = time.monotonic() + 40
            while time.monotonic() < until and len(list(home.glob("*.receipt"))) < len(BACKENDS):
                time.sleep(0.1)
            receipts = {b: (home / (b + ".receipt")).read_text() if (home / (b + ".receipt")).exists()
                        else "missing" for b in BACKENDS}
            print("Signed backend launch probes (stand-in model executables)", receipts)
            assert set(receipts.values()) == {"ok"}
        earlier_access=provider.issued[-2]
        provider.reject_list = True
        assert api("/tools", {})["tools"]
        assert provider.rotations == 2
        assert earlier_access in provider.access
        until = time.monotonic() + 5
        while provider.sessions and time.monotonic() < until:
            time.sleep(0.05)
        assert not provider.sessions
        provider.reflect_receipt = True
        api("/call", read, (502,))
        provider.reflect_receipt = False
        write = {"name": "write", "arguments": {"item": 42, "literal": "<think>value</think>"}, "session": env.get("CLARP_SESSION", "fixture")}
        card = api("/call", write)
        assert card["status"] == "approval_required" and not provider.writes
        approval = card["approval_id"]
        retry = dict(write, approval_id=approval)
        api("/call", retry, (403,))
        queue = cli("approvals", "demo")["approvals"]
        assert len(queue) == 1 and queue[0]["approval_id"] == approval
        assert queue[0]["arguments"] == write["arguments"]
        if org:
            api("/approvals", status=(403,))
            queue = request(base + "/v1/approvals", token=admin)["approvals"]
            assert any(c["approval_id"] == approval for c in queue)
            assert cli("approve","demo",approval)["status"] == "approved"
        else:
            # Preserve ordinary tool pairing. The device and a second
            # pairing it issues cannot gain authority over the grant.
            tool = subprocess.check_output([sys.argv[1], "tool-token"], env=env, text=True).strip()
            resolve = base + f"/decisions/{approval}/resolve"
            accept = {"choice": "accepted", "expected_revision": 1, "undo_ms": 1500}
            for issuer, scope, allowed in [(tool, "full", False), (admin, "limited", False),
                                           (admin, "full", True)]:
                for _ in range(2 if issuer == tool else 1):
                    issued = request(base + "/pairing/issue", {"scope": scope}, issuer)
                    paired = request(base + "/pairing/exchange", {"code": issued["code"]}, expected=(201,))
                    issuer = paired["device"]["token"]
                    request(base + "/server-info", token=issuer)
                    api("", status=(200,) if allowed else (403,), token=issuer)
                    if not allowed:
                        api("/policy", {"require_approval_for_writes": False}, (403,), issuer)
                        request(resolve, accept, issuer, (403,))
            answer = request(resolve, accept, issuer)
            assert json.loads(answer["artifact"]["decision"]["context"]) == write["arguments"]
            request(base + f"/decisions/{approval}/undo", {"expected_revision": 2}, admin, (409,))
        api("/call", dict(retry, arguments={"item": 43}), (403,))
        api("/call", dict(retry, session="different-session"), (403,))
        api("/call", dict(read, approval_id=approval), (403,))
        assert not provider.writes
        assert api("/call", retry)["content"][0]["text"] == "ok"
        api("/call", retry, (403,))
        assert provider.writes == [write["arguments"]]
        cli("policy","demo","off")
        api("/call", retry, (403,))
        cli("policy","demo","on")
        assert provider.writes == [write["arguments"]]
        denied = api("/call", write)["approval_id"]
        assert cli("deny","demo",denied)["status"] == "rejected"
        api("/call", dict(write,approval_id=denied), (403,))
        assert not cli("approvals","demo")["approvals"]
        assert provider.writes == [write["arguments"]]
        provider.modern = True
        assert cli("call", "demo", "read", token=user)["content"][0]["text"] == "modern"
        provider.modern = False
        assert "refreshed" in [e["event"] for e in cli("audit", "demo", token=user)["events"]]
        log.append(json.dumps(api("")).encode())
        if not org:
            log.append(json.dumps(request(base + "/agents/snapshot", token=admin)).encode())
        db = pathlib.Path(os.environ["TEST_ORG_DIR"]) if org else home / "data"
        raw = b"".join(f.read_bytes() for f in db.iterdir() if f.is_file())
        assert b"connector_grants" in raw
        assert all(t.encode() not in raw and t.encode() not in b"".join(log) for t in provider.issued)
        active = provider.issued[-2:]
        if org:
            def policy(data):
                request(base + "/v1/policies/org", data, admin, method="PUT")

            policy({"denied_domains":["127.0.0.1"]})
            api("/tools", {}, (403,))
            policy({"denied_tools":["wr*"]})
            assert [t["name"] for t in api("/tools", {})["tools"]] == ["read"]
            api("/call", write, (403,))
            policy({"rules":[{"id":"read","text":"Review reads","enforcement":"approval_required"}]})
            held = api("/call", read)["approval_id"]
            cli("approve","demo",held)
            policy({})
            api("/call",dict(read,approval_id=held),(403,))
            assert api("/call",read)["content"][0]["text"] == "ok"
        cli("disconnect", "demo", token=user)
        cli("disconnect", "demo", token=user)
        assert all(t in provider.revoked for t in active)
        assert earlier_access in provider.revoked
        request(provider.resource, {}, earlier_access, (401,))
        api("/tools", {}, (403,))
        request(provider.resource, {}, active[0], (401,))
        listener_env = dict(env)
        if org:
            listener_env["POD_ORG_TOKEN"] = user
        command = [sys.executable, CLI, *(["--org"] if org else []), "connect", "demo",
                   "--listen", "--timeout", "15", "--json"]
        with subprocess.Popen(command, cwd=home, env=listener_env, text=True,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE) as listener:
            try:
                started = json.loads(listener.stdout.readline())
                destination = request(started["authorization_url"], expected=(302,))
                assert destination.startswith(started["redirect_uri"] + "?")
                u = urlsplit(destination)
                browser = http.client.HTTPConnection(u.hostname, u.port, timeout=10)
                browser.request("GET", u.path + "?" + u.query)
                assert browser.getresponse().status == 200
                browser.close()
                stdout, stderr = listener.communicate(timeout=15)
                assert listener.returncode == 0 and json.loads(stdout)["connected"]
                assert not stderr
            finally:
                if listener.poll() is None:
                    listener.kill()
        # The new login receives a short-lived token. Change policy while the
        # issuer rotates it. The stale invocation fails, but the login survives.
        provider.rotation_started.clear()
        provider.block_rotation.clear()
        with concurrent.futures.ThreadPoolExecutor(1) as pool:
            opening = pool.submit(api, "/tools", {}, (403,))
            try:
                assert provider.rotation_started.wait(5)
                cli("policy", "demo", "off")
            finally:
                provider.block_rotation.set()
            opening.result()
        cli("policy", "demo", "on")
        assert api("/tools", {})["tools"]
        cli("disconnect", "demo", token=user)
        config["client_id"] = "preconfigured"
        source.write_text(json.dumps(config))
        cli("register", "demo", "--file", source)
        cli("callback", "demo", data=consent(), token=user)
        active = provider.issued[-2:]
        if org:
            uid = os.environ["TEST_MEMBER_ID"]
            racing = consent()
            provider.exchanging.clear()
            provider.release.clear()
            with concurrent.futures.ThreadPoolExecutor(1) as pool:
                exchange = pool.submit(api, "/callback", racing, (401, 403))
                try:
                    assert provider.exchanging.wait(5)
                    offboard = request(base + f"/v1/users/{uid}/offboard", {}, admin)
                    assert offboard["counts"]["connectors"] == 1
                finally:
                    provider.release.set()
                exchange.result()
            assert all(t in provider.revoked for t in provider.issued[-2:])
            api("/tools", {}, (401, 403))
            assert all(t in provider.revoked for t in active)
            request(provider.resource, {}, active[0], (401,))
        else:
            provider.fail_revoke = True
            assert api("/disconnect", {})["revocations_pending"] == 1
            assert active[0] in provider.revoked and active[1] not in provider.revoked
            api("/tools", {}, (403,))
            provider.fail_revoke = False
            prefix = restart() + "/connectors"
            until = time.monotonic() + 10
            while active[1] not in provider.revoked and time.monotonic() < until:
                time.sleep(0.05)
            api("/tools", {}, (403,))
            assert provider.revoked.count(active[0]) == 1 and active[1] in provider.revoked
        cli("remove", "demo")
        cli("remove", "demo")
        print("PASS", "Org offboarding + member isolation" if org else "Host decision + outbox retry",
              "DCR, static, S256, issuer, replay, encrypted DB, 6 requests / 1 rotation, 1 approved write, revocation")
    finally:
        provider.shutdown()
        provider.server_close()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="oauth-") as tmp:
        home = pathlib.Path(tmp)
        env = {"PATH": "/usr/bin:/bin", "HOME": tmp, "XDG_CONFIG_HOME": tmp}
        if sys.argv[1] == "org":
            env.update(POD_ORG_URL=os.environ["POD_ORG_URL"], POD_ORG_TOKEN=os.environ["POD_ORG_TOKEN"])
            exercise(home, env, env["POD_ORG_URL"], True, [])
        else:
            with contextlib.ExitStack() as stack:
                def restart():
                    stack.close()
                    return stack.enter_context(host(sys.argv[1], home, env))[0]
                base, log = stack.enter_context(host(sys.argv[1], home, env))
                exercise(home, env, base, False, log, restart)
