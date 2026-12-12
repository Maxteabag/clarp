"""Scripted lab only. There is no URL, token or data-directory option."""

import argparse
import concurrent.futures
import hashlib
import json
import os
import resource
import secrets
import socket
import subprocess
import threading
import time
from contextlib import contextmanager
from pathlib import Path

from wire import Wire, require

SNAP = "/agents/snapshot?include_archived=0"
ART = "/artifacts?limit=100&offset=0&representation=summary-v1"


def isolated():
    require(Path("/.dockerenv").exists() and str(Path.cwd()) == "/world", "not in lab")
    require(socket.if_nameindex() == [(1, "lo")], "unexpected network")
    require(not list(Path("/world").iterdir()), "world not empty")
    mounts = Path("/proc/self/mounts").read_text().splitlines()
    require(any(s.split()[1:3] == ["/world", "tmpfs"] for s in mounts), "not a disposable volume")
    for name in ("clarp-host", "clarp-shim"):
        require(
            any(
                s.split()[1] == "/opt/bin/" + name and "ro" in s.split()[3].split(",")
                for s in mounts
            ),
            "binary not read-only",
        )


@contextmanager
def host(args, voice_port=None):
    isolated()
    token = secrets.token_hex(24)
    cmd = [
        "/opt/bin/clarp-host",
        "--data",
        "/world/data",
        "--run",
        "/world/run",
        "--listen",
        "127.0.0.1:0",
        "--launcher",
        "direct",
        "--shim",
        "/opt/bin/clarp-shim",
        "--cwd",
        "/world",
        "--accounts",
        "none",
        "--network-down-file",
        "/world/down",
        "--lane-limits-default",
        "fixed",
        "--no-lane-pressure",
    ]
    voice = (
        {}
        if voice_port is None
        else {
            "OPENAI_API_KEY": "fixture-only",
            "CLARP_LIVE_ENDPOINT": f"ws://127.0.0.1:{voice_port}",
        }
    )
    child = subprocess.Popen(
        cmd,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        text=True,
        env=dict(
            HOME="/world",
            PATH="/bin:/usr/bin",
            SHELL="/bin/sh",
            CLARP_HOST_TOKEN=secrets.token_hex(24),
            CLARP_HOST_TOKEN_ALIASES=token,
            **voice,
        ),
        **({"user": 65534, "group": 65534, "extra_groups": []} if os.getuid() == 0 else {}),
    )
    try:
        for line in child.stderr:
            if line.startswith("clarp-host listens on "):
                addr, port = line.strip().split()[-1].rsplit(":", 1)
                break
        else:
            raise RuntimeError("fixture failed before listen")
        require(addr == "127.0.0.1", "unexpected listener")

        def drain():
            for _ in child.stderr:
                pass

        threading.Thread(target=drain, daemon=True).start()
        wire = Wire((addr, int(port)), token, args.mobile)
        require(wire.get("/peers") == [], "peers not empty")
        boot = wire.get("/agents/snapshot")["agents"]
        require(
            all(
                agent["session"].startswith("clarp-") and agent["cwd"] == "/world" for agent in boot
            ),
            f"unknown bootstrap fleet ({len(boot)})",
        )
        info = wire.get("/server-info")
        contract = info["contract"]["host"]
        require(not args.mobile or contract >= 246, "new Host required")
        yield wire, contract
    finally:
        if os.getuid() == 0:
            os.setgid(65534)
            os.setuid(65534)
        if child.poll() is None:
            child.terminate()
            try:
                child.wait(timeout=7)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()


def artifact(wire, session, index):
    # Unique material, not one repeated placeholder that a codec can collapse.
    text = hashlib.shake_128(str(index).encode()).hexdigest(96)
    wire.get(
        "/artifacts",
        {
            "session": session,
            "artifact_id": f"fixture-{index:04}",
            "type": "document",
            "title": f"Notes {index}",
            "summary": text[:45],
            "payload": {"content": text},
        },
    )


def seed(wire, count):
    sessions = []
    for n in range(count):
        made = wire.get("/agents", {"name": f"Pilot{n:04}", "backend": "scripted", "cwd": "/world"})
        sessions.append(made["session"])
    require(len(set(sessions)) == count, "nonunique fixture session")
    return sessions


def prompt(session, turn):
    return {
        "session": session,
        "text": f"Lab receipt {turn} " + hashlib.shake_128(str(turn).encode()).hexdigest(48),
        "client_msg_id": f"u-mobile-{turn:05}",
        "queue_if_busy": True,
    }


