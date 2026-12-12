"""Real Host and WebSocket transports, synthetic Org and Voice peers only.

Append --profile for just the managed Oracle contract and policy checks.
Inside a loopback-only network namespace run
python3 -B tools/tests/oracle_live_loopback.py target/debug/clarp-host
with clarp-shim beside the Host. The signed policy fixtures require OpenSSL 3.
"""
import base64
import concurrent.futures
import contextlib
import hashlib
import json
import math
import os
from pathlib import Path
import re
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from http.server import ThreadingHTTPServer

from audio_central_loopback import ACCOUNT, CLAIM, CODE, CREDENTIAL, DISCONNECT, Host, OWNER, Worker

PICKER = "/oracle/voice-provider?provider_models=1"
LIVE = "/v1/live/gemini/ws"
ORG = "synthetic-org-user-host"
NEXT = CREDENTIAL[:-1] + "d"
GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


def encoded(data):
    return base64.b64encode(data).decode()


def accept(key):
    return encoded(hashlib.sha1((key + GUID).encode()).digest())


def pcm(count, rate):
    return struct.pack(f"<{count}h", *(round(8000 * math.sin(2 * math.pi * 500 * i / rate))
                                       for i in range(count)))


TONE = pcm(2880, 24000)
TURN = {
    "serverContent": {
        "modelTurn": {"parts": [{"inlineData": {
            "mimeType": "audio/pcm;rate=24000", "data": encoded(TONE)}}]},
        "inputTranscription": {"text": "hello"},
        "outputTranscription": {"text": "hi"},
        "turnComplete": True,
    },
    "usageMetadata": {
        "promptTokensDetails": [{"modality": "TEXT", "tokenCount": 1}],
        "responseTokensDetails": [{"modality": "AUDIO", "tokenCount": 1}],
    },
}


class Socket:
    def __init__(self, stream, reader, client):
        self.stream = stream
        self.reader = reader
        self.client = client
        stream.settimeout(10)

    def send(self, obj, opcode=1):
        payload = json.dumps(obj).encode() if opcode == 1 else obj
        size = len(payload)
        mask = os.urandom(4) if self.client else b""
        head = bytes([128 | opcode, (128 if mask else 0) | min(size, 126)])
        if size >= 126:
            head += struct.pack("!H", size)
        if mask:
            payload = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
        self.stream.sendall(head + mask + payload)

    def read(self):
        while True:
            header = self.reader.read(2)
            if not header:
                return None
            op, size = header
            assert op & 128 and bool(size & 128) != self.client
            size &= 127
            if size == 126:
                size = struct.unpack("!H", self.reader.read(2))[0]
            assert size != 127
            mask = b"" if self.client else self.reader.read(4)
            raw = self.reader.read(size)
            if mask:
                raw = bytes(b ^ mask[i % 4] for i, b in enumerate(raw))
            if op == 136:
                return None
            if op == 137:
                self.send(raw, 10)
                continue
            assert op == 129
            return json.loads(raw)

    def expect(self, kind):
        for _ in range(25):
            event = self.read()
            assert event is not None, f"early close before {kind}"
            if event["type"] == kind:
                return event
        raise AssertionError(f"missing {kind}")


def signed_policy(root, overrides):
    key, payload = root / "test.key", root / "policy"
    bundle = {"org_id": "fixture", "revision": 7, "issued_at": 1, "user_id": "fixture",
              "effective_classification": "internal", "managed_mode": True, **overrides}
    payload.write_text(json.dumps(bundle, sort_keys=True, separators=(",", ":")))
    subprocess.run(["openssl", "genpkey", "-algorithm", "ED25519", "-out", key], check=True)
    public = subprocess.check_output(["openssl", "pkey", "-in", key, "-pubout", "-outform", "DER"])
    bundle["signature"] = encoded(subprocess.check_output(
        ["openssl", "pkeyutl", "-sign", "-rawin", "-inkey", key, "-in", payload]))
    key.unlink()
    return bundle, encoded(public[-32:])


