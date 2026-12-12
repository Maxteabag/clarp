"""Exercise the Org and Rust Host binaries inside a fresh loopback-only container."""

import contextlib
import http.client
import json
import os
import re
import secrets
import socket
import subprocess
import tempfile
import time
from pathlib import Path

BIN = Path("/opt/bin")
HOST = BIN / "clarp-host"
ORG = BIN / "pod-org-host"
SHIM = BIN / "clarp-shim"
GROUP = "group:ops"


def request(port, path, token=None, data=None, expected=(200, 201)):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=15)
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    raw = json.dumps(data).encode() if data is not None else None
    try:
        connection.request("POST" if raw else "GET", path, raw, headers)
        response = connection.getresponse()
        payload = response.read()
        assert response.status in expected, f"{path} returned {response.status}"
        return json.loads(payload)
    finally:
        connection.close()


@contextlib.contextmanager
def service(root, label, args, settings):
    log = root / f"{label}.log"
    env = {"HOME": str(root), "PATH": "/usr/bin:/bin", **settings}
    with log.open("wb") as out:
        child = subprocess.Popen(args, env=env, cwd=root, stdin=subprocess.DEVNULL,
                                 stdout=out, stderr=out)
        try:
            yield child, log
        finally:
            child.terminate()
            try:
                child.wait(timeout=15)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()
                raise
            for name, secret in settings.items():
                if "TOKEN" in name:
                    assert secret.encode() not in log.read_bytes(), "credential in diagnostics"


def until(child, read, description, seconds):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        assert child.poll() is None, f"process exited while waiting for {description}"
        try:
            result = read()
            if result:
                return result
        except ConnectionRefusedError:
            pass
        time.sleep(0.25)
    raise AssertionError(f"timed out waiting for {description}")


def cli(binary, env, args, text="", failure=False):
    proc = subprocess.run([binary, *args, "--json"], env={"HOME": "/tmp", "PATH": "/opt/bin:/usr/local/bin:/usr/bin:/bin", **env},
                          input=text.encode(), capture_output=True, timeout=30)
    assert (proc.returncode != 0) == failure, f"unexpected exit from {args[0]}"
    for key, value in env.items():
        if "TOKEN" in key:
            assert value.encode() not in proc.stdout + proc.stderr
    return json.loads(proc.stdout)


def org_cli(port, token, *args, text="", failure=False):
    return cli(BIN / "pod-ctl", {"POD_ORG_URL": f"http://127.0.0.1:{port}", "POD_ORG_TOKEN": token},
               args, text, failure)


def seed(port, bootstrap):
    login = request(port, "/v1/auth/bootstrap", data={
        "email": "owner@example.test", "display_name": "Owner",
        "device_name": "test", "bootstrap_token": bootstrap,
    })
    owner = login["access_token"]
    request(port, "/v1/groups", owner, {"slug": "ops", "name": "Operations"})
    request(port, "/v1/groups/ops/members", owner, {"user_id": login["user"]["id"]})
    invitation = request(port, "/v1/invites", owner, {
        "email": "peer@example.test", "display_name": "Peer", "role": "member", "groups": ["ops"],
    })
    peer = request(port, "/v1/auth/join", data={"code": invitation["code"], "device_name": "member"})
    token = peer["access_token"]
    device = request(port, "/v1/auth/device/start", data={"host_name": "fixture"})
    request(port, "/v1/auth/device/approve", token, {"user_code": device["user_code"]})
    grant = request(port, "/v1/auth/device/poll", data={"device_code": device["device_code"]})
    assert grant["user_id"] == peer["user"]["id"] and grant["status"] == "approved"
    assert re.fullmatch(r"pod_ht_[a-f0-9]+", grant["host_token"])
    return owner, token, grant


def scripted_tool(root):
    # This private PATH belongs only to the disposable Host. Its scripted
    # backend launches sh, and the following fixture runs a real Host tool
    # under exactly the environment the shim gave this turn.
    directory = root / "fixture-bin"
    directory.mkdir()
    shell = directory / "sh"
    shell.write_text(r"""#!/bin/sh
if [ "$CLAUDE_PWA_SESSION" != desk-fixture ]; then exec /bin/sh "$@"; fi
set -eu
[ -n "$CLARP_TOOL_TOKEN" ] && [ -n "$CLARP_PROVIDER_TURN" ] || exit 31
if env | grep -Eq '^(POD_ORG_TOKEN|CLARP_ORG_TOKEN|POD_ORG_HOST_TOKEN|CLARP_HOST_TOKEN)='; then
    exit 32
fi
read -r message
/opt/bin/clarp-host tool pod-admin front-desk ask help --question 'Release checklist?' --read-only --json > desk.tmp
mv desk.tmp desk.json
echo '{"reply":"Finished"}'
""")
    shell.chmod(0o700)
    return f"{directory}:/usr/local/bin:/usr/bin:/bin"