def transcript(session, revision=None):
    path = f"/log?session={session}&limit=200&include_automated=0&include_tool_details=0"
    return path if not revision else path + f"&after_revision={revision}"


def verify(wire, session, count):
    rows = wire.get(transcript(session))["turns"]
    users = [row for row in rows if row["role"] == "user"]
    expected = {
        prompt(session, n)["client_msg_id"]: prompt(session, n)["text"] for n in range(count)
    }
    require(
        len(users) == count and {row["id"]: row["text"] for row in users} == expected,
        f"wanted {count} distinct matching messages, found {len(users)} user rows",
    )
    return {"sent": count, "stored": len(users), "lost": 0, "duplicates": 0}


def wait_at(start, elapsed):
    wait = start + elapsed - time.monotonic()
    if wait > 0:
        time.sleep(wait)


def update_lists(wire, session, agents, turn):
    wire.get(
        "/desktop-presence",
        {
            "instance_id": "5787838e-58d4-4bfe-a0ff-3f830dcfff99",
            "sequence": turn + 1,
            "active": True,
            "sent_at_ms": int(time.time() * 1000),
        },
    )
    artifact(wire, session, agents + turn)


def workload(wire, args):
    sessions = seed(wire, args.agents)
    session = sessions[0]
    for n in range(args.agents):
        artifact(wire, session, n)
    wire.phase = "codec"
    for path in (SNAP, ART):
        for coding in ("identity", "gzip", "br", "zstd"):
            wire.get(path, coding=coding)
        wire.get(path, conditional=True)
        wire.get(path, conditional=True)
    wire.websocket()
    wire.phase = "open"
    ready, stop = threading.Event(), threading.Event()
    revision = 0
    with concurrent.futures.ThreadPoolExecutor() as jobs:
        stream = jobs.submit(wire.events, session, ready, stop)
        try:
            if not ready.wait(5):
                stream.result(timeout=1)
                raise RuntimeError("SSE did not start")
            time.sleep(0.25)
            if args.idle:
                wire.phase = "idle"
                time.sleep(args.idle)
            wire.phase = "active"
            start = time.monotonic()
            for turn in range(args.turns):
                wait_at(start, turn * args.seconds / args.turns)
                wire.turn = turn + 1
                wire.get("/send", prompt(session, turn))
                update_lists(wire, session, args.agents, turn)
                wait_at(start, (turn + 0.52) * args.seconds / args.turns)
                for path in (SNAP, ART):
                    wire.get(path, conditional=True)
                log = wire.get(transcript(session, revision), conditional=True)
                revision = log["latest_revision"]
                require(
                    any(
                        r["role"] == "user" and r["id"] == prompt(session, turn)["client_msg_id"]
                        for r in log["turns"]
                    ),
                    "cursor omitted a message",
                )
                if stream.done():
                    stream.result()
                    raise RuntimeError("SSE stopped early")
            wait_at(start, args.seconds)
            elapsed = time.monotonic() - start
        finally:
            stop.set()
        stream.result(timeout=33)
    wire.phase = "verify"
    proof = verify(wire, session, args.turns)
    wire.get(SNAP, conditional=True)
    wire.get(ART, conditional=True)
    return dict(seconds=elapsed, **proof)


def contention(wire, args):
    # Three old/new route senders can race after the phone loses a receipt.
    # All use the same immutable payload, id and trace. One TCP connection
    # per address to model three still-live transport tasks before teardown.
    session = seed(wire, 1)[0]
    children = [Wire(wire.address, wire.token, args.mobile) for _ in range(3)]
    for n, c in enumerate(children):
        c.start = wire.start
        c.source = "127.0.0." + str(1 + n)
        c.phase = "route" + str(n)
    samples = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=3) as pool:
        for n in range(args.turns):
            barrier = threading.Barrier(3)
            body = prompt(session, n)
            body["trace_id"] = f"trace-{n:04d}"

            def send(c, turn=n + 1, gate=barrier, message=body):
                c.turn = turn
                gate.wait(timeout=30)
                at = time.monotonic()
                reply = c.get("/send", message, timeout=45)
                require(reply["ok"] is True, "unexpected refusal")
                return at

            times = list(pool.map(send, children))
            samples.append(round((max(times) - min(times)) * 1000, 3))
    for c in children:
        wire.rows.extend(c.rows)
    wire.rows.sort(key=lambda i: i["t"])
    wire.phase = "verify"
    deadline = time.monotonic() + 60
    while True:
        page = wire.get(transcript(session))
        if sum(r["role"] == "user" for r in page["turns"]) >= args.turns:
            break
        require(time.monotonic() < deadline, "not drained")
        time.sleep(0.25)
    return dict(
        attempts=args.turns * 3, sender_span_ms=samples, **verify(wire, session, args.turns)
    )


