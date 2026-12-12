"""AB/BA on the same stable documents and snapshots, with optional response compression."""

import hashlib
from statistics import median

from wire import Wire, require


def measure(wire, args, seed, artifact, snap, documents):
    session = seed(wire, args.agents)[0]
    for n in range(args.agents):
        artifact(wire, session, n)
    path_list = (snap, documents)
    for path in path_list:
        wire.get(path, conditional=True)
    legacy = Wire(wire.address, wire.token, False)
    legacy.start = wire.start
    legacy.rows = wire.rows
    legacy.cache = wire.cache.copy()
    summary = []
    for n in range(args.turns):
        wire.phase = "fixture-write"
        wire.turn = legacy.turn = n + 1
        wire.get("/agents", {"name": f"Added{n}", "backend": "scripted", "cwd": "/world"})
        artifact(wire, session, n + args.agents)
        for path in path_list:
            require(legacy.cache[path] == wire.cache[path], "clients diverged before measurement")
            before = wire.cache[path][0]
            # A round and its inverse have the same number of cold-first reads.
            coding = ("br", "gzip", "zstd")[n // 2 % 3]
            order = [wire, legacy] if n % 2 else [legacy, wire]
            observations = {}
            for client in order:
                client.phase = "paired-delta" if client.mobile else "paired-full"
                client.get(path, coding=coding, conditional=True, timeout=30)
                r = client.rows[-1]
                observations[client.phase] = {
                    "ms": r["ms"],
                    "status": r["status"],
                    "body": r["body"],
                    "total": r["up"] + r["down"],
                }
            # Volatile fields can change across the pair. Keep drift visible
            # and only compare byte-identical new JSON with a shared exact base.
            ltag, lbody = legacy.cache[path]
            rtag, rbody = wire.cache[path]
            equal = ltag == rtag and lbody == rbody
            summary.append(
                dict(
                    turn=n + 1,
                    route=path.split("?")[0],
                    coding=coding,
                    delta_first=order[0] is wire,
                    identical=equal,
                    changed=rtag != before,
                    size=len(rbody),
                    checksum=hashlib.sha256(rbody).hexdigest()[:16],
                    **observations,
                )
            )
            legacy.cache[path] = wire.cache[path]
    matched = [r for r in summary if r["identical"] and r["changed"]]
    require(matched, "no matched pairs")
    for r in matched:
        full, delta = r["paired-full"], r["paired-delta"]
        require(
            full["status"] == 200 and delta["status"] in (200, 226), "unexpected paired response"
        )
        if delta["status"] == 226:
            require(delta["total"] < full["total"], "patch costs more than the packed answer")
    return {
        "samples": summary,
        "matched": len(matched),
        "drift": sum(not p["identical"] for p in summary),
        "unchanged": sum(not p["changed"] for p in summary),
        "full": sum(p["paired-full"]["total"] for p in matched),
        "delta": sum(p["paired-delta"]["total"] for p in matched),
        "median_difference_ms": median(
            p["paired-delta"]["ms"] - p["paired-full"]["ms"] for p in matched
        ),
    }