class Proxy(Worker):
    protocol_version = "HTTP/1.1"

    def dispatch(self):
        f = self.server
        if self.path == "/v1/bundle":
            assert self.headers["Authorization"] == "Bearer " + ORG
            return self.reply(200, f.bundle)
        if self.path == "/v1/computers/claim":
            data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            assert data["computerId"] == f.computer and data["claimCode"] == f.code
            assert "Authorization" not in self.headers
            return self.reply(200, {"accountId": ACCOUNT, "computerId": f.computer,
                                    "credential": f.credential})
        if f.byok and self.path.startswith("/trap?key="):
            assert "Authorization" not in self.headers
            assert self.path == "/trap?key=" + "".join(f"%{b:02X}" for b in b"synthetic-personal")
        elif self.path != LIVE:
            assert self.path in ("/v1/usage", f"/v1/computers/{f.computer}")
            assert self.headers["Authorization"] == "Bearer " + f.credential
            return self.reply(200, {"revoked": True, "charactersCommitted": 0, "charactersReserved": 0})
        f.dials += 1
        assert self.command == "GET" and self.headers["Upgrade"].lower() == "websocket"
        if not f.byok:
            assert self.headers.get_all("Authorization") == ["Bearer " + f.expected]
        assert "Origin" not in self.headers
        if f.reject:
            f.at_rejection.set()
            assert f.release_rejection.wait(10)
            return self.reply(f.reject, {"error": f.expected}, Location=f.origin + "/trap")
        self.send_response(101)
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", accept(self.headers["Sec-WebSocket-Key"]))
        self.end_headers()
        self.close_connection = True
        peer = Socket(self.connection, self.rfile, False)
        try:
            setup = peer.read()
            if f.byok:
                assert setup["setup"]["model"].startswith("models/")
                assert setup["setup"]["tools"]
            else:
                assert set(setup) == {"setup"} and set(setup["setup"]) == {"podOracle"}
                profile = setup["setup"]["podOracle"]
                assert set(profile) == {"version", "instructions"} and profile["version"] == 1
                words = profile["instructions"]
                assert "delegate_to_agent" in words and "direct-to-primary" in words
                assert 0 < len(words.encode()) <= 32768
                assert all(secret not in words for secret in (ORG, OWNER, CREDENTIAL, f.phone))
                assert "[Host, context]" in words
                f.instructions.append(words)
            if f.stall:
                f.setup.set()
                assert peer.read() is None
                return
            peer.send({"setupComplete": {}} if f.byok else f.ack)
            if f.split:
                peer.send({"podOracleReady": 1})
            outstanding = set()
            while (event := peer.read()) is not None:
                f.inputs.append(event)
                if "toolResponse" in event:
                    results = event["toolResponse"]["functionResponses"]
                    assert len(results) == 1 and results[0]["id"] == "call-1"
                    assert results[0]["id"] in outstanding
                    outstanding.remove(results[0]["id"])
                    assert results[0]["name"] == "delegate_to_agent"
                    assert results[0]["response"]["result"]
                    f.answered.set()
                elif "clientContent" in event:
                    assert not f.byok
                    context = event["clientContent"]
                    assert isinstance(context["turnComplete"], bool)
                    assert context["turns"][0]["role"] == "user"
                    assert context["turns"][0]["parts"][0]["text"].startswith("[Host, ")
                    f.context.set()
                else:
                    for call in f.turn.get("toolCall", {}).get("functionCalls", []):
                        assert call["id"] not in outstanding
                        outstanding.add(call["id"])
                    peer.send(f.turn)
        finally:
            f.closed.set()