def tc(*cmd):
    require(
        socket.if_nameindex() == [(1, "lo")] and Path("/.dockerenv").exists(),
        "not an isolated fixture",
    )
    return subprocess.check_output(["/opt/bin/tc", *cmd], text=True)


def netem(rate):
    tc("qdisc", "replace", "dev", "lo", "root", "netem", "loss", str(rate) + "%")


def counters():
    row = json.loads(tc("-s", "-j", "qdisc", "show", "dev", "lo"))[0]
    require(row["kind"] == "netem", "netem not installed")
    return {key: row[key] for key in ("packets", "drops", "bytes")}


def disrupted(wire, args):
    # Real TCP packets are lost only in this container's private loopback.
    # The client here models the app's fixed-id retry after indeterminate delivery.
    require(0 < args.turns <= 80, "keep the proof within one authoritative page")
    session = seed(wire, 1)[0]
    wire.phase = "packet-loss"
    netem(20)
    missing = []
    ignored_ack = 0
    failures = 0
    handoffs = 0
    start = time.monotonic()
    for i in range(args.turns):
        wire.turn = i + 1
        if i and i % 4 == 0:
            wire.source = "127.0.0.2" if wire.source == "127.0.0.1" else "127.0.0.1"
            handoffs += 1
        try:
            wire.get("/send", prompt(session, i), timeout=1.5)
            if i % 5 == 0:
                ignored_ack += 1
                missing.append(i)
        except (TimeoutError, ConnectionError):
            failures += 1
            missing.append(i)
    loss = counters()
    require(loss["drops"] > 0, "no packet drops observed")
    wire.phase = "blackout"
    netem(100)
    drops_before = counters()["drops"]
    for i in range(args.turns, args.turns + 3):
        wire.turn = i + 1
        try:
            wire.get("/send", prompt(session, i), timeout=0.5)
        except (TimeoutError, ConnectionError):
            missing.append(i)
        else:
            raise RuntimeError("unexpected send during blackout")
    blocked = counters()["drops"] - drops_before
    require(blocked > 0, "blackout dropped no packets")
    tc("qdisc", "del", "dev", "lo", "root")
    wire.phase = "replay"
    resumed = time.monotonic()
    for i in missing:
        wire.turn = i + 1
        wire.get("/send", prompt(session, i))
    # Repeat every accepted ID once more. The outbox is conservative about
    # uncertain receipts, so this exercises the server's duplicate path too.
    for i in range(args.turns + 3):
        wire.turn = i + 1
        wire.get("/send", prompt(session, i))
    replay = time.monotonic() - resumed
    wire.phase = "verify"
    deadline = time.monotonic() + 60
    while True:
        log = wire.get(transcript(session))
        if sum(row["role"] == "user" for row in log["turns"]) >= args.turns + 3:
            break
        require(time.monotonic() < deadline, "queue did not drain")
        time.sleep(0.2)
    return dict(
        **verify(wire, session, args.turns + 3),
        counters=loss,
        blackout_drops=blocked,
        timed_out=failures,
        lost_acks=ignored_ack,
        changed_sources=handoffs,
        replay_seconds=replay,
        total_seconds=time.monotonic() - start,
        replay_requests=len(missing) + args.turns + 3,
    )


def client_replay(wire, args):
    if not args.observe_client:
        return replay_at(wire, args, wire.address[1])
    from observer import observe

    with observe(wire) as port:
        proof = replay_at(wire, args, port)
    observed = [row for row in wire.rows if row["kind"] == "client-http"]
    require(
        len(observed) == proof["first"]["received"] + proof["replay"]["received"] + 1,
        "client HTTP count disagrees with delivery receipts",
    )
    return proof


