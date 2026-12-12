"""Cheap accounting invariants. No network, simulator or Host required."""

import io
from unittest import TestCase

from analyze import audit, summarize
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
