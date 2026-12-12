"""Synthetic full-duplex PCM over actual WebSockets. No microphone, speaker or provider access."""

import base64
import hashlib
import json
import os
import socket
import socketserver
import threading
import time

from wire import readexact, require

READY = b'{"type":"oracle_v2.transport","audio":"pcm16-v1"}'
GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


def accept(key):
    return base64.b64encode(hashlib.sha1((key + GUID).encode()).digest()).decode()


def frame(sock, opcode, data, masked):
    length = len(data)
    second = 128 if masked else 0
    if length < 126:
        header = bytes((128 + opcode, second + length))
    elif length < 65536:
        header = bytes((128 + opcode, second + 126)) + length.to_bytes(2, "big")
    else:
        header = bytes((128 + opcode, second + 127)) + length.to_bytes(8, "big")
    if masked:
        key = os.urandom(4)
        header += key
        data = bytes(b ^ key[i % 4] for i, b in enumerate(data))
    sock.sendall(header + data)
    return len(header) + len(data)


def read_frame(stream, masked):
    opcode, lengths = readexact(stream, 2)
    require((opcode & 240) == 128 and bool(lengths & 128) == masked, "unexpected WS flags")
    size = lengths & 127
    ext = 2 if size == 126 else 8 if size == 127 else 0
    if ext:
        size = int.from_bytes(readexact(stream, ext), "big")
    require(size <= 8 << 20, "oversized fixture frame")
    key = readexact(stream, 4) if masked else None
    data = readexact(stream, size)
    if key:
        data = bytes(b ^ key[i % 4] for i, b in enumerate(data))
    return opcode & 15, data, 2 + ext + (4 if masked else 0) + size


class VoiceStandIn(socketserver.StreamRequestHandler):
    def handle(self):
        fields = {}
        self.connection.settimeout(30)
        first = self.rfile.readline(8192)
        require(first.startswith(b"GET /"), "unexpected request")
        while True:
            line = self.rfile.readline(8192)
            if line == b"\r\n":
                break
            key, value = line.split(b":", 1)
            fields[key.lower()] = value.strip()
        require(fields[b"authorization"] == b"Bearer fixture-only", "unexpected authorization")
        handshake = accept(fields[b"sec-websocket-key"].decode())
        self.connection.sendall(
            (
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n"
                "Connection: Upgrade\r\nSec-WebSocket-Accept: " + handshake + "\r\n\r\n"
            ).encode()
        )
        while True:
            op, data, count = read_frame(self.rfile, True)
            self.server.frames.append({"direction": "from_host", "opcode": op, "size": count})
            if op == 8:
                return
            if op == 9:
                size = frame(self.connection, 10, data, False)
                self.server.frames.append({"direction": "to_host", "opcode": 10, "size": size})
                continue
            if op != 1:
                continue
            event = json.loads(data)
            kind = event.get("type")
            if kind == "session.start":
                reply = {"type": "session.started"}
            elif kind == "session.close":
                reply = {"type": "session.closed"}
            elif kind == "session.input_audio.append":
                raw = base64.b64decode(event["audio"], validate=True)
                self.server.heard.append(hashlib.sha256(raw).digest())
                reply = {"type": "session.output_audio.delta", "delta": event["audio"]}
                if len(self.server.heard) == 1:
                    reply["sequence_number"] = 1
            else:
                continue
            size = frame(
                self.connection, 1, json.dumps(reply, separators=(",", ":")).encode(), False
            )
            self.server.frames.append({"direction": "to_host", "opcode": 1, "size": size})
            if kind == "session.close":
                return


def call(wire, server, args):
    key = base64.b64encode(os.urandom(16)).decode()
    fields = {
        "Upgrade": "websocket",
        "Connection": "Upgrade",
        "Sec-WebSocket-Key": key,
        "Sec-WebSocket-Version": "13",
    }
    if args.mobile or args.offer:
        fields["X-Pod-Audio"] = "pcm16-v1"
    wire.phase = "voice-open"
    sock, stream, row, headers, _ = wire.request(
        "/oracle/v2", coding="identity", headers=fields, timeout=25
    )
    require(
        row["status"] == 101 and headers["sec-websocket-accept"] == accept(key),
        "voice handshake failed",
    )
    raw_mode = False
    with sock, stream:

        def write(opcode, data):
            wire.note("ws", opcode, up=frame(sock, opcode, data, True), down=0, body=len(data))

        def receive():
            while True:
                op, data, count = read_frame(stream, False)
                wire.note("ws", op, up=0, down=count, body=len(data))
                if op == 9:
                    write(10, data)
                elif op != 10:
                    return op, data

        for n in range(12):
            op, data = receive()
            require(op == 1, "missing startup event")
            if n == 0 and data == READY:
                raw_mode = True
                continue
            if json.loads(data)["type"] == "session.started":
                break
        else:
            raise RuntimeError("missing session.started")
        require(raw_mode == args.mobile, "wrong negotiated mode")

        def exchange(index):
            samples = bytes([0xE8, 0x03, 0x18, 0xFC]) * 1199 + index.to_bytes(4, "little")
            digest = hashlib.sha256(samples).digest()
            if raw_mode:
                write(2, samples)
            else:
                write(
                    1,
                    b'{"type":"session.input_audio.append","audio":"'
                    + base64.b64encode(samples)
                    + b'"}',
                )
            for _ in range(16):
                op, data = receive()
                if op == 2:
                    require(raw_mode and index > 0, "metadata discarded")
                    result = data
                    break
                require(op == 1, "unexpected close")
                event = json.loads(data)
                if event.get("type") == "session.output_audio.delta":
                    require(not raw_mode or index == 0, "unexpected JSON audio")
                    if index == 0:
                        require(event["sequence_number"] == 1, "metadata did not round trip")
                    result = base64.b64decode(event["delta"], validate=True)
                    break
            else:
                raise RuntimeError("voice returned no audio")
            require(server.heard[index] == digest and result == samples, "PCM bytes changed")

        exchange(0)
        wire.phase = "voice"
        start = time.monotonic()
        for n in range(1, args.frames + 1):
            wire.turn = n
            exchange(n)
            if args.paced:
                time.sleep(max(0, start + n * 0.1 - time.monotonic()))
        duration = time.monotonic() - start
        wire.phase = "voice-close"
        write(1, b'{"type":"session.close"}')
        for _ in range(12):
            op, data = receive()
            if op == 8:
                break
    require(len(server.heard) == args.frames + 1, "extra or missing audio")
    return {
        "exchanges": args.frames,
        "seconds": duration,
        "audio_seconds": args.frames / 10,
        "unchanged_pcm": True,
        "metadata_preserved": True,
        "binary": raw_mode,
        "stand_in_frames": server.frames,
    }


def voice_probe(args, host):
    require(socket.if_nameindex() == [(1, "lo")], "voice needs private loopback")
    with socketserver.TCPServer(("127.0.0.1", 0), VoiceStandIn) as server:
        server.heard, server.frames = [], []
        worker = threading.Thread(target=server.handle_request, daemon=True)
        worker.start()
        with host(args, server.server_address[1]) as (wire, contract):
            proof = call(wire, server, args)
        worker.join(5)
        require(not worker.is_alive(), "stand-in is still running")
        return {"options": vars(args), "contract": contract, "proof": proof, "records": wire.rows}
