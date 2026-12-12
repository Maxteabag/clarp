#!/usr/bin/env python3
"""Audit byte accounting and compare matched baseline and candidate captures."""

import argparse
import json
import math
import statistics
from collections import Counter, defaultdict
from pathlib import Path


def check(condition, reason):
    if not condition:
        raise ValueError(reason)


def label(row):
    if row["kind"] in ("http", "client-http"):
        return row["method"] + " " + row["name"]
    if row["kind"] == "ws":
        op = {1: "text", 2: "binary", 8: "close", 9: "ping", 10: "pong"}.get(
            row["name"], "continuation"
        )
        return "WS " + ("send " if row["up"] else "receive ") + op
    return "SSE" if row["kind"] == "sse" else row["kind"]


def bytes_of(rows):
    return {
        "count": len(rows),
        "down": sum(r["down"] for r in rows),
        "up": sum(r["up"] for r in rows),
        "total": sum(r["up"] + r["down"] for r in rows),
    }


def audit(capture):
    rows = capture["records"]
    check(rows[0]["name"] == "/peers" and rows[0]["status"] == 200, "missing initial fixture check")
    tag_counts = Counter()
    for i, r in enumerate(rows):
        why = f"bad byte accounting in record {i}"
        check(all(type(r[x]) is int and r[x] >= 0 for x in ("up", "down")), why)
        if r["kind"] in ("http", "client-http"):
            check(r["down"] == r["headers"] + r["body"] and r["up"] > 0, why)
            if r["status"] == 304:
                check(r["body"] == 0, why)
            if r["status"] in (304, 226):
                tag_counts[r["status"]] += 1
        elif r["kind"] == "sse":
            check(r["down"] == len(f"{r['body']:x}") + 4 + r["body"] and not r["up"], why)
        elif r["kind"] == "ws":
            n = r["body"]
            extra = 0 if n < 126 else 2 if n < 65536 else 8
            check(bool(r["up"]) != bool(r["down"]), why)
            check(r["up"] + r["down"] == n + 2 + extra + (4 if r["up"] else 0), why)
        else:
            check(r["kind"] in ("attempt", "fault") and r["up"] == r["down"] == 0, why)
    proof = capture["proof"]
    if "sent" in proof:
        check(
            proof["sent"] == proof["stored"] and proof["lost"] == proof["duplicates"] == 0,
            "message conservation failed",
        )
    if "exchanges" in proof:
        check(proof["unchanged_pcm"] and proof["metadata_preserved"], "audio mismatch")
        audio = [r for r in rows if r["phase"] == "voice" and r["name"] in (1, 2)]
        check(len(audio) == proof["exchanges"] * 2, "missing audio records")
    return {"revalidations": tag_counts[304], "deltas": tag_counts[226]}


def summarize(rows):
    groups = defaultdict(list)
    events = Counter()
    for r in rows:
        groups[label(r)].append(r)
        events.update(e["name"] for e in r.get("events", []))
    check(
        sum(e["decoded"] for r in rows for e in r.get("events", []))
        == sum(r["decoded"] for r in rows if r["kind"] == "sse"),
        "partial SSE frame",
    )
    series = {}
    for name, items in groups.items():
        data = bytes_of(items)
        data["body"] = sum(r.get("body", 0) for r in items)
        data["statuses"] = dict(Counter(str(r["status"]) for r in items if "status" in r))
        latencies = sorted(r["ms"] for r in items if "ms" in r)
        if latencies:
            data["median_ms"] = statistics.median(latencies)
            data["p95_ms"] = latencies[math.ceil(0.95 * len(latencies)) - 1]
        series[name] = data
    return dict(**bytes_of(rows), groups=series, events=dict(events))