def replay_at(wire, args, port):
    require(args.loss and 1 <= args.turns <= 80, "client replay requires --loss and 1 to 80 turns")
    identity = wire.get("/pairing/identity")["server_id"]
    session = seed(wire, 1)[0]
    agent = next(a for a in wire.get(SNAP)["agents"] if a["session"] == session)
    scenario = {
        "port": port,
        "token": wire.token,
        "session": session,
        "instance": identity,
        "agent": agent["agent_id"],
        "count": args.turns,
    }

    def invoke(stage):
        wire.phase = stage
        # The Host is still running. Only this stage's Swift child is reaped
        # between the two samples. Measure the whole process separately from
        # the app's own restore and admission timers.
        before = resource.getrusage(resource.RUSAGE_CHILDREN)
        started = time.monotonic()
        result = subprocess.run(
            ["/opt/client/replay"],
            check=False,
            input=json.dumps(dict(scenario, stage=stage)) + "\n",
            env={"HOME": "/world", "PATH": "/bin:/usr/bin", "LD_LIBRARY_PATH": "/opt/client"},
            user=65534,
            group=65534,
            extra_groups=[],
            capture_output=True,
            text=True,
            timeout=600,
        )
        elapsed = time.monotonic() - started
        after = resource.getrusage(resource.RUSAGE_CHILDREN)
        if result.returncode:
            # Do not export response bodies or credentials from the fixture.
            known = ["admission", "identity", "receipt", "isolation", "result"]
            why = next(
                (word for word in known if "Failure." + word in result.stderr), "process failed"
            )
            raise RuntimeError(f"Swift {stage}: {why}, exit {result.returncode}")
        replies = [
            json.loads(line[15:])
            for line in result.stdout.splitlines()
            if line.startswith("MOBILE_RECEIPT ")
        ]
        require(len(replies) == 1 and replies[0]["stage"] == stage, "missing Swift receipt")
        replies[0]["process"] = {
            "wall_ms": round(1000 * elapsed, 3),
            "cpu_ms": round(
                1000 * (after.ru_utime + after.ru_stime - before.ru_utime - before.ru_stime), 3
            ),
            "major_faults": after.ru_majflt - before.ru_majflt,
            "minor_faults": after.ru_minflt - before.ru_minflt,
            "block_inputs": after.ru_inblock - before.ru_inblock,
            "preemptions": after.ru_nivcsw - before.ru_nivcsw,
        }
        return replies[0]

    netem(100)
    admission = invoke("admit")
    quiet = counters()
    require(
        admission["remaining"] == args.turns and not quiet["packets"] and not quiet["drops"],
        "offline admission touched network or failed",
    )
    netem(20)
    first = invoke("send")
    loss = counters()
    require(
        loss["drops"] and first["remaining"] and first["before"] == args.turns, "no fault exercised"
    )
    tc("qdisc", "del", "dev", "lo", "root")
    replay = invoke("replay")
    require(replay["before"] == first["remaining"] and not replay["remaining"], "incomplete replay")
    wire.phase = "verify"
    deadline = time.monotonic() + 60
    while True:
        rows = wire.get(transcript(session))["turns"]
        users = [row for row in rows if row["role"] == "user"]
        if len(users) >= args.turns:
            break
        require(time.monotonic() < deadline, "transcript still missing messages")
        time.sleep(0.25)
    proof = invoke("verify")
    require(
        len({row["id"] for row in users}) == len(users) == proof["received"] == args.turns,
        "lost or duplicate turns",
    )
    return {
        "sent": args.turns,
        "stored": proof["received"],
        "lost": 0,
        "duplicates": 0,
        "counters": loss,
        "admission": admission,
        "first": first,
        "replay": replay,
        "verify": proof,
        "blackout": quiet,
    }