@contextlib.contextmanager
def launch(org=False, personal=False, suffix="", policy=None, pin_suffix=""):
    binary = Path(sys.argv[1]).resolve()
    shim = binary.with_name("clarp-shim")
    assert shim.is_file()
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Proxy) as f:
        root = Path(tmp)
        f.origin = f"http://127.0.0.1:{f.server_port}"
        f.code, f.credential = CODE, CREDENTIAL
        f.expected = ORG if org else CREDENTIAL
        f.closed, f.dials, f.reject = threading.Event(), 0, 0
        f.errors, f.inputs, f.turn = [], [], TURN
        f.at_rejection, f.release_rejection = threading.Event(), threading.Event()
        f.release_rejection.set()
        f.byok = False
        f.explicit, f.stall, f.split = False, False, False
        f.instructions, f.ack = [], {"setupComplete": {}, "podOracleReady": 1}
        f.setup, f.answered, f.context = threading.Event(), threading.Event(), threading.Event()
        thread = threading.Thread(target=f.serve_forever)
        thread.start()
        config = root / "config.toml"
        gateway = ('[gateway]\nenabled=true\nmanaged_mode=true\n'
                   f'base_url="{f.origin}{pin_suffix}"\napi_key="{ORG}"\n') if org else ""
        config.write_text(gateway + suffix)
        env = {"HOME": tmp, "PATH": "/usr/bin:/bin", "CLARP_HOST_TOKEN": OWNER,
               "CLARP_AUDIO_CENTRAL_TEST_URL": f.origin}
        if policy is not None:
            f.bundle, public = signed_policy(root, policy)
            env.update(POD_ORG_URL=f.origin, POD_ORG_TOKEN=ORG, POD_ORG_PUBLIC_KEY=public)
        if personal:
            trap = f.origin.replace("http:", "ws:") + "/trap"
            env.update(GEMINI_API_KEY="synthetic-personal", OPENAI_API_KEY="synthetic-personal",
                       CLARP_GEMINI_LIVE_ENDPOINT=trap, CLARP_LIVE_ENDPOINT=trap)
        work = root / "work"
        work.mkdir()
        cmd = [binary, "--data", root / "data", "--run", root / "run", "--cwd", work,
               "--listen", "127.0.0.1:0", "--launcher", "direct", "--shim", shim,
               "--speech-keys", config]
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
                    assert process.poll() is None, "Host failed to start"
                    time.sleep(0.05)
                else:
                    raise AssertionError("Host did not listen")
                host = Host(int(match[1]))
                assert host.request("/peers") == []
                f.computer = host.request("/server-info")["server_id"]
                f.phone = host.pair("full")
                if policy is not None:
                    while b"org policy bundle updated (rev=7" not in log.read_bytes():
                        assert time.monotonic() < deadline, "signed policy not installed"
                        time.sleep(0.05)
                f.config = config
                yield host, f
            finally:
                f.shutdown()
                thread.join()
                process.terminate()
                try:
                    process.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
                    raise
                for secret in (ORG, OWNER, CODE, CREDENTIAL, NEXT, "synthetic-personal"):
                    assert secret.encode() not in log.read_bytes(), "private Host diagnostic"
                assert not f.errors, f.errors


@contextlib.contextmanager
def dial(host, f, status=101, ready=True):
    f.closed.clear()
    key = encoded(os.urandom(16))
    with socket.create_connection(("127.0.0.1", host.port), timeout=15) as stream:
        query = "?delegation_strategy=direct_contact" if f.explicit else ""
        stream.sendall((f"GET /oracle/v2{query} HTTP/1.1\r\nHost: 127.0.0.1:{host.port}\r\n"
                        f"Authorization: Bearer {f.phone}\r\nUpgrade: websocket\r\n"
                        f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\n"
                        "Sec-WebSocket-Version: 13\r\n\r\n").encode())
        with stream.makefile("rb") as reader:
            got = int(reader.readline().split()[1])
            assert got == status, f"expected {status}, received {got}"
            headers = []
            while (line := reader.readline()) != b"\r\n":
                assert line and len(headers) < 100
                headers.append(line)
            if got != 101:
                yield None
                return
            assert accept(key).encode() in b"".join(headers)
            phone = Socket(stream, reader, True)
            if ready:
                assert phone.expect("session.started")["session"]["provider"] == "gemini"
            yield phone


def claim(host, f):
    assert host.request(CLAIM, {"claim_code": f.code, "central_url": f.origin})["connected"]


def select(host, source):
    initial = host.request(PICKER)
    assert "gemini" in initial["available"], "Gemini missing without personal key"
    assert initial["provider"] == "gemini" and host.request("/oracle/status")["v2"]["available"]
    choice = host.request(PICKER, {"provider": "gemini"})
    assert choice["provider"] == "gemini" and choice["gemini"]["source"] == source
    status = host.request("/oracle/status")["v2"]
    assert status["available"] and status["voice_provider"] == "gemini"
    assert status["direct_contact_available"] and status["context_memory"]
    assert status["context_reset"] and status["tools"]
    for secret in (ORG, CREDENTIAL, NEXT):
        assert secret not in json.dumps([choice, status, host.request("/agents/snapshot")])