def mixed_totals(capture):
    """Read the shared sender once on each side of a simultaneous comparison."""
    options, proof = capture["options"], capture["proof"]
    turns, elapsed = options["turns"], proof["seconds"]
    check(options["mixed"] and turns > 0 and elapsed > 0, "invalid paired workload")
    check(proof["matched_lists"] == 2 * turns and proof["stored"] == turns, "missing matched read")
    check([x["turn"] for x in proof["reads"]] == list(range(1, turns + 1)), "missing page decision")
    if options.get("client"):
        check(proof["swift"] == sum(x["carried"] for x in proof["reads"]), "unchecked Swift page")
    shared = {"POST /send", "POST /artifacts", "POST /desktop-presence"}
    output = {}
    for phase, name in (("cursor", "before"), ("pages", "after")):
        rows = [r for r in capture["records"] if r["phase"] in (phase, "shared")]
        groups = defaultdict(list)
        for r in rows:
            check((r["phase"] == "shared") == (label(r) in shared), "misclassified shared write")
            groups[r["turn"]].append(r)
        check(set(groups) == set(range(1, turns + 1)), "unexpected turn")
        for entry in proof["reads"]:
            expected = shared | {"GET /agents/snapshot", "GET /artifacts"}
            if phase == "cursor" or not entry["carried"]:
                expected.add("GET /log")
            actual = Counter(label(r) for r in groups[entry["turn"]] if r["kind"] != "sse")
            check(actual == Counter(expected), "unexpected reader traffic")
        result = summarize(rows)
        result["application_events"] = dict(
            Counter(
                event["name"]
                for row in rows
                for event in row.get("events", [])
                if event.get("id") is not None or event["name"] not in ("heartbeat", "comment")
            )
        )
        result["turns"] = [bytes_of(groups[n]) for n in range(1, turns + 1)]
        result["bytes_per_turn"] = result["total"] / turns
        result["bytes_per_minute"] = result["total"] * 60 / elapsed
        output[name] = result
    check(
        output["before"]["application_events"] == output["after"]["application_events"],
        "different event sets",
    )
    return output


def read(path):
    capture = json.loads(Path(path).read_text())
    verified = audit(capture)
    phases = defaultdict(list)
    for r in capture["records"]:
        phase = r["phase"]
        if r["kind"] == "attempt":
            phase = "incomplete"
        elif phase in ("lists", "repair") and r["kind"] == "http":
            phase = "fixture-write"
        phases[phase].append(r)
    options = capture["options"]
    proof = capture["proof"]
    data = dict(contract=capture["contract"], mobile=options["mobile"], **verified)
    data["phases"] = {phase: summarize(rows) for phase, rows in phases.items()}
    if options.get("mixed"):
        data["mixed"] = mixed_totals(capture)
    if "active" in phases:
        groups = defaultdict(list)
        for r in phases["active"]:
            groups[r["turn"]].append(r)
        turns = options["turns"]
        check(set(groups) == set(range(1, turns + 1)), "incomplete turn coverage")
        for items in groups.values():
            http = Counter(label(r) for r in items if r["kind"] == "http")
            check(
                http
                == Counter(
                    [
                        "POST /send",
                        "GET /agents/snapshot",
                        "POST /artifacts",
                        "GET /artifacts",
                        "POST /desktop-presence",
                        "GET /log",
                    ]
                ),
                "unexpected turn requests",
            )
        data["turns"] = [bytes_of(groups[n]) for n in range(1, turns + 1)]
        data["bytes_per_turn"] = data["phases"]["active"]["total"] / turns
    for phase, elapsed in (
        ("idle", options.get("idle")),
        ("active", proof.get("seconds")),
        ("voice", proof.get("seconds")),
    ):
        if phase in phases and elapsed:
            measure = data["phases"][phase]
            measure["elapsed_seconds"] = elapsed
            measure["bytes_per_minute"] = measure["total"] * 60 / elapsed
    data["workload"] = {
        k: options.get(k, False)
        for k in (
            "agents",
            "turns",
            "seconds",
            "idle",
            "loss",
            "client",
            "frames",
            "paced",
            "lists",
            "observe_client",
            "resume",
            "paired",
            "pages",
            "mixed",
            "race",
            "interrupt",
        )
    }
    return data


def compare(left, right):
    before, after = read(left), read(right)
    check(before["workload"] == after["workload"], "unmatched workloads")
    result = {}
    for phase, old in before["phases"].items():
        if phase in ("repair", "fixture-write", "incomplete") or phase not in after["phases"]:
            continue
        new = after["phases"][phase]
        if old["total"]:
            result[phase] = {
                "bytes_saved": old["total"] - new["total"],
                "percent_saved": round(100 * (1 - new["total"] / old["total"]), 3),
                "same_event_counts": old["events"] == new["events"],
            }
    return {"before": before, "after": after, "comparison": result}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path, nargs="?")
    args = parser.parse_args()
    value = compare(args.before, args.after) if args.after else read(args.before)
    print(json.dumps(value, indent=2, sort_keys=True))
