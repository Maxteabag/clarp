"""Compare mobile transcript reads on two simultaneous subscriptions to the same chat."""

import concurrent.futures
import hashlib
import json
import queue
import subprocess
import threading
import time

from wire import Wire, require


class Reader:
    def __init__(self, control, wants_pages):
        self.wire = Wire(control.address, control.token, True)
        self.wire.start = control.start
        self.wire.phase = "pages" if wants_pages else "cursor"
        self.wants_pages = wants_pages
        self.ready = threading.Event()
        self.pending = queue.SimpleQueue()
        self.updates = []
        self.live = []

    def observed(self, event, payload):
        # A stream's ID is local to the connection. Live and numbered events
        # have separate producer queues so check order within each channel.
        if event.get("type") == "stream":
            return
        # The legacy heartbeat has a timestamp and the mobile comment
        # has no data. Both remain in the byte ledger. Neither changes a chat.
        if event.get("type") == "heartbeat" and set(event) == {"type", "ts"}:
            return
        copy = dict(event)
        if copy.get("type") == "transcript-updated":
            self.pending.put((event, payload))
            if self.wants_pages:
                copy.pop("rows", None)
            else:
                require("rows" not in copy, "unnegotiated transcript")
        events = self.live if copy.get("type") == "live" else self.updates
        events.append(hashlib.sha256(json.dumps(copy, sort_keys=True).encode()).digest())

    def latest_update(self):
        event = None
        while True:
            try:
                event = self.pending.get_nowait()
            except queue.Empty:
                return event

    def run(self, session, done):
        self.wire.events(session, self.ready, done, pages=self.wants_pages, observed=self.observed)


def page_if_current(event, previous, session, agent):
    if not previous or not event or not isinstance(event.get("rows"), dict):
        return None
    page = event["rows"]
    cursor = previous["latest_revision"]
    if (
        event.get("session") != session
        or event.get("agent_id") != agent
        or event.get("words_withheld")
        or not 0 < event.get("rows_from", 0) <= cursor < page.get("latest_revision", 0)
        or not 0 < event.get("head_revision", 0) <= page["latest_revision"]
        or not event.get("conversation_id")
        or not previous["conversation_id"] == event["conversation_id"] == page["conversation_id"]
        or page["coordination"]["visibility"] != previous["coordination"]["visibility"]
        or page["includes_automated"] is not False
        or page["missing"] is not False
        or page["has_more"] is not False
        or page["replace_required"] is not False
    ):
        return None
    return {**page, "turns": [r for r in page["turns"] if r["revision"] > cursor]}


def matched_lists(first, second, routes):
    for path in routes:
        first.get(path, conditional=True, timeout=30)
        second.get(path, conditional=True, timeout=30)
        require(
            first.cache[path] == second.cache[path],
            "list reads do not have the same JSON and validator",
        )


def measure(control, args, seed, prompt, transcript, verify, wait_at, *, mixed=None):
    session = seed(control, args.agents)[0]
    roster = control.get("/agents/snapshot")["agents"]
    agent = next(a["agent_id"] for a in roster if a["session"] == session)
    plain = Reader(control, False)
    pages = Reader(control, True)
    if mixed:
        artifact, update_lists, routes = mixed
        plain.wire.mobile = False
        for index in range(args.agents):
            artifact(control, session, index)
        plain.wire.phase = pages.wire.phase = "warm"
        matched_lists(plain.wire, pages.wire, routes)
        plain.wire.phase = "cursor-open"
        pages.wire.phase = "pages-open"
    done = threading.Event()
    previous = None
    outcomes = []
    checks = []
    control.phase = "fixture-write"
    with concurrent.futures.ThreadPoolExecutor() as jobs:
        streams = [jobs.submit(r.run, session, done) for r in (plain, pages)]
        try:
            require(plain.ready.wait(30) and pages.ready.wait(30), "stream did not open")
            time.sleep(0.25)
            if mixed:
                plain.wire.phase = "cursor"
                pages.wire.phase = "pages"
                control.phase = "shared"
            start = time.monotonic()
            for n in range(args.turns):
                wait_at(start, n * args.seconds / args.turns)
                control.turn = plain.wire.turn = pages.wire.turn = n + 1
                message = prompt(session, n)
                control.get("/send", message)
                if mixed:
                    # These are actual writes made once. Count this shared leg
                    # once in each comparison, never twice per workload.
                    update_lists(control, session, args.agents, n)
                    wait_at(start, (n + 0.52) * args.seconds / args.turns)
                    order = (plain.wire, pages.wire) if not n % 2 else (pages.wire, plain.wire)
                    matched_lists(*order, routes)
                else:
                    wait_at(start, (n + 0.72) * args.seconds / args.turns)
                cursor = previous["latest_revision"] if previous else 0
                path = transcript(session, cursor) + "&coordination=auto"
                if previous:
                    path += "&coordination_read=" + previous["coordination"]["visibility"]
                event, raw = pages.latest_update() or (None, None)
                view = page_if_current(event, previous, session, agent)
                reference = plain.wire.get(path, conditional=True)
                require(
                    reference["latest_revision"] > cursor
                    and not reference["has_more"]
                    and not reference["replace_required"]
                    and any(
                        r["id"] == message["client_msg_id"] and r["text"] == message["text"]
                        for r in reference["turns"]
                    ),
                    "cursor missed a send",
                )
                carried = view is not None
                if not carried:
                    view = pages.wire.get(path, conditional=True)
                require(
                    view == reference, "carried or fetched page differs from canonical cursor read"
                )
                outcomes.append({"turn": n + 1, "carried": carried, "turns": len(view["turns"])})
                if carried and args.client:
                    checks.append(
                        {
                            "frame": raw.decode(),
                            "number": str(event["event_id"]),
                            "session": session,
                            "agent": agent,
                            "previous": previous,
                            "reference": reference,
                        }
                    )
                previous = view
                for stream in streams:
                    if stream.done():
                        stream.result()
                        raise RuntimeError("stream ended early")
            wait_at(start, args.seconds)
            elapsed = time.monotonic() - start
        finally:
            done.set()
        for stream in streams:
            stream.result(timeout=35)
    require(plain.updates == pages.updates, "different numbered events")
    require(plain.live == pages.live, "different live events")
    require(any(row["carried"] for row in outcomes), "no cursor page was carried")
    if args.client:
        # Feed the received frame bytes and both independent GET results to
        # the portable app decoder. Never copy payloads out of the container.
        swift = subprocess.run(
            ["/opt/client/replay", "--pages"],
            check=False,
            input=json.dumps(checks) + "\n",
            env={"HOME": "/world", "PATH": "/bin:/usr/bin", "LD_LIBRARY_PATH": "/opt/client"},
            capture_output=True,
            text=True,
            timeout=180,
        )
        require(
            swift.returncode == 0 and f"MOBILE_PAGES {len(checks)}" in swift.stdout.splitlines(),
            "portable page reconstruction mismatch",
        )
    control.rows.extend(plain.wire.rows)
    control.rows.extend(pages.wire.rows)
    control.rows.sort(key=lambda r: r["t"])
    control.phase = "verify"
    return dict(
        seconds=elapsed,
        reads=outcomes,
        swift=len(checks),
        matched_lists=(len(routes) * len(outcomes)) if mixed else 0,
        live=len(plain.live),
        updates=len(plain.updates),
        **verify(control, session, args.turns),
    )
