"""Device side of the optional, network-isolated Org Live integration test."""

import base64
import json
import os
import re
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from types import SimpleNamespace

from audio_central_loopback import Host, OWNER
from oracle_live_loopback import TONE, dial, encoded, select


def exchange(host, bearer):
    assert host.request("/peers") == []
    phone = host.pair("full")
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        info = host.request("/server-info")
        if any(profile["label"] == "Europe" for profile in info.get("routing_profiles", [])):
            break
        time.sleep(0.05)
    else:
        raise RuntimeError("Expected signed profile from the running Org")
    select(host, "org")
    for path in ("/server-info", "/agents/snapshot", "/oracle/status"):
        assert bearer not in json.dumps(host.request(path))
    device = SimpleNamespace(explicit=True, closed=threading.Event(), phone=phone)
    with dial(host, device) as sock:
        sock.send({"type": "session.input_audio.append", "audio": encoded(TONE)})
        reply = sock.expect("session.output_audio.delta")["delta"]
        pcm = base64.b64decode(reply, validate=True)
        assert pcm == b"\x00\x10\x00\xf0" * 1440
        assert sock.expect("session.input_transcript.delta")["delta"] == "hello"
        assert sock.expect("session.output_transcript.delta")["delta"] == "hi"
        sock.send({"type": "session.close"})
        sock.expect("session.closed")
    print("Paired device received 2880 PCM samples and both transcripts", flush=True)


def run():
    if not __debug__ or {name for _, name in socket.if_nameindex()} != {"lo"}:
        raise SystemExit("Run inside an isolated loopback-only network")
    settings = json.load(sys.stdin)
    origin = settings["org"]
    assert re.fullmatch(r"http://127\.0\.0\.1:[0-9]+", origin)
    bearer = settings["token"]
    assert re.fullmatch(r"pod_ht_[0-9a-f]+", bearer)
    binary = Path(sys.argv[1]).resolve(strict=True)
    shim = binary.with_name("clarp-shim")
    assert shim.is_file()
    os.umask(0o077)
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp)
        work = root / "work"
        work.mkdir()
        config = root / "config"
        config.mkdir()
        (config / "config.toml").write_text(
            "[gateway]\nenabled=true\nmanaged_mode=true\nallow_raw_models=false\n"
            f"base_url={json.dumps(origin)}\napi_key={json.dumps(bearer)}\n"
        )
        env = {
            "HOME": temp, "PATH": "/usr/bin:/bin", "CLARP_HOST_TOKEN": OWNER,
            "POD_ORG_URL": origin, "POD_ORG_TOKEN": bearer, "POD_HOST_MODE": "managed",
            "POD_ORG_PUBLIC_KEY": settings["public_key"], "CLARP_HEARTBEATS_DISABLED": "1",
        }
        command = [binary, "--listen", "127.0.0.1:0", "--launcher", "direct", "--accounts", "none",
                   "--data", root / "data", "--run", root / "run", "--cwd", work, "--shim", shim,
                   "--config", config]
        log = root / "diagnostics"
        with log.open("wb") as errors:
            process = subprocess.Popen(command, cwd=work, env=env, stdin=subprocess.DEVNULL,
                                       stdout=subprocess.DEVNULL, stderr=errors)
            try:
                deadline = time.monotonic() + 15
                while time.monotonic() < deadline:
                    match = re.search(rb"clarp-host listens on 127\.0\.0\.1:(\d+)", log.read_bytes())
                    if match:
                        exchange(Host(int(match[1])), bearer)
                        break
                    assert process.poll() is None, "Host exited before binding"
                    time.sleep(0.05)
                else:
                    raise RuntimeError("Host failed to listen")
            finally:
                process.terminate()
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
                    raise
                assert all(secret.encode() not in log.read_bytes() for secret in (OWNER, bearer))


if __name__ == "__main__":
    run()