def exercise(root, port, owner, token, grant):
    local_token = secrets.token_hex(32)
    work = root / "work"
    work.mkdir()
    settings = {
        "PATH": scripted_tool(root),
        "CLARP_HOST_TOKEN": local_token, "CLARP_HEARTBEATS_DISABLED": "1",
        "POD_ORG_URL": f"http://127.0.0.1:{port}", "POD_ORG_TOKEN": grant["host_token"],
        "POD_ORG_PUBLIC_KEY": grant["org_public_key"],
    }
    cmd = [HOST, "--listen", "127.0.0.1:0", "--accounts", "none", "--launcher", "direct",
           "--data", root / "data", "--run", root / "run", "--cwd", work, "--shim", SHIM]
    with service(root, "member", cmd, settings) as (host, log):
        address = until(host, lambda: re.search(rb"clarp-host listens on 127\.0\.0\.1:(\d+)",
                                               log.read_bytes()), "Host listener", 30)
        local = int(address[1])
        assert request(local, "/peers", local_token) == []
        request(local, "/server-info", secrets.token_hex(16), expected=(401,))

        def info():
            return request(local, "/server-info", local_token)["contract"]["features"].get("org_front_desk")

        def synced():
            skills = request(local, "/skills/loaded", local_token)["skills"]
            return [row for row in skills if row["id"] == "check-release"]

        until(host, info, "verified Org policy", 30)
        assert not synced()
        org_cli(port, token, "skill-draft", "subscribe", "--scope", GROUP)
        draft_args = ["skill-draft", "--name", "check-release", "--scope", GROUP, "--consent", "--file", "-"]
        assert org_cli(port, token, *draft_args, text="alice@example.test", failure=True)["error"] == "redaction_required"
        candidate = org_cli(port, token, *draft_args, text="Check the release log.")
        review = ["skill-draft", "approve", candidate["id"]]
        assert org_cli(port, token, *review, failure=True)["status"] == 403
        assert org_cli(port, owner, *review)["status"] == "approved"
        published = request(port, "/v1/artifacts", owner, {
            "title": "Release checklist", "content": "Check the release log.", "scope": GROUP,
        })
        request(port, "/v1/artifacts", owner, {
            "title": "Release checklist", "content": "private-canary", "scope": "private",
        })
        org_cli(port, owner, "front-desk", "register", "help", "--group", "ops",
                "--source", published["artifact_id"])
        path = "/v1/front-desk/help/ask"
        question = {"question": "Release checklist?"}
        reply = request(local, path, local_token, question)
        assert reply["answer"] == "Check the release log."
        assert reply["source"]["artifact_id"] == published["artifact_id"]
        assert "private-canary" not in json.dumps(reply)
        request(local, path, local_token, {**question, "session": "private"}, (400,))

        agent = request(local, "/agents", local_token, {
            "name": "Desk fixture", "session": "desk-fixture", "backend": "scripted", "cwd": str(work),
        })
        assert agent["session"] == "desk-fixture"
        request(local, "/send", local_token, {
            "session": agent["session"], "text": "lookup", "client_msg_id": "fixture-lookup",
        }, (200, 201, 202))
        captured = work / "desk.json"
        until(host, captured.exists, "the scripted turn's signed tool request", 30)
        assert json.loads(captured.read_text()) == reply
        print("Verified a signed agent turn with no Org or administrator credential", flush=True)

        def admin(*args):
            return cli(HOST, {"POD_HOST_ADDR": f"127.0.0.1:{local}", "CLARP_HOST_TOKEN": local_token},
                       ["tool", "pod-admin", "front-desk", *args])

        escalation = admin("ask", "help", "--question", "May I skip the checklist?")
        card = escalation["escalation"]["decision_card"]
        assert card["response_type"] == "approval"
        assert request(port, "/v1/approvals", owner)["approvals"] == [card]
        assert request(port, "/v1/approvals", token)["approvals"] == []
        action = card["actions"][1]
        assert request(port, action["path"], owner, {**action["body"], "approved": False})["status"] == "rejected"
        assert admin("status", "help", card["approval_id"])["status"] == "rejected"
        print("Verified Org and Host lookup, private exclusion, owner inbox and one-tap rejection", flush=True)
        rows = until(host, synced, "next signed skill sync", 90)
        assert len(rows) == 1 and rows[0]["source"] == "group" and rows[0]["group_slug"] == "ops"
        command = ["tool", "pod-admin", "skills", "show", "check-release"]
        env = {"POD_HOST_ADDR": f"127.0.0.1:{local}", "CLARP_HOST_TOKEN": local_token}
        loaded = cli(HOST, env, command)
        assert loaded["content"] == candidate["content"] and loaded["sha256"] == candidate["sha256"]
        print("Verified signed skill bytes and hash after sync without restarting the Host", flush=True)
        org_cli(port, token, "skill-draft", "unsubscribe", "--scope", GROUP)
        until(host, lambda: not synced(), "next opt-out sync", 90)
        assert request(local, "/peers", local_token) == []
        assert cli(HOST, env, command, failure=True)["error"] == "skill_unavailable"
        print("Verified removal on next sync and empty peer list", flush=True)


def main():
    if not __debug__ or {name for _, name in socket.if_nameindex()} != {"lo"}:
        raise SystemExit("requires an isolated loopback-only container")
    assert not Path("/var/run/docker.sock").exists()
    assert all(binary.is_file() for binary in [HOST, ORG, SHIM])
    os.umask(0o077)
    with tempfile.TemporaryDirectory(dir="/tmp") as temp:
        root = Path(temp)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        secret = secrets.token_hex(32)
        args = [ORG, "serve", "--data", root / "org", "--listen", f"127.0.0.1:{port}"]
        with service(root, "org", args, {"POD_ORG_BOOTSTRAP_TOKEN": secret}) as (org, _):
            until(org, lambda: request(port, "/healthz")["ok"], "Org listener", 30)
            exercise(root, port, *seed(port, secret))


if __name__ == "__main__":
    main()
