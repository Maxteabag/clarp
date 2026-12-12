"""Count the headless client's real HTTP messages in the private test namespace."""

import socket
import socketserver
import threading
from contextlib import contextmanager

from wire import readexact, require


def head(src):
    first = src.readline(8192)
    if not first:
        return None
    raw = bytearray(first)
    fields = {}
    while True:
        require(len(raw) < 65536, "oversize headers")
        line = src.readline(8192)
        require(line.endswith(b"\r\n"), "short headers")
        raw.extend(line)
        if line == b"\r\n":
            break
        name, value = line.split(b":", 1)
        fields[name.lower()] = value.strip()
    require(b"transfer-encoding" not in fields, "lab client must use a known body length")
    return first.split(), raw, fields


def body(src, fields):
    size = int(fields.get(b"content-length", b"0"))
    require(0 <= size <= 16 << 20, "oversize fixture message")
    return readexact(src, size)


@contextmanager
def observe(wire, before=None):
    """Forward bytes verbatim. The extra loopback leg also experiences netem."""
    require(wire.address[0] == "127.0.0.1" and socket.if_nameindex() == [(1, "lo")], "not isolated")
    failures = []

    class Handler(socketserver.StreamRequestHandler):
        def handle(self):
            try:
                with (
                    socket.create_connection(wire.address, 30) as upstream,
                    upstream.makefile("rb") as reply,
                ):
                    self.connection.settimeout(30)
                    while True:
                        request = head(self.rfile)
                        if request is None:
                            return
                        first, headers, fields = request
                        route = first[1].split(b"?", 1)[0]
                        require(
                            (first[0], route)
                            in (
                                (b"POST", b"/send"),
                                (b"GET", b"/log"),
                                (b"GET", b"/agents/snapshot"),
                                (b"GET", b"/artifacts"),
                                (b"GET", b"/server-info"),
                            ),
                            "unexpected client operation",
                        )
                        require(
                            fields.get(b"authorization") == b"Bearer " + wire.token.encode(),
                            "bad identity",
                        )
                        request_body = body(self.rfile, fields)
                        damage = before(route, fields) if before else False
                        upstream.sendall(headers + request_body)
                        response = head(reply)
                        require(response is not None, "missing Host response")
                        status, response_headers, response_fields = response
                        contents = body(reply, response_fields)
                        wire.note(
                            "client-http",
                            route.decode(),
                            method=first[0].decode(),
                            status=int(status[1]),
                            up=len(headers) + len(request_body),
                            down=len(response_headers) + len(contents),
                            headers=len(response_headers),
                            body=len(contents),
                            encoding=response_fields.get(b"content-encoding", b"identity").decode(),
                        )
                        if damage and int(status[1]) == 226:
                            require(
                                b"content-encoding" not in response_fields,
                                "damage expects an uncompressed digest",
                            )
                            contents = bytes([contents[0] ^ 1]) + contents[1:]
                            wire.note("fault", "wrong-result-hash", down=0, up=0)
                        self.connection.sendall(response_headers + contents)
                        if response_fields.get(b"connection", b"").lower() == b"close":
                            return
            except (OSError, ValueError, RuntimeError, IndexError) as why:
                failures.append(type(why).__name__)

    with socketserver.ThreadingTCPServer(("127.0.0.1", 0), Handler) as server:
        worker = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.1})
        worker.start()
        try:
            yield server.server_address[1]
        finally:
            server.shutdown()
            worker.join()
    require(not failures, f"incomplete client HTTP capture: {failures}")