def talk(org):
    with launch(org) as (host, f):
        if not org:
            claim(host, f)
        select(host, "org" if org else "audio-central")
        with dial(host, f) as phone:
            for event in ({"type": "session.input_text.append", "text": "hello"},
                          {"type": "session.input_audio.append", "audio": encoded(TONE)}):
                phone.send(event)
                if "text" in event:
                    assert phone.expect("session.input_transcript.delta")["delta"] == "hello"
                assert phone.expect("session.output_audio.delta")["delta"] == encoded(TONE)
                if "audio" in event:
                    assert phone.expect("session.input_transcript.delta")["delta"] == "hello"
                assert phone.expect("session.output_transcript.delta")["delta"] == "hi"
            phone.send({"type": "session.close"})
            phone.expect("session.closed")
            assert f.closed.wait(3)
        assert f.dials == 1 and len(f.inputs) == 2
        assert f.inputs[0] == {"realtimeInput": {"text": "hello"}}
        audio = f.inputs[1]["realtimeInput"]["audio"]
        assert audio["mimeType"] == "audio/pcm;rate=16000"
        samples = struct.unpack("<1920h", base64.b64decode(audio["data"], validate=True))
        assert max(samples) > 7000 and min(samples) < -7000
        # Skip the filter's startup transient. Compare every remaining sample
        # against the analytic 500 Hz waveform including the FIR group delay.
        errors = [abs(y - 8000 * math.sin(2 * math.pi * 500 * (1.5 * i - 14) / 24000))
                  for i, y in enumerate(samples) if i >= 32]
        assert max(errors) < 50, f"peak PCM error {max(errors):.2f}"
        print("PCM", len(samples), "samples, peak steady-state error", round(max(errors), 2))
    print("PASS", "Org" if org else "Worker", "setup, text, PCM, transcripts and clean close")
    return base64.b64decode(audio["data"])


def rejected(org, status):
    with launch(org, personal=True) as (host, f):
        claim(host, f)
        select(host, "org" if org else "audio-central")
        f.reject = status
        with dial(host, f, 502):
            pass
        assert f.dials == 1 and not f.inputs
        if status == 401 and not org:
            assert not host.request("/oracle/status")["v2"]["available"]
            assert "gemini" not in host.request(PICKER)["available"]
            with dial(host, f, 403):
                pass
            assert f.dials == 1
    print("PASS", "Org" if org else "Worker", status, "fail closed with personal keys present")


def revoke(action):
    org = action in ("settings", "rotate", "cancel", "tool", "pcm", "goaway")
    with launch(org, personal=True) as (host, f):
        claim(host, f)
        select(host, "org" if org else "audio-central")
        with dial(host, f) as phone:
            if action == "disconnect":
                host.request(DISCONNECT, {})
            elif action == "replace":
                f.code = CODE[:-1] + "f"
                f.credential = NEXT
                claim(host, f)
            elif action == "provider":
                host.request(PICKER, {"provider": "openai"})
            elif action == "settings":
                f.config.write_text(f.config.read_text() + "\n[oracle]\nuse_subscription=false\n")
            elif action == "rotate":
                f.config.write_text(f.config.read_text().replace(ORG, "test-rotated"))
            elif action == "cancel":
                phone.send(b"", 8)
            else:
                f.turn = {
                    "tool": {"toolCall": {"functionCalls": [{
                        "id": "unsafe", "name": "undeclared_tool", "args": {"request": "hello"}}]}},
                    "pcm": {"serverContent": {"modelTurn": {"parts": [
                        {"inlineData": {"mimeType": "audio/pcm;rate=16000", "data": encoded(TONE)}}]}}},
                    "goaway": {"goAway": {"timeLeft": "0s"},
                               "sessionResumptionUpdate": {"resumable": True, "newHandle": "test"}},
                }[action]
                phone.send({"type": "session.input_text.append", "text": "hello"})
            if action != "cancel":
                assert phone.expect("error")["error"]["message"] == "Oracle v2 disconnected"
            assert f.closed.wait(3), "upstream was not released"
        assert f.dials == 1
        if action == "replace":
            f.expected = NEXT
            with dial(host, f) as phone:
                phone.send({"type": "session.close"})
                phone.expect("session.closed")
                assert f.closed.wait(3)
            assert f.dials == 2
        if action in ("settings", "rotate", "disconnect"):
            with dial(host, f, 403):
                pass
            assert f.dials == 1
    print("PASS", action, "closes the original lease")


def opt_out():
    with launch(suffix="[oracle]\nuse_subscription=false\n") as (host, f):
        claim(host, f)
        assert "gemini" not in host.request(PICKER)["available"]
        assert f.dials == 0
    print("PASS subscription opt-out")


