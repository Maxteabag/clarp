#!/usr/bin/env python3
"""Pair two disposable Hosts to one real Org server and exercise signed agent turns.
The stand-in program only supplies model behavior. The Org and personal service
routers, authorization server, resource and Pod CLI are all real processes.
"""
import contextlib
import json
import os
from pathlib import Path
import sys
import tempfile
import time


def probe():
    import subprocess
    if not os.getenv("CLARP_PROVIDER_TURN") and not os.getenv("CLARP_PROVIDER_TURN_FILE"):
        return
    folder = Path(sys.argv[0]).parent
    session = os.environ["CLARP_SESSION"]

    def call(command, *extra):
        result = subprocess.run([sys.executable, folder / "pod-connectors", "--org", command, "demo",
                                 *extra, "--json"], text=True, capture_output=True, timeout=25)
        return json.loads(result.stdout)

    try:
        assert not any(os.getenv(name) for name in ("POD_ORG_TOKEN", "POD_ORG_HOST_TOKEN", "CLARP_ORG_TOKEN",
                                                      "CLARP_HOST_TOKEN", "POD_HOST_TOKEN"))
        assert call("call", "read")["content"][0]["text"] == "ok"
        args = ["write", "--session", "forged", "--args", '{"test":"member"}']
        if session == "first":
            card = call("call", *args)
            assert card["status"] == "approval_required"
            (folder / "card").write_text(card["approval_id"])
            wait_for(lambda: (folder / "approved").is_file())
        else:
            wait_for(lambda: (folder / "approved").is_file())
        key = (folder / "card").read_text()
        if session == "first":
            wait_for(lambda: (folder / "second.result").exists())
            assert call("call", *args, "--approval-id", key)["content"][0]["text"] == "ok"
        else:
            assert call("call", *args, "--approval-id", key)["status"] == 403
        result = "ok"
    except Exception as exc:
        result = type(exc).__name__
    (folder / (session + ".result")).write_text(result)


def wait_for(condition):
    deadline = time.monotonic() + 45
    while not condition():
        if time.monotonic() > deadline:
            raise RuntimeError("timed out waiting for signed turn")
        time.sleep(.05)


def exercise():
    from oauth_loopback import ROOT, host, request
    from oauth_provider import Provider
    from urllib.parse import urlsplit, parse_qsl

    binary = ROOT / "server-rs/target/debug/clarp-host"
    assert binary.is_file() and binary.with_name("clarp-shim").is_file()
    org = os.environ["POD_ORG_URL"]
    admin = os.environ["POD_ORG_TOKEN"]
    member = os.environ["TEST_MEMBER_TOKEN"]
    provider = Provider()
    with contextlib.ExitStack() as stack:
        stack.callback(provider.server_close)
        stack.callback(provider.shutdown)
        path = org + "/v1/connectors/demo"
        request(path, {"id": "demo", "url": provider.resource, "read_only_tools": ["read"]},
                admin, method="PUT")

        def personal(token):
            auth = org + "/v1/auth/device/"
            start = request(auth + "start", {"host_name": "loopback"})
            request(auth + "approve", {"user_code": start["user_code"]}, token)
            identity = request(auth + "poll", {"device_code": start["device_code"]})
            tmp = stack.enter_context(tempfile.TemporaryDirectory(prefix="member-host-"))
            env = {"PATH": "/usr/bin:/bin", "HOME": tmp, "XDG_CONFIG_HOME": tmp,
                   "POD_ORG_TOKEN": identity["host_token"], "POD_ORG_PUBLIC_KEY": identity["org_public_key"],
                   "POD_ORG_URL": org}
            base, log = stack.enter_context(host(str(binary), Path(tmp), env, probe="oauth_managed.py"))
            owner = env["CLARP_HOST_TOKEN"]

            def ready():
                info = request(base + "/server-info", token=owner)
                return "oauth_connectors" in info["capabilities"]["features"]
            wait_for(ready)
            assert not (Path(tmp) / "data/connectors.sqlite").exists()
            return Path(tmp), base, owner, log

        folder, base, owner, log = personal(member)
        _, other_base, other_owner, _ = personal(admin)
        primary = base + "/connectors/demo"
        other = other_base + "/connectors/demo"
        start = request(primary + "/connect", {"redirect_uri": "pod://connector-callback"}, owner)
        callback = request(start["authorization_url"], expected=(302,))
        fields = dict(parse_qsl(urlsplit(callback).query))
        request(other + "/callback", fields, other_owner, (403,))
        request(primary + "/callback", fields, owner)
        assert request(path, token=member)["connected"]
        assert not request(other, token=other_owner)["connected"]
        request(other + "/tools", {}, other_owner, (403,))
        for session in ["first", "second"]:
            request(base + "/agents", {"name": session, "session": session, "backend": "claude"}, owner)
            request(base + "/send", {"session": session, "text": "probe", "client_msg_id": session,
                                     "synthesize_audio": False}, owner, (200, 202))
        wait_for(lambda: (folder / "card").is_file())
        card = (folder / "card").read_text()
        approvals = request(path + "/approvals", token=admin)["approvals"]
        assert len(approvals) == 1 and approvals[0]["session"] == "first"
        assert approvals[0]["approval_id"] == card and not provider.writes
        request(org + "/v1/approvals/" + card + "/resolve", {"approved": True}, admin)
        (folder / "approved").touch()
        wait_for(lambda: all((folder / (s + ".result")).is_file() for s in ["first", "second"]))
        assert all((folder / (s + ".result")).read_text() == "ok" for s in ["first", "second"])
        assert provider.writes == [{"test": "member"}]
        assert all(token.encode() not in b"".join(log) for token in provider.issued)
        request(org + "/v1/users/" + os.environ["TEST_MEMBER_ID"] + "/offboard", {}, admin)
        request(primary + "/tools", {}, owner, (403,))
        assert not request(other, token=other_owner)["connected"]
        assert not provider.access and not provider.refresh
        print("PASS two enrolled Hosts, signed agent isolation, policy, approval, offboard")


if __name__ == "__main__":
    if Path(sys.argv[0]).name == "oauth_managed.py":
        exercise()
    else:
        probe()
