"""Run inside an isolated, networkless container with a Host, shim and MP3 fixture.

Usage: python3 audio_central_loopback.py /bin-dir/clarp-host /fixture/tone.mp3
Only the scripted backend is used. No live account, configuration or provider is read.
"""
import concurrent.futures
import contextlib
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer

ACCOUNT = "11111111-2222-4333-8444-555555555555"
CODE = f"clm1.{ACCOUNT}." + "a" * 64
CREDENTIAL = f"cav1.{ACCOUNT}." + "b" * 16 + "." + "c" * 64
PRIVATE = "synthetic-private-preview"
OWNER = secrets.token_hex(32)
STATUS = "/audio-central/status"
CLAIM = "/audio-central/claim"
DISCONNECT = "/audio-central/disconnect"
ENGINES = "/tts/providers"
ENGINE = {"provider": "audio-central", "fallback": "none"}
FLUX = "flux-haley-en"


class Worker(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def reply(self, status, payload, **headers):
        binary = isinstance(payload, bytes)
        body = payload if binary else json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "audio/mpeg" if binary else "application/json")
        self.send_header("Content-Length", str(len(body)))
        for name, value in headers.items():
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(body)

    def dispatch(self):
        fixture = self.server
        fixture.requests.append(self.path)
        size = int(self.headers.get("Content-Length", 0))
        data = json.loads(self.rfile.read(size)) if size else {}
        if self.path == "/trap":
            return self.reply(500, {})
        if self.path == f"/v2/speak?model={FLUX}&encoding=mp3":
            assert self.headers.get("Authorization") == "Token synthetic-personal"
            assert "Idempotency-Key" not in self.headers
            assert data == {"text": "personal sample"}
            return self.reply(200, fixture.audio)
        if fixture.failure:
            return self.reply(fixture.failure, {"error": CREDENTIAL, "text": PRIVATE},
                              Location=fixture.origin + "/trap")
        if self.command == "POST" and self.path == "/v1/computers/claim":
            assert "Authorization" not in self.headers
            assert data == {"claimCode": fixture.code, "computerId": fixture.computer}
            fixture.valid = True
            return self.reply(200, {"accountId": ACCOUNT, "computerId": fixture.computer,
                                    "credential": CREDENTIAL})
        assert self.headers.get("Authorization") == f"Bearer {CREDENTIAL}"
        if not fixture.valid:
            return self.reply(401, {"error": CREDENTIAL})
        if self.command == "GET" and self.path == "/v1/usage":
            return self.reply(200, {"accountId": ACCOUNT, "secret": CREDENTIAL})
        if self.command == "DELETE" and self.path == "/v1/computers/" + fixture.computer:
            fixture.valid = False
            return self.reply(200, {"revoked": True})
        if self.command == "POST" and self.path == "/v1/tts":
            key = self.headers.get("Idempotency-Key", "")
            assert re.fullmatch("[0-9a-f]{64}", key)
            assert set(data) == {"provider", "model", "language", "text"}
            assert (data["provider"], data["model"], data["language"]) == fixture.voice
            assert data["text"]
            fixture.keys.append(key)
            if key in fixture.billed:
                return self.reply(409, {"error": "generation_already_used"})
            fixture.billed.add(key)
            if data["text"] == "lost reply":
                self.close_connection = True
                return
            fixture.turn_seen |= "spoken-regression" in data["text"]
            headers = {} if fixture.no_generation else {"X-Clarp-Generation-Id": secrets.token_hex(16)}
            return self.reply(200, fixture.audio, **headers)
        raise AssertionError("unexpected Worker path or method")

    def do_POST(self):
        try:
            self.dispatch()
        except Exception as exc:
            self.server.errors.append(type(exc).__name__)
            self.reply(500, {})

    do_GET = do_DELETE = do_POST


