"""Exact HTTP/1.1, chunked SSE and RFC 6455 wire counts. No payloads or URLs in output."""

import base64
import ctypes as c
import gzip
import hashlib
import json
import os
import socket
import time
import zlib


def require(ok, why):
    if not ok:
        raise RuntimeError(why)


def decode(data, coding):
    if not data or coding == "identity":
        return data
    if coding == "gzip":
        return gzip.decompress(data)
    buf = c.create_string_buffer(16 << 20)
    if coding == "br":
        length = c.c_size_t(len(buf))
        ok = c.CDLL("libbrotlidec.so.1").BrotliDecoderDecompress(
            len(data), data, c.byref(length), buf
        )
        require(ok == 1, "Brotli decode failed")
        return c.string_at(buf, length.value)
    if coding == "zstd":
        size = c.CDLL("libzstd.so.1").ZSTD_decompress(buf, len(buf), data, len(data))
        require(0 < size <= len(buf), "zstd decode failed")
        return c.string_at(buf, size)
    raise ValueError(coding)


def patch(data, base):
    pos = 32

    def number():
        nonlocal pos
        n = 0
        for shift in range(0, 28, 7):
            byte = data[pos]
            pos += 1
            n |= (byte & 127) << shift
            if byte < 128:
                return n
        raise ValueError("bad integer")

    size = number()
    require(0 < size <= 4 << 20, "bad reconstructed size")
    out = bytearray()
    while pos < len(data):
        op = number()
        length = op >> 1
        require(0 < length <= size - len(out), "bad record")
        if op & 1:
            offset = number()
            require(offset + length <= len(base), "bad base range")
            out.extend(base[offset : offset + length])
        else:
            out.extend(data[pos : pos + length])
            pos += length
    require(
        pos == len(data) and len(out) == size and hashlib.sha256(out).digest() == data[:32],
        "delta verification failed",
    )
    return bytes(out)


def readexact(stream, size):
    data = stream.read(size)
    require(len(data) == size, "short read")
    return data


