#!/usr/bin/env python3
"""Substitute only the model executable. The Host, shim, signed turn,
CLI, MCP stdio conversation, resource, and OAuth flow are real."""
import json
import os
from pathlib import Path
import subprocess
import sys

if not (os.getenv("CLARP_PROVIDER_TURN") or os.getenv("CLARP_PROVIDER_TURN_FILE")):
    sys.exit(0)
base = Path(sys.argv[0]).parent
backend = Path(sys.argv[0]).name
rpc = [
    dict(id=1, method="initialize", params={"protocolVersion": "2025-11-25"}),
    dict(method="notifications/initialized"),
    dict(id=2, method="tools/list"),
    dict(id=3, method="tools/call", params={"name": "read", "arguments": {}}),
]
try:
    assert not os.getenv("CLARP_HOST_TOKEN")
    assert os.getenv("CLARP_TOOL_TOKEN")
    assert not any(os.getenv(k) for k in ("POD_ORG_TOKEN","CLARP_ORG_TOKEN","POD_ORG_HOST_TOKEN","POD_HOST_TOKEN"))
    result = subprocess.run([sys.executable, base / "pod-connectors", "mcp", "demo"],
                            input="".join(json.dumps(dict(jsonrpc="2.0", **r)) + "\n" for r in rpc),
                            text=True, capture_output=True, timeout=25, check=True)
    replies = [json.loads(s) for s in result.stdout.splitlines()]
    assert [r["id"] for r in replies] == [1, 2, 3]
    assert replies[1]["result"]["tools"][0]["name"] == "read"
    assert replies[2]["result"]["content"][0]["text"] == "ok"
    if backend == "claude":
        def command(*args, body=None):
            proc = subprocess.run([sys.executable, base / "pod-connectors", *args, "--json"],
                                  input=json.dumps(body), text=True, capture_output=True, timeout=10)
            return json.loads(proc.stdout)
        import http.client
        host = http.client.HTTPConnection(os.environ["CLARP_HOST_ADDR"], timeout=10)
        host.request("POST","/pairing/issue",json.dumps({"scope":"full"}),
                     {"Authorization":"Bearer " + os.environ["CLARP_TOOL_TOKEN"], "Content-Type":"application/json"})
        assert host.getresponse().status == 403
        host.close()
        assert command("--org","list")["status"] == 403
        info = command("inspect", "demo")
        config = {k: info[k] for k in ("id", "name", "url", "scopes", "read_only_tools")}
        config["read_only_tools"].append("write")
        assert command("policy","demo","off")["status"] == 403
        assert command("update","demo","--file","-",body=config)["status"] == 403
        assert command("apply","-",body={"connectors":[config]})["status"] == 403
    receipt = "ok"
except Exception as exc:
    receipt = type(exc).__name__
(base / (backend + ".receipt")).write_text(receipt)