class Host:
    def __init__(self, port):
        self.port = port

    def request(self, path, data=None, token=OWNER, expected=(200,), headers=None, audio=False):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=40)
        fields = {"Content-Type": "application/json", **(headers or {})}
        if token:
            fields["Authorization"] = "Bearer " + token
        body = json.dumps(data).encode() if data is not None else None
        try:
            conn.request("POST" if body else "GET", path, body, fields)
            response = conn.getresponse()
            raw = response.read()
            assert response.status != 404, f"missing route {path}"
            assert response.status in expected, f"{path} returned {response.status}, expected {expected}"
            assert CREDENTIAL.encode() not in raw and CODE.encode() not in raw
            if audio:
                assert response.getheader("Content-Type").split(";")[0] == "audio/mpeg"
                return raw
            assert PRIVATE.encode() not in raw
            return json.loads(raw)
        finally:
            conn.close()

    def pair(self, scope):
        code = self.request("/pairing/issue", {"scope": scope, "device_name": "fixture",
                                                "url": f"http://127.0.0.1:{self.port}"})["code"]
        paired = self.request("/pairing/exchange", {"code": code}, "", (201,))
        assert paired["device"]["scope"] == scope
        return paired["device"]["token"]


@contextlib.contextmanager
def launch(root, fixture, provider="deepgram", model=FLUX, language="en-US", test=True):
    binary = Path(sys.argv[1]).resolve()
    shim = binary.with_name("clarp-shim")
    assert shim.is_file()
    fixture.voice = (provider, model, language)
    work = root / "work"
    work.mkdir(exist_ok=True)
    env = {"HOME": str(root), "PATH": "/usr/bin:/bin", "CLARP_HOST_TOKEN": OWNER,
           "CLARP_AUDIO_CENTRAL_PROVIDER": provider, "CLARP_AUDIO_CENTRAL_MODEL": model,
           "CLARP_AUDIO_CENTRAL_LANGUAGE": language,
           "DEEPGRAM_API_KEY": "synthetic-personal", "CLARP_DEEPGRAM_VOICE_ENDPOINT": fixture.origin,
           "CLARP_AUDIO_CENTRAL_TEST_URL" if test else "CLARP_AUDIO_CENTRAL_URL": fixture.origin}
    cmd = [binary, "--data", root / "data", "--run", root / "run", "--cwd", work,
           "--listen", "127.0.0.1:0", "--launcher", "direct", "--shim", shim]
    log = root / "host.log"
    with log.open("wb") as stderr:
        process = subprocess.Popen(cmd, cwd=work, env=env, stdin=subprocess.DEVNULL,
                                   stdout=subprocess.DEVNULL, stderr=stderr)
        try:
            deadline = time.monotonic() + 60
            while time.monotonic() < deadline:
                match = re.search(rb"clarp-host listens on 127\.0\.0\.1:(\d+)", log.read_bytes())
                if match:
                    break
                assert process.poll() is None, "disposable Host exited before listening"
                time.sleep(0.05)
            else:
                raise AssertionError("disposable Host failed to start")
            host = Host(int(match[1]))
            assert host.request("/peers") == []
            info = host.request("/server-info")
            if fixture.computer:
                assert fixture.computer == info["server_id"]
            fixture.computer = info["server_id"]
            yield host
        finally:
            process.terminate()
            try:
                process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
                raise
            for private in (CREDENTIAL, OWNER, fixture.code, PRIVATE, "synthetic-personal"):
                assert private.encode() not in log.read_bytes(), "sensitive Host log"
            assert not fixture.errors, fixture.errors
            assert "/trap" not in fixture.requests, "followed redirect"


def claim_body(worker):
    return {"claim_code": worker.code, "central_url": worker.origin}