def list_reads(wire, args):
    from observer import observe

    session = seed(wire, args.agents)[0]
    identity = wire.get("/pairing/identity")["server_id"]
    agent = next(a for a in wire.get(SNAP)["agents"] if a["session"] == session)
    for n in range(args.agents):
        artifact(wire, session, n)
    seen = {b"/agents/snapshot": 0, b"/artifacts": 0}

    def before(route, fields):
        if route not in seen:
            return False
        seen[route] += 1
        n = seen[route]
        if n in (2, 4):
            wire.phase = "fixture-write"
            if route == b"/agents/snapshot":
                wire.get("/agents", {"name": f"Added{n}", "backend": "scripted", "cwd": "/world"})
            else:
                artifact(wire, session, args.agents + n)
        wire.phase = "lists" if n <= 3 else "repair"
        if n == 5:
            require(
                not any(key in fields for key in [b"if-none-match", b"a-im", b"x-pod-base"]),
                "retry still had an offer or validator",
            )
        return n == 4 and args.mobile

    wire.phase = "lists"
    with observe(wire, before) as port:
        scenario = {
            "stage": "lists",
            "port": port,
            "token": wire.token,
            "session": session,
            "instance": identity,
            "agent": agent["agent_id"],
            "count": args.agents,
        }
        result = subprocess.run(
            ["/opt/client/replay"],
            check=False,
            input=json.dumps(scenario) + "\n",
            env={"HOME": "/world", "PATH": "/bin:/usr/bin", "LD_LIBRARY_PATH": "/opt/client"},
            capture_output=True,
            text=True,
            timeout=120,
        )
    require(result.returncode == 0, f"client list read failed, exit {result.returncode}")
    reports = [
        json.loads(line[15:])
        for line in result.stdout.splitlines()
        if line.startswith("MOBILE_RECEIPT ")
    ]
    require(len(reports) == 1, "missing client proof")
    for route in seen:
        statuses = [
            r["status"]
            for r in wire.rows
            if r["kind"] == "client-http" and r["name"] == route.decode()
        ]
        require(
            statuses[:2] == [200, 226 if args.mobile else 200],
            f"unexpected initial responses {statuses}",
        )
        require(statuses[2] in (200, 226, 304), "invalid revalidation")
        require(
            statuses[3:] == ([226, 200] if args.mobile else [200]),
            f"no verified full retry {statuses}",
        )
    return reports[0]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--mobile", action="store_true")
    parser.add_argument("--client", action="store_true")
    parser.add_argument("--loss", action="store_true")
    parser.add_argument("--lists", action="store_true")
    parser.add_argument(
        "--paired", action="store_true", help="Alternate full and changed-list reads on one Host"
    )
    parser.add_argument(
        "--resume", action="store_true", help="Close streams, miss turns and resume by cursor"
    )
    parser.add_argument(
        "--race", action="store_true", help="Race three simultaneous retries per ID"
    )
    parser.add_argument(
        "--mixed",
        action="store_true",
        help="Pair full and mobile list and chat readers on one Host",
    )
    parser.add_argument("--pages", action="store_true", help="Compare paired live cursor readers")
    parser.add_argument(
        "--interrupt",
        action="store_true",
        help="Terminate the fixture client before its first accepted receipt",
    )
    parser.add_argument("--observe-client", action="store_true")
    parser.add_argument("--seconds", type=float, default=60)
    parser.add_argument("--idle", type=float, default=60)
    parser.add_argument("--turns", type=int, default=6)
    parser.add_argument("--agents", type=int, default=32)
    parser.add_argument(
        "--frames", type=int, default=0, help="Exercise 100 ms PCM frames on /oracle/v2"
    )
    parser.add_argument(
        "--offer", action="store_true", help="Test new request header on legacy server"
    )
    parser.add_argument("--paced", action="store_true", help="Use a real-time 100 ms voice cadence")
    args = parser.parse_args()
    if not 1 <= args.turns <= 80 or not 1 <= args.agents <= 500:
        parser.error("Expected 1..80 turns in the verification window and at least one agent")
    if (
        sum(
            bool(v)
            for v in (
                args.resume,
                args.frames,
                args.lists,
                args.loss,
                args.paired,
                args.pages,
                args.mixed,
                args.interrupt,
                args.race,
            )
        )
        > 1
    ):
        parser.error("Select one measurement workload")
    if args.frames < 0 or args.seconds <= 0 or args.idle < 0:
        parser.error("Invalid duration or frame count")
    if args.frames:
        from voice import voice_probe

        print(json.dumps(voice_probe(args, host), separators=(",", ":")))
        return
    with host(args) as (wire, contract):
        if args.paired:
            require(args.mobile, "paired mode requires --mobile")
            from paired import measure

            proof = measure(wire, args, seed, artifact, SNAP, ART)
        elif args.race:
            require(not args.client, "race mode uses the HTTP driver")
            proof = contention(wire, args)
        elif args.interrupt:
            require(args.client and not args.observe_client, "select --client --interrupt")
            from observer import interrupt

            proof = interrupt(wire, args, seed, transcript)
        elif args.pages or args.mixed:
            require(args.mobile and contract >= 247, "mobile cursor Host required")
            from pages import measure

            mixed = (artifact, update_lists, (SNAP, ART)) if args.mixed else None
            proof = measure(wire, args, seed, prompt, transcript, verify, wait_at, mixed=mixed)
        elif args.resume:
            require(args.turns <= 30, "keep three gaps within the verification window")
            from resume import reconnect

            proof = reconnect(wire, args, seed, prompt, transcript, verify)
        elif args.lists:
            require(
                args.client and not args.loss, "list checks need the isolated client and no netem"
            )
            proof = list_reads(wire, args)
        else:
            run = client_replay if args.client else disrupted if args.loss else workload
            proof = run(wire, args)
        print(
            json.dumps(
                {"options": vars(args), "contract": contract, "proof": proof, "records": wire.rows},
                separators=(",", ":"),
            )
        )


if __name__ == "__main__":
    main()
