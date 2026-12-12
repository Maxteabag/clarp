"""Force catch-up with Last-Event-ID after transport gaps and validate the revision cursor."""

import threading
import time

from wire import require


def reconnect(wire, args, seed, prompt, transcript, verify):
    session = seed(wire, 1)[0]
    cursor = 0
    revision = None
    received = {}
    stages = []
    for round_no in range(3):
        wire.turn = round_no + 1
        wire.phase = "gap"
        first = round_no * args.turns
        for n in range(first, first + args.turns):
            wire.get("/send", prompt(session, n))
        target = first + args.turns
        deadline = time.monotonic() + 45
        while True:
            users = [row for row in wire.get(transcript(session))["turns"] if row["role"] == "user"]
            if len(users) == target:
                break
            require(time.monotonic() < deadline, "scripted turns did not settle")
            time.sleep(0.25)
        # The client has been completely disconnected from SSE between reads.
        # Change the TCP source once per resume, keeping the same device identity.
        wire.source = "127.0.0.2" if round_no % 2 else "127.0.0.1"
        wire.phase = "resume"
        index = len(wire.rows)
        start = time.monotonic()
        wire.events(session, threading.Event(), threading.Event(), cursor, replay_only=True)
        ready_ms = (time.monotonic() - start) * 1000
        events = [e for row in wire.rows[index:] for e in row.get("events", [])]
        markers = [e for e in events if e.get("resync")]
        ids = [e["id"] for e in events if e["id"] is not None]
        # Zero is intentionally outside this Host generation. It must
        # trigger a full refresh. Later requests carry actual ring positions.
        require(
            len(markers) == 1 and markers[0]["truncated"] is (cursor == 0),
            "wrong catch-up marker or truncated in-generation cursor",
        )
        if markers[0]["truncated"]:
            revision = None
        require(
            ids and min(ids) > cursor and ids == sorted(set(ids)), "cursor gap or duplicate event"
        )
        log = wire.get(transcript(session, revision))
        for row in log["turns"]:
            if row["role"] == "user":
                received[row["id"]] = row["text"]
        require(log["latest_revision"] > (revision or 0), "revision did not advance")
        require(len(received) == target, "incomplete conversation after resume")
        revision = log["latest_revision"]
        stages.append(
            {
                "truncated": markers[0]["truncated"],
                "ready_ms": ready_ms,
                "total_ms": (time.monotonic() - start) * 1000,
                "cursor": cursor,
                "revision": revision,
                "resumed_through": ids[-1],
                "events": len(ids),
                "skipped": markers[0]["skipped"],
            }
        )
        cursor = ids[-1]
    wire.phase = "verify"
    for n in range(args.turns * 3):
        msg = prompt(session, n)
        require(received.get(msg["client_msg_id"]) == msg["text"], "client cursor lost message")
    return dict(**verify(wire, session, args.turns * 3), stages=stages)