def launch_with_contact(org):
    # Creating the local scripted contact is a developer action. The Host
    # requires the same signed grant here as it does for other raw backends.
    if not org:
        return launch()
    return launch(True, policy={"routing": {
        "managed_mode": True, "allow_raw_models": True,
        "profiles": [{"id": "europe", "label": "Europe", "default": True}],
    }})


def profile(org, mode):
    with launch_with_contact(org) as (host, f):
        if not org:
            claim(host, f)
        select(host, "org" if org else "audio-central")
        agent = host.request("/agents", {"name": "Echo", "backend": "scripted"}, expected=(200, 201))
        host.request("/oracle/contact", {"session": agent["session"]})
        f.explicit = mode == "explicit"
        f.stall = mode == "stall"
        f.split = mode == "split"
        if mode in ("missing_ack", "split"):
            del f.ack["podOracleReady"]
        elif mode == "wrong_version":
            f.ack["podOracleReady"] = 2
        elif mode == "no_setup":
            del f.ack["setupComplete"]
        f.turn = {"toolCall": {"functionCalls": [{"id": "call-1", "name": "delegate_to_agent",
                                                    "args": {"request": "hello"}}]}}
        if mode == "early_tool":
            f.ack.update(f.turn)
        with dial(host, f, ready=False) as phone:
            routing = phone.expect("oracle_v2.routing_mode")
            assert routing["primary_contact"] == agent["session"]
            assert not routing["operator_model_called"]
            assert routing["strategy"] == "direct_contact"
            if mode in ("delegate", "explicit"):
                phone.expect("session.started")
                phone.send({"type": "session.input_text.append", "text": "hello"})
                assert phone.expect("session.input_transcript.delta")["delta"] == "hello"
                assert f.answered.wait(10), "missing correlated tool reply"
                phone.send({"type": "oracle_v2.preferences", "narration": "off"})
                assert f.context.wait(3), "missing context"
                phone.send({"type": "session.close"})
                phone.expect("session.closed")
            else:
                if f.stall:
                    assert f.setup.wait(5)
                    host.request(PICKER, {"provider": "openai"})
                assert phone.read()["type"] == "error", "call started before complete readiness"
                assert not f.inputs, "provider input before ready"
            assert f.closed.wait(3)
        assert f.dials == 1
    print("PASS", "Org" if org else "Worker", "Oracle profile", mode)


def denied_policy(policy):
    with launch(True, personal=True, suffix='[oracle]\nvoice_provider="gemini"\n', policy=policy) as (host, f):
        claim(host, f)
        assert "gemini" not in host.request(PICKER)["available"]
        assert not host.request("/oracle/status")["v2"]["available"]
        with dial(host, f, 403):
            pass
        assert f.dials == 0
    print("PASS signed policy", next(iter(policy)))


def byok():
    with launch(personal=True) as (host, f):
        f.byok = True
        choice = host.request(PICKER, {"provider": "gemini"})
        assert choice["provider"] == "gemini" and "source" not in choice["gemini"]
        with dial(host, f) as phone:
            phone.send({"type": "session.input_audio.append", "audio": encoded(TONE)})
            assert phone.expect("session.output_audio.delta")["delta"] == encoded(TONE)
            phone.send({"type": "session.close"})
            phone.expect("session.closed")
            assert f.closed.wait(3)
        assert f.dials == 1 and f.inputs[0]["realtimeInput"]["audio"] == {
            "mimeType": "audio/pcm;rate=24000", "data": encoded(TONE)}
    print("PASS existing personal Gemini transport and PCM unchanged")


def delayed_rejection():
    with launch() as (host, f):
        claim(host, f)
        select(host, "audio-central")
        f.reject = 401
        f.release_rejection.clear()

        def pending():
            with dial(host, f, 502):
                pass

        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            rejected_call = pool.submit(pending)
            try:
                assert f.at_rejection.wait(5)
                f.code, f.credential = CODE[:-1] + "f", NEXT
                claim(host, f)
            finally:
                f.release_rejection.set()
            rejected_call.result(timeout=5)
        f.expected, f.reject = NEXT, 0
        with dial(host, f) as phone:
            phone.send({"type": "session.close"})
            phone.expect("session.closed")
            assert f.closed.wait(3)
        assert f.dials == 2
    print("PASS stale 401 cannot revoke replacement credential")