class Wire:
    def __init__(self, address, token, mobile):
        self.address, self.token, self.mobile = address, token, mobile
        self.source = "127.0.0.1"
        self.rows, self.cache = [], {}
        self.phase, self.turn = "setup", 0
        self.start = time.monotonic()

    def note(self, kind, name, **fields):
        item = dict(
            t=round(time.monotonic() - self.start, 5),
            phase=self.phase,
            turn=self.turn,
            kind=kind,
            name=name,
            **fields,
        )
        self.rows.append(item)
        return item

    def request(self, path, body=None, coding="br", headers=None, timeout=12):
        data = json.dumps(body, separators=(",", ":")).encode() if body is not None else b""
        method = "POST" if body is not None else "GET"
        # A proxy header selects the normal remote (compressed) path on loopback.
        fields = {
            "Host": "fixture",
            "Authorization": "Bearer " + self.token,
            "Accept-Encoding": coding,
            "Forwarded": "for=fixture",
        }
        if body is not None:
            fields.update({"Content-Length": str(len(data)), "Content-Type": "application/json"})
        fields.update(headers or {})
        head = (
            f"{method} {path} HTTP/1.1\r\n"
            + "".join(f"{k}: {v}\r\n" for k, v in fields.items())
            + "\r\n"
        )
        sent = head.encode() + data
        start = time.monotonic()
        sock = None
        submitted = False
        try:
            sock = socket.create_connection(self.address, timeout, source_address=(self.source, 0))
            stream = sock.makefile("rb")
            sock.sendall(sent)
            submitted = True
            line = stream.readline()
            status = int(line.split()[1])
            count = len(line)
            response = {}
            while True:
                line = stream.readline()
                count += len(line)
                if line == b"\r\n":
                    break
                key, value = line.decode("latin1").split(":", 1)
                response[key.lower()] = value.strip()
            row = self.note(
                "http",
                path.split("?")[0],
                method=method,
                status=status,
                up=len(sent),
                headers=count,
                body=0,
                down=count,
                encoding=response.get("content-encoding", "identity"),
            )
            return sock, stream, row, response, start
        except BaseException:
            # A timeout does not reveal how many bytes reached the peer.
            # Keep the local submission fact separate from completed transfers.
            self.note(
                "attempt",
                path.split("?")[0],
                method=method,
                submitted=submitted,
                intended=len(sent),
                up=0,
                down=0,
            )
            if sock is not None:
                sock.close()
            raise

    def get(self, path, body=None, coding="br", conditional=False, timeout=12):
        headers = {}
        held, base = self.cache.get(path, (None, None))
        if conditional and held:
            headers["If-None-Match"] = held
        if (
            conditional
            and self.mobile
            and path.split("?")[0] in ("/artifacts", "/agents/snapshot")
            and (not held or (base is not None and 4096 <= len(base) <= 4 << 20))
        ):
            headers["A-IM"] = "pod-copy"
            if base and path.split("?")[0] == "/artifacts":
                headers["X-Pod-Base"] = hashlib.sha256(base).hexdigest()[:32]
        sock, stream, row, resp, start = self.request(path, body, coding, headers, timeout)
        with sock, stream:
            require("transfer-encoding" not in resp, "unexpected non-stream chunking")
            try:
                data = readexact(stream, int(resp.get("content-length", 0)))
            except (OSError, RuntimeError):
                row.update(kind="attempt", submitted=True, intended=row["up"], up=0, down=0)
                raise
        row.update(
            body=len(data),
            down=row["headers"] + len(data),
            ms=round((time.monotonic() - start) * 1000, 3),
        )
        raw = decode(data, row["encoding"])
        status = row["status"]
        require(
            status in (200, 201, 202, 204, 226, 304), f"{row['name']} failed with HTTP {status}"
        )
        if status == 304:
            require(held and len(raw) == 0, "invalid 304")
            raw = base
        if status == 226:
            require(
                held
                and resp.get("delta-base") == held
                and resp.get("im") == "pod-copy"
                and resp.get("cache-control") == "no-store",
                "bad patch metadata",
            )
            raw = patch(raw, base)
        if conditional and "etag" in resp:
            self.cache[path] = resp["etag"], raw
        row["decoded"] = len(raw)
        return json.loads(raw) if raw else None

    def events(
        self, session, ready, stop, cursor=None, replay_only=False, *, pages=False, observed=None
    ):
        headers = {"Accept": "text/event-stream"}
        if self.mobile:
            headers["X-Pod-Stream"] = "mobile-v1"
        if cursor is not None:
            headers["Last-Event-ID"] = str(cursor)
        path = f"/events?live={session}&gzip=1&compact=1&chat_previews=1&visible={session}&live_change=1"
        if pages:
            path += "&rows=log"
        sock, stream, row, resp, _ = self.request(path, coding="gzip", headers=headers, timeout=32)
        require(
            row["status"] == 200
            and resp["transfer-encoding"] == "chunked"
            and row["encoding"] == "gzip",
            "stream not gzipped and chunked",
        )
        decoder = zlib.decompressobj(31)
        pending = b""
        with sock, stream:
            ready.set()
            while not stop.is_set():
                line = stream.readline()
                if not line and stop.is_set():
                    break
                count = int(line, 16)
                require(count > 0, "stream ended")
                data = readexact(stream, count)
                require(readexact(stream, 2) == b"\r\n", "chunk boundary")
                if stop.is_set():
                    break
                raw = decoder.decompress(data)
                pending += raw
                events = []
                while b"\n\n" in pending:
                    frame, pending = pending.split(b"\n\n", 1)
                    name, number = "comment", None
                    markers = {}
                    for field in frame.splitlines():
                        if field.startswith(b"data:"):
                            event = json.loads(field[5:])
                            name = event.get("type", "data")
                            if observed is not None:
                                observed(event, field[5:])
                            if pages and name == "transcript-updated":
                                markers["page"] = isinstance(event.get("rows"), dict)
                            if event.get("resync") is True:
                                markers = {
                                    "resync": True,
                                    "truncated": event.get("truncated"),
                                    "skipped": event.get("skipped"),
                                }
                        elif field.startswith(b"id:"):
                            number = int(field[3:])
                    events.append(dict(name=name, id=number, decoded=len(frame) + 2, **markers))
                self.note(
                    "sse",
                    "chunk",
                    up=0,
                    down=len(line) + count + 2,
                    body=count,
                    decoded=len(raw),
                    events=events,
                )
                if replay_only and any(
                    e["name"] == "agent-roster" and e["id"] is None and not e.get("resync")
                    for e in events
                ):
                    return

    def websocket(self):
        key = base64.b64encode(os.urandom(16)).decode()
        fields = {
            "Upgrade": "websocket",
            "Connection": "Upgrade",
            "Sec-WebSocket-Key": key,
            "Sec-WebSocket-Version": "13",
        }
        sock, stream, row, headers, _ = self.request(
            "/server-terminal", coding="identity", headers=fields
        )
        accept = base64.b64encode(
            hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()
        ).decode()
        require(
            row["status"] == 101 and headers["sec-websocket-accept"] == accept, "bad WS handshake"
        )
        with sock, stream:

            def write(opcode, data):
                require(len(data) < 126, "fixture payload too large")
                mask = os.urandom(4)
                packed = (
                    bytes([128 + opcode, 128 + len(data)])
                    + mask
                    + bytes(b ^ mask[i % 4] for i, b in enumerate(data))
                )
                sock.sendall(packed)
                self.note("ws", opcode, up=len(packed), down=0, body=len(data))

            write(1, b'{"resize":{"cols":80,"rows":24}}')
            write(9, b"lab")
            write(2, b"printf 'PACKET-OK\\n'\nexit\n")
            found = False
            received = b""
            while True:
                head = stream.read(2)
                if not head:
                    break
                opcode, count = head[0] & 15, head[1] & 127
                require(head[1] < 128, "masked server WS")
                ext = 2 if count == 126 else 8 if count == 127 else 0
                if ext:
                    count = int.from_bytes(readexact(stream, ext), "big")
                payload = readexact(stream, count)
                self.note("ws", opcode, down=2 + ext + count, up=0, body=count)
                if opcode == 9:
                    write(10, payload)
                if opcode == 2:
                    received += payload
                    found |= b"PACKET-OK\r\n" in received
                if opcode == 8:
                    break
            require(found, "terminal output missing")