def provision(root, worker):
    with launch(root, worker, test=False) as host:
        host.request(CLAIM, claim_body(worker), expected=(400,))
        assert not worker.requests
    with launch(root, worker) as host:
        before = host.request(STATUS)
        assert before == {"configured": False, "selected": False, "model": FLUX,
                          "url": worker.origin, "error": None}
        assert host.request("/server-info")["contract"]["features"]["audio_central"] >= 244
        byok = host.request(ENGINES)["provider"]
        full = host.pair("full")
        limited = host.pair("limited")
        for path, body in ((CLAIM, claim_body(worker)), (STATUS, None), (DISCONNECT, {})):
            host.request(path, body, limited, (403,))
            host.request(path, body, full, (403,), {"X-Clarp-Peer": "fixture"})
            host.request(path, body, OWNER, (403,), {"X-Clarp-Turn": "fixture"})
            host.request(path, body, "", (401,))
            host.request(path, body, "", (403,), {"Cookie": "claude_pwa_token=" + OWNER})
        host.request(ENGINES, ENGINE, expected=(409,))
        for suffix in ("/trap", "@example.invalid", "?x", "#fragment"):
            host.request(CLAIM, {**claim_body(worker), "central_url": worker.origin + suffix}, expected=(400,))
        assert not worker.requests
        worker.failure = 401
        host.request(CLAIM, claim_body(worker), expected=(400,))
        assert not (root / "data/audio-central.json").exists()
        worker.failure = 307
        host.request(CLAIM, claim_body(worker), expected=(502,))
        worker.failure = 0
        worker.requests.clear()
        with concurrent.futures.ThreadPoolExecutor(2) as pool:
            answers = list(pool.map(lambda token: host.request(CLAIM, claim_body(worker), token),
                                    [OWNER, full]))
        assert answers[0] == answers[1] == {"connected": True, "computer_id": worker.computer,
                                            "account_id": ACCOUNT, "restart_scheduled": False}
        count = len(worker.requests)
        other = {**claim_body(worker), "claim_code": CODE.replace(ACCOUNT, "2" * 36)}
        host.request(CLAIM, other, expected=(409,))
        assert len(worker.requests) == count
        assert worker.requests.count("/v1/computers/claim") == 1
        assert host.request(ENGINES)["provider"] == byok
        assert not host.request(STATUS)["selected"]
        host.request(ENGINES, {"provider": "deepgram", "fallback": "none"})
        charges = len(worker.billed)
        sample = host.request("/preview", {"voice_id": FLUX, "text": "personal sample"})
        assert host.request(sample["url"], audio=True) == worker.audio
        assert len(worker.billed) == charges and worker.requests[-1].startswith("/v2/speak?")
        print("PASS personal Deepgram still uses its own endpoint and key")
        link = root / "data/audio-central.json"
        assert link.stat().st_mode & 0o777 == 0o600
        assert CODE not in link.read_text()
        assert host.request(STATUS, token=full)["configured"]
        host.request(ENGINES, ENGINE, limited, (403,))
        host.request(ENGINES, ENGINE, full, (403,), {"X-Clarp-Peer": "fixture"})
        host.request(ENGINES, {**ENGINE, "fallback": "deepgram"}, expected=(400,))
        host.request(ENGINES, {"provider": "deepgram", "fallback": "audio-central"}, expected=(400,))
        selected = host.request(ENGINES, ENGINE, full)
        assert selected["provider"] == "audio-central"
        assert host.request(STATUS)["selected"]
        assert host.request("/voice-catalog")["voice_available"]
        print("PASS pinned origin, authenticated full device, owner, limited, peer, duplicate claim and explicit selection")
        return full, limited


def playback(host, worker, token):
    model = worker.voice[1]
    post = {"voice_id": model, "text": PRIVATE, "session": "fixture"}
    response = host.request("/preview", post, token)
    assert response["ok"]
    played = host.request(response["url"], token=token, audio=True)
    assert played == worker.audio
    print("PASS", worker.voice[0], "POST /preview -> GET /audio, bytes", len(played),
          "sha256", hashlib.sha256(played).hexdigest())