def streaming(whole_tone):
    with launch(True) as (host, f):
        select(host, "org")
        f.turn = {"serverContent": {"modelTurn": {"parts": [
            {"thought": True, "text": "internal"}, {"text": "public"}]}, "turnComplete": True}}
        with dial(host, f) as phone:
            for invalid in ({"type": "session.input_text.append", "text": " "},
                            {"type": "session.input_audio.append", "audio": "AA=="},
                            {"type": "session.start", "setup": {}},
                            {"toolResponse": {"functionResponses": []}}):
                phone.send(invalid)
                phone.expect("oracle_v2.notice")
            # A single-sample packet produces no output until the second packet.
            for packet in (TONE[:2], TONE[2:1674], TONE[1674:]):
                phone.send({"type": "session.input_audio.append", "audio": encoded(packet)})
            phone.send({"type": "session.input_audio.end"})
            for _ in range(3):
                assert phone.expect("session.output_transcript.delta")["delta"] == "public"
            phone.send({"type": "session.close"})
            phone.expect("session.closed")
            assert f.closed.wait(3)
        assert len(f.inputs) == 3 and f.inputs[-1] == {"realtimeInput": {"audioStreamEnd": True}}
        chunks = [base64.b64decode(i["realtimeInput"]["audio"]["data"]) for i in f.inputs[:-1]]
        assert b"".join(chunks) == whole_tone
    print("PASS streaming PCM packet boundaries, end, filtered input and text reply")


def restricted_delegation(policy):
    with launch(True, policy=policy) as (host, f):
        status = host.request("/oracle/status")["v2"]
        assert not status["available"] and not status["direct_contact_available"]
        assert "gemini" not in host.request(PICKER)["available"]
        with dial(host, f, 403):
            pass
        assert f.dials == 0
    print("PASS delegation requires policy permission", next(iter(policy)))


def invalid_pin(suffix):
    with launch(True, personal=True, pin_suffix=suffix) as (host, f):
        claim(host, f)
        assert "gemini" not in host.request(PICKER)["available"]
        with dial(host, f, 403):
            pass
        assert f.dials == 0
    print("PASS reject non-origin gateway", suffix)


def history(org):
    with launch_with_contact(org) as (host, f):
        if not org:
            claim(host, f)
        select(host, "org" if org else "audio-central")
        agent = host.request("/agents", {"name": "Echo", "backend": "scripted"}, expected=(200, 201))
        host.request("/oracle/contact", {"session": agent["session"]})
        marker = "fixture-history-482"
        f.turn = {"serverContent": {"outputTranscription": {"text": "reply"}, "turnComplete": True}}
        with dial(host, f) as phone:
            phone.send({"type": "session.input_text.append", "text": marker})
            assert phone.expect("session.output_transcript.delta")["delta"] == "reply"
            phone.send({"type": "session.close"})
            phone.expect("session.closed")
            assert f.closed.wait(3)
        with dial(host, f) as phone:
            assert marker not in f.instructions[0] and marker in f.instructions[1]
            phone.send({"type": "session.close"})
            phone.expect("session.closed")
            assert f.closed.wait(3)
        assert f.dials == 2
    print("PASS", "Org" if org else "Worker", "Oracle profile includes prior history")


def profiles():
    for org in (True, False):
        for mode in ("delegate", "explicit", "missing_ack", "split", "wrong_version",
                     "no_setup", "early_tool", "stall"):
            profile(org, mode)
        history(org)
    restricted_delegation({"denied_tools": ["delegate_*"]})
    restricted_delegation({"group_rules": [{"id": "investigate_with_oracle",
                                            "text": "Review", "enforcement": "approval_required"}]})
    revoke("tool")


if __name__ == "__main__":
    profiles()
    if sys.argv[2:] == ["--profile"]:
        sys.exit(0)
    whole = talk(True)
    assert talk(False) == whole
    streaming(whole)
    for org in (True, False):
        for code in (401, 402, 403, 307):
            rejected(org, code)
    for case in ("disconnect", "replace", "provider", "settings", "rotate", "cancel",
                 "pcm", "goaway"):
        revoke(case)
    opt_out()
    byok()
    delayed_rejection()
    for policy in ({"require_local_stt": True}, {"effective_classification": "confidential_local"},
                   {"denied_domains": ["127.0.0.1"]},
                   {"routing": {"gateway_url": "http://127.0.0.1:1"}}):
        denied_policy(policy)
    for suffix in ("/v1", "/other/..", "?q=1", "#fragment"):
        invalid_pin(suffix)
