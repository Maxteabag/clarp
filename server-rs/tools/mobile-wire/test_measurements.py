"""Cheap accounting invariants. No network, simulator or Host required."""

import io
from unittest import TestCase

from analyze import audit, mixed_totals, summarize
from pages import page_if_current
from voice import frame, read_frame
from wire import patch


class FrameBuffer(io.BytesIO):
    def sendall(self, data):
        self.write(data)


class FrameTests(TestCase):
    def test_control_and_both_extended_lengths_with_masking(self):
        for masked in (False, True):
            for n, extra in [(0, 0), (125, 0), (126, 2), (65535, 2), (65536, 8)]:
                with self.subTest(mask=masked, n=n):
                    payload = b"\x7f" * n
                    wire = FrameBuffer()
                    sent = frame(wire, 2, payload, masked)
                    self.assertEqual(sent, n + 2 + extra + (4 if masked else 0))
                    wire.seek(0)
                    self.assertEqual(read_frame(wire, masked), (2, payload, sent))

    def test_copy_literal_and_digest(self):
        # sha256("abc"), output length 3, copy 2 from offset 1, literal 'c'.
        digest = bytes.fromhex("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        records = bytes([3, 5, 1, 2, 99])
        self.assertEqual(patch(digest + records, b" ab"), b"abc")
        for bad in [
            digest + bytes([3, 5, 2, 2, 99]),
            digest + records[:-1],
            digest + records + b"\x00",
            bytes(32) + records,
        ]:
            with self.assertRaises((RuntimeError, IndexError, ValueError)):
                patch(bad, b" ab")

    def test_shared_chunk_is_counted_once(self):
        record = {
            "kind": "sse",
            "up": 0,
            "down": 23,
            "body": 17,
            "decoded": 6,
            "events": [{"name": "comment", "decoded": 3}] * 2,
        }
        totals = summarize([record])
        self.assertEqual(totals["events"], {"comment": 2})
        self.assertEqual(totals["total"], 23)
        with self.assertRaises(ValueError):
            summarize([{**record, "decoded": 5}])

    def test_rejects_fabricated_lengths_and_304_content(self):
        first = {
            "kind": "http",
            "method": "GET",
            "name": "/peers",
            "up": 70,
            "down": 102,
            "headers": 100,
            "body": 2,
            "status": 200,
        }
        for wrong in [
            {**first, "down": 101},
            {**first, "status": 304},
            {"kind": "sse", "up": 0, "body": 17, "down": 22},
            {"kind": "ws", "name": 1, "body": 100, "up": 102, "down": 0},
        ]:
            with self.assertRaises(ValueError):
                audit({"records": [first, wrong], "proof": {}})


class PageTests(TestCase):
    def test_only_the_authenticated_current_projection_can_replace_an_http_read(self):
        prior = {
            "latest_revision": 42,
            "conversation_id": "conv",
            "coordination": {"visibility": "hide"},
        }
        page = dict(
            **{**prior, "latest_revision": 45},
            turns=[{"revision": 42}, {"revision": 45}],
            has_more=False,
            replace_required=False,
            missing=False,
            includes_automated=False,
            last_message="A new answer",
        )
        event = {
            "session": "pilot",
            "agent_id": "A",
            "conversation_id": "conv",
            "rows_from": 40,
            "head_revision": 44,
            "rows": page,
        }

        def apply(**changes):
            return page_if_current({**event, **changes}, prior, "pilot", "A")

        self.assertEqual(apply(), {**page, "turns": [{"revision": 45}]})
        for change in [
            {"session": "other"},
            {"agent_id": "other"},
            {"conversation_id": "outdated"},
            {"words_withheld": True},
            {"rows_from": 43},
            {"rows_from": 0},
            {"head_revision": 46},
            {"rows": None},
            {"rows": []},
        ]:
            with self.subTest(change=change):
                self.assertIsNone(apply(**change))
        for change in [
            {"latest_revision": 42},
            {"includes_automated": True},
            {"missing": True},
            {"has_more": True},
            {"replace_required": True},
            {"coordination": {"visibility": "show"}},
        ]:
            with self.subTest(change=change):
                self.assertIsNone(apply(rows={**page, **change}))


class MatchedWorkloadTests(TestCase):
    def test_shared_writes_enter_each_side_exactly_once_and_only_real_reads_are_charged(self):
        records = []

        def row(n, phase, method, path):
            return {
                "kind": "http",
                "phase": phase,
                "turn": n,
                "method": method,
                "name": path,
                "up": 5,
                "down": 10,
                "headers": 9,
                "body": 1,
                "status": 200,
            }

        for n in [1, 2]:
            for path in ["/send", "/artifacts", "/desktop-presence"]:
                records.append(row(n, "shared", "POST", path))
            for source in ["cursor", "pages"]:
                for path in ["/agents/snapshot", "/artifacts"]:
                    records.append(row(n, source, "GET", path))
                if source == "cursor" or n == 1:
                    records.append(row(n, source, "GET", "/log"))
        capture = {
            "records": records,
            "options": {"turns": 2, "mixed": True, "client": True},
            "proof": {
                "seconds": 60,
                "matched_lists": 4,
                "stored": 2,
                "swift": 1,
                "reads": [{"turn": 1, "carried": False}, {"turn": 2, "carried": True}],
            },
        }
        totals = mixed_totals(capture)
        self.assertEqual(totals["before"]["total"], 12 * 15)
        self.assertEqual(totals["after"]["total"], 11 * 15)
        self.assertEqual(totals["after"]["bytes_per_turn"], 82.5)
        self.assertEqual(totals["after"]["bytes_per_minute"], 165)

        # Idle controls differ by design. They cost bytes on one leg only.
        def control(name, number=None):
            return {
                "kind": "sse",
                "name": "chunk",
                "up": 0,
                "down": 10,
                "decoded": 64,
                "body": 5,
                "phase": "cursor",
                "turn": 1,
                "events": [{"name": name, "id": number, "decoded": 64}],
            }

        with_beat = mixed_totals({**capture, "records": records + [control("heartbeat")]})
        self.assertEqual(with_beat["before"]["total"], 190)
        self.assertEqual(with_beat["before"]["events"], {"heartbeat": 1})
        for event in [control("heartbeat", 1), control("agent-state", 2)]:
            with self.assertRaises(ValueError):
                mixed_totals({**capture, "records": records + [event]})
        for bad in [
            records[1:],
            records + [records[0]],
            records + [row(2, "pages", "GET", "/log")],
        ]:
            with self.assertRaises(ValueError):
                mixed_totals({**capture, "records": bad})