def scripted_turn(host, worker, limited, full):
    agent = host.request("/agents", {"name": "Echo", "backend": "scripted"}, expected=(200, 201))
    session = agent["session"]
    speech = agent["agent"]["voice_profile"]["speech"]
    assert speech["provider"] == "audio-central" and speech["voice_id"] == FLUX
    assert not speech["streaming"]
    body = {"session": session, "text": "<speak>spoken-regression</speak>",
            "client_msg_id": "managed-one", "synthesize_audio": True}
    charges = len(worker.billed)
    host.request("/send", body, limited, (403,))
    host.request("/send", body, full, (403,), {"X-Clarp-Peer": "fixture"})
    host.request("/send", body, full, (200, 202))
    deadline = time.monotonic() + 45
    while time.monotonic() < deadline:
        events = host.request("/clips/recoverable?session=" + session)["events"]
        if events:
            clip = events[0]["clip_id"]
            assert host.request(f"/clips/{clip}/complete.mp3", audio=True) == worker.audio
            break
        time.sleep(0.1)
    else:
        raise AssertionError(f"no scripted clip, reached Worker = {worker.turn_seen}")
    assert worker.turn_seen and len(worker.billed) == charges + 1
    print("PASS scripted /send -> managed speaker -> /clips/.../complete.mp3")


def lifecycle(root, worker, full, limited):
    with launch(root, worker) as host:
        assert host.request(STATUS, token=full)["selected"]
        row = next(row for row in host.request(ENGINES)["providers"] if row["id"] == "audio-central")
        assert row["available"] and row["selected"] and not row["can_fallback"]
        item = row["voices"][0]
        assert item["provider"] == "audio-central" and item["current"] and item["description"]
        path = "/voice-preview?provider=audio-central&id=" + FLUX
        assert item["preview_url"] == path
        host.request(path, token=limited, expected=(403,))
        host.request(path, token=full, expected=(403,), headers={"X-Clarp-Peer": "fixture"})
        host.request("/preview", {"voice_id": FLUX}, full, (403,), {"X-Clarp-Peer": "fixture"})
        host.request("/preview", {"voice_id": "other"}, full, (400,))
        assert not worker.billed
        with concurrent.futures.ThreadPoolExecutor(2) as pool:
            previews = list(pool.map(lambda t: host.request(path, token=t, audio=True), [full, OWNER]))
        assert previews == [worker.audio] * 2 and len(worker.keys) == 1
        playback(host, worker, full)
        replay = {"voice_id": FLUX, "text": PRIVATE, "session": "fixture"}
        host.request("/preview", replay, full, (409,))
        assert worker.keys[-1] == worker.keys[-2] and len(worker.billed) == 2
        print("PASS restart, cached concurrent voice previews and stable Worker replay key")
        scripted_turn(host, worker, limited, full)
        for upstream, expected in [(402, 402), (403, 403), (429, 429), (503, 502), (307, 502)]:
            count = len(worker.requests)
            worker.failure = upstream
            host.request("/preview", {"voice_id": FLUX, "text": PRIVATE}, expected=(expected,))
            assert worker.requests[count:] == ["/v1/tts"]
        worker.failure = 503
        status = host.request(STATUS)
        assert status["configured"] and status["error"] == "audio_central_unavailable"
        worker.failure = 0
        worker.no_generation = True
        host.request("/preview", {"voice_id": FLUX, "text": "missing generation"}, expected=(502,))
        worker.no_generation = False
        assert host.request(STATUS)["error"] is None
        print("PASS transient, quota, inactive subscription, rate limit, redirect and generation failures")
        lost = {"voice_id": FLUX, "text": "lost reply"}
        before = len(worker.billed)
        host.request("/preview", lost, expected=(502,))
        assert len(worker.billed) == before + 1
    with launch(root, worker) as host:
        host.request("/preview", lost, expected=(409,))
        assert worker.keys[-1] == worker.keys[-2] and len(worker.billed) == before + 1
        print("PASS accepted charge with lost reply, same idempotency key after restart")
    for voice in [("google", "nb-NO-Chirp3-HD-Aoede", "nb-NO"),
                  ("azure", "nb-NO-PernilleNeural", "nb-NO"),
                  ("cartesia", "00000000-0000-4000-8000-000000000001", "nb-NO")]:
        with launch(root, worker, *voice) as host:
            assert host.request(STATUS)["model"] == voice[1]
            playback(host, worker, full)
    with launch(root, worker, "elevenlabs", "not-managed") as host:
        count = len(worker.requests)
        status = host.request(STATUS)
        assert status["error"] == "audio_central_invalid_voice" and not status["configured"]
        assert count == len(worker.requests)
    link = root / "data/audio-central.json"
    old = link.read_bytes()
    link.chmod(0o644)
    with launch(root, worker) as host:
        count = len(worker.requests)
        assert host.request(STATUS)["error"] == "audio_central_storage_error"
        assert len(worker.requests) == count
    link.chmod(0o600)
    tampered = json.loads(old)
    tampered["origin"] += "/trap"
    link.write_text(json.dumps(tampered))
    with launch(root, worker) as host:
        count = len(worker.requests)
        assert host.request(STATUS)["error"] == "audio_central_disconnect_first"
        assert len(worker.requests) == count
    link.write_bytes(old)
    with launch(root, worker) as host:
        worker.valid = False
        status = host.request(STATUS)
        assert not status["configured"] and status["error"] == "audio_central_revoked"
        assert not (root / "data/audio-central.json").exists()
        worker.code = CODE + "e"
        host.request(CLAIM, claim_body(worker), full)
        worker.valid = False
        host.request("/preview", {"voice_id": FLUX, "text": "revoked"}, expected=(409,))
        assert not host.request(STATUS)["configured"]
        worker.code = CODE + "d"
        host.request(CLAIM, claim_body(worker), full)
        worker.failure = 503
        host.request(DISCONNECT, {}, full, (502,))
        worker.failure = 0
    with launch(root, worker) as host:
        status = host.request(STATUS)
        assert not status["configured"] and status["error"] == "audio_central_disconnect_pending"
        count = len(worker.requests)
        host.request("/preview", {"voice_id": FLUX}, expected=(502,))
        assert len(worker.requests) == count
        host.request(DISCONNECT, {}, full)
        assert not worker.valid
        host.request(DISCONNECT, {})
        assert len(worker.requests) == count + 1
        assert not (root / "data/audio-central.json").exists()
        assert not host.request(STATUS)["configured"]
        assert not host.request("/voice-catalog")["voice_available"]
        print("PASS denied unmanaged provider, revoked credential, durable failed disconnect and idempotent retry")


def main():
    if not __debug__:
        raise RuntimeError("assertions required")
    if not Path("/.dockerenv").exists() or set(os.listdir("/sys/class/net")) != {"lo"}:
        raise RuntimeError("only run inside a networkless fixture container")
    with tempfile.TemporaryDirectory() as folder, HTTPServer(("127.0.0.1", 0), Worker) as worker:
        worker.audio = Path(sys.argv[2]).read_bytes()
        assert worker.audio
        worker.origin = f"http://127.0.0.1:{worker.server_port}"
        worker.computer = None
        worker.code = CODE
        worker.valid = worker.turn_seen = worker.no_generation = False
        worker.billed = set()
        worker.keys, worker.requests, worker.errors = [], [], []
        worker.failure = 0
        thread = threading.Thread(target=worker.serve_forever)
        thread.start()
        try:
            root = Path(folder)
            full, limited = provision(root, worker)
            lifecycle(root, worker, full, limited)
        finally:
            worker.shutdown()
            thread.join()


if __name__ == "__main__":
    main()
