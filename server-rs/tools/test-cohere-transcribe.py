#!/usr/bin/env python3
"""Unit tests for the Cohere Transcribe 2 pure-NumPy/ONNX/PyAV worker support."""
from __future__ import annotations

import gzip
import hashlib
import json
import os
from pathlib import Path
import runpy
import sys
from types import SimpleNamespace
import unittest
from unittest.mock import patch
import wave

import numpy as np

sys.path.insert(0, str(Path(__file__).resolve().parent))
import scratch

WORKER_PATH = Path(__file__).resolve().with_name("whisper-worker.py")
worker = runpy.run_path(str(WORKER_PATH))


def pack_bsgz(raw: bytes, block_bytes: int) -> bytes:
    """Pack raw bytes using byte-shuffle-gzip-v1 in blocks of block_bytes."""
    out = bytearray()
    for start in range(0, len(raw), block_bytes):
        chunk = raw[start:start + block_bytes]
        aligned = (len(chunk) // 4) * 4
        if aligned:
            shuffled = np.frombuffer(chunk[:aligned], dtype=np.uint8).reshape(-1, 4).T.tobytes()
            out.extend(shuffled)
        if aligned < len(chunk):
            out.extend(chunk[aligned:])
    return gzip.compress(bytes(out))


def make_bundle_config(entries: dict, block_bytes: int = 1024) -> dict:
    return {
        "model_type": "cohere_asr_v2",
        "onnx_bundle": {
            "schema_version": 1,
            "architecture": "encoder-cached-decoder",
            "sample_rate": 16000,
            "feature_bins": 128,
            "fft_size": 512,
            "window_size": 400,
            "hop_size": 160,
            "dither": 1e-5,
            "preemphasis": 0.97,
            "max_chunk_samples": 560000,
            "boundary_search_samples": 80000,
            "energy_window_samples": 1600,
            "eos_token_id": 3,
            "max_length": 32,
            "storage_block_bytes": block_bytes,
            "source": {"repository": "CohereLabs/cohere-transcribe-2.0-nano"},
            "prompts": {
                "en": {"clean": [13764, 7, 4, 5, 222, 62], "verbatim": [13764, 7, 4, 5, 221, 62]},
                "de": {"clean": [13764, 7, 4, 5, 222, 76], "verbatim": [13764, 7, 4, 5, 221, 76]},
                "auto": {"clean": [13764, 7, 4, 5, 222, 21], "verbatim": [13764, 7, 4, 5, 221, 21]},
            },
            "files": entries,
        },
    }


def make_tables(window_size: int = 400, feature_bins: int = 128, fft_size: int = 512) -> np.ndarray:
    freq_bins = fft_size // 2 + 1
    window = np.hanning(window_size).astype(np.float32)
    # Build a simple non-negative triangular-like filterbank across frequency bins.
    mel = np.zeros((feature_bins, freq_bins), dtype=np.float32)
    for idx in range(feature_bins):
        center = int((idx + 1) * (freq_bins - 1) / (feature_bins + 1))
        mel[idx, center] = 1.0
        if center > 0:
            mel[idx, center - 1] = 0.5
        if center + 1 < freq_bins:
            mel[idx, center + 1] = 0.5
    return np.concatenate([window, mel.reshape(-1)]).astype(np.float32)


class CohereFrontendTests(unittest.TestCase):
    def setUp(self):
        self.config = make_bundle_config({})["onnx_bundle"]
        self.tables = make_tables()

    def test_features_shape_mask_and_finite_for_tone_and_silence(self):
        # 1.0 second 440 Hz tone at 16 kHz -> 100 valid frames, 101 total frames.
        t = np.arange(16000, dtype=np.float32) / 16000.0
        tone = 0.25 * np.sin(2.0 * np.pi * 440.0 * t)
        out = worker["cohere_features"](tone, self.tables, self.config)
        feats = out["input_features"]
        mask = out["attention_mask"]
        self.assertEqual(feats.shape, (1, 101, 128))
        self.assertEqual(feats.dtype, np.float32)
        self.assertEqual(mask.shape, (1, 101))
        self.assertEqual(mask.dtype, np.bool_)
        self.assertTrue(np.isfinite(feats).all())
        self.assertEqual(int(mask.sum()), 100)
        self.assertFalse(bool(mask[0, -1]))
        # Masked trailing frame must be zeroed.
        self.assertTrue(np.all(feats[0, -1, :] == 0.0))
        # Valid frames should be approximately zero-mean per feature bin.
        valid_mean = feats[0, :100, :].mean(axis=0)
        self.assertLess(float(np.max(np.abs(valid_mean))), 1e-4)

        # Digital silence with dither enabled and disabled must remain finite.
        silence = np.zeros(1600, dtype=np.float32)
        silent_out = worker["cohere_features"](silence, self.tables, self.config)
        self.assertEqual(silent_out["input_features"].shape, (1, 11, 128))
        self.assertTrue(np.isfinite(silent_out["input_features"]).all())

        no_dither = dict(self.config, dither=0.0)
        silent_no_dither = worker["cohere_features"](silence, self.tables, no_dither)
        self.assertTrue(np.isfinite(silent_no_dither["input_features"]).all())
        self.assertTrue(np.all(silent_no_dither["input_features"] == 0.0))

    def test_short_clip_boundary(self):
        # Exactly 2 frames (320 samples) succeeds; 319 samples fails.
        ok = worker["cohere_features"](np.zeros(320, dtype=np.float32), self.tables, self.config)
        self.assertEqual(ok["input_features"].shape, (1, 3, 128))
        self.assertEqual(int(ok["attention_mask"].sum()), 2)
        with self.assertRaisesRegex(ValueError, "two feature frames"):
            worker["cohere_features"](np.zeros(319, dtype=np.float32), self.tables, self.config)

    def test_chunk_splitter_picks_low_energy_boundary(self):
        cfg = dict(
            self.config,
            max_chunk_samples=1000,
            boundary_search_samples=400,
            energy_window_samples=100,
        )
        # High energy everywhere except [700:800], which is silent.
        audio = np.ones(1500, dtype=np.float32) * 0.5
        audio[700:800] = 0.0
        parts = list(worker["cohere_chunks"](audio, cfg))
        self.assertEqual(len(parts), 2)
        self.assertEqual(len(parts[0]), 700)
        self.assertEqual(len(parts[1]), 800)

    def test_pyav_decodes_stereo_44k_wav_to_mono_16k(self):
        temp = Path(self.enterContext(scratch.directory("cohere-av-")))
        wav_path = temp / "clip.wav"
        with wave.open(str(wav_path), "wb") as handle:
            handle.setnchannels(2)
            handle.setsampwidth(2)
            handle.setframerate(44100)
            t = np.arange(8820) / 44100.0
            mono = (np.sin(2 * np.pi * 440.0 * t) * 16000).astype("<i2")
            stereo = np.stack([mono, mono], axis=-1).reshape(-1)
            handle.writeframes(stereo.tobytes())
        decoded = worker["decode_audio_mono_16k"](str(wav_path), sample_rate=16000)
        self.assertEqual(decoded.dtype, np.float32)
        self.assertEqual(decoded.ndim, 1)
        self.assertTrue(np.isfinite(decoded).all())
        self.assertGreaterEqual(len(decoded), 3100)
        self.assertLessEqual(len(decoded), 3300)


class CohereUnpackerTests(unittest.TestCase):
    def _build_packed_bundle(self, root: Path, block_bytes: int = 32) -> tuple[bytes, bytes]:
        # Multi-block payload with non-4-byte-aligned trailing bytes (32 * 2 + 5 = 69 bytes).
        weights = bytes((i * 37 + 13) % 256 for i in range(69))
        packed = pack_bsgz(weights, block_bytes)
        raw_graph = b"onnx-graph-bytes"

        (root / "encoder").mkdir(parents=True, exist_ok=True)
        (root / "encoder" / "model.onnx").write_bytes(raw_graph)
        (root / "encoder" / "model.onnx.data.bsgz").write_bytes(packed)

        entries = {
            "encoder/model.onnx": {
                "asset": "encoder/model.onnx",
                "encoding": "raw",
                "bytes": len(raw_graph),
                "sha256": hashlib.sha256(raw_graph).hexdigest(),
                "asset_bytes": len(raw_graph),
                "asset_sha256": hashlib.sha256(raw_graph).hexdigest(),
            },
            "encoder/model.onnx.data": {
                "asset": "encoder/model.onnx.data.bsgz",
                "encoding": "byte-shuffle-gzip-v1",
                "bytes": len(weights),
                "sha256": hashlib.sha256(weights).hexdigest(),
                "asset_bytes": len(packed),
                "asset_sha256": hashlib.sha256(packed).hexdigest(),
            },
        }
        (root / "config.json").write_text(
            json.dumps(make_bundle_config(entries, block_bytes=block_bytes)),
            encoding="utf-8",
        )
        return raw_graph, weights

    def test_unpacks_verifies_and_reuses_atomically(self):
        root = Path(self.enterContext(scratch.directory("cohere-unpack-")))
        raw_graph, weights = self._build_packed_bundle(root)
        self.assertTrue(worker["is_cohere_bundle"](str(root)))

        unpacked = worker["ensure_cohere_unpacked"](root)
        self.assertEqual(unpacked, root / "unpacked")
        self.assertEqual((unpacked / "encoder" / "model.onnx").read_bytes(), raw_graph)
        self.assertEqual((unpacked / "encoder" / "model.onnx.data").read_bytes(), weights)
        self.assertTrue((unpacked / "manifest.json").is_file())
        self.assertEqual(list(root.glob(".unpacked.*.tmp")), [])

        # Second call reuses existing unpacked directory without re-reading packed .bsgz.
        (root / "encoder" / "model.onnx.data.bsgz").unlink()
        self.assertEqual(worker["ensure_cohere_unpacked"](root), unpacked)
        # Direct pre-unpacked bundle directory is also accepted directly.
        self.assertTrue(worker["is_cohere_bundle"](str(unpacked)))
        self.assertEqual(worker["ensure_cohere_unpacked"](unpacked), unpacked)

    def test_rejects_corrupt_packed_or_restored_checksum_and_cleans_tmp(self):
        root = Path(self.enterContext(scratch.directory("cohere-corrupt-")))
        self._build_packed_bundle(root)
        # Corrupt one byte inside the packed file without changing its length.
        bsgz_path = root / "encoder" / "model.onnx.data.bsgz"
        bad = bytearray(bsgz_path.read_bytes())
        bad[-1] ^= 0xFF
        bsgz_path.write_bytes(bytes(bad))
        with self.assertRaisesRegex(ValueError, "checksum mismatch"):
            worker["ensure_cohere_unpacked"](root)
        self.assertFalse((root / "unpacked").exists())
        self.assertEqual(list(root.glob(".unpacked.*.tmp")), [])

    def test_rejects_truncated_and_oversized_packed_streams(self):
        root = Path(self.enterContext(scratch.directory("cohere-size-")))
        self._build_packed_bundle(root)
        cfg = json.loads((root / "config.json").read_text(encoding="utf-8"))
        # Write a shorter payload matching asset_bytes/asset_sha256, but shorter than restored bytes.
        short_packed = pack_bsgz(b"1234", 32)
        bsgz_path = root / "encoder" / "model.onnx.data.bsgz"
        bsgz_path.write_bytes(short_packed)
        entry = cfg["onnx_bundle"]["files"]["encoder/model.onnx.data"]
        entry["asset_bytes"] = len(short_packed)
        entry["asset_sha256"] = hashlib.sha256(short_packed).hexdigest()
        (root / "config.json").write_text(json.dumps(cfg), encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "Truncated packed file"):
            worker["ensure_cohere_unpacked"](root)

        # Write a longer payload than restored bytes.
        long_packed = pack_bsgz(b"x" * 100, 32)
        bsgz_path.write_bytes(long_packed)
        entry["asset_bytes"] = len(long_packed)
        entry["asset_sha256"] = hashlib.sha256(long_packed).hexdigest()
        (root / "config.json").write_text(json.dumps(cfg), encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "Oversized packed file"):
            worker["ensure_cohere_unpacked"](root)

    def test_rejects_path_traversal_and_symlinks(self):
        for bad_path in ("../outside", "/etc/passwd", "a/../b", "a\\b", "./file"):
            root = Path(self.enterContext(scratch.directory("cohere-trav-")))
            self._build_packed_bundle(root)
            cfg = json.loads((root / "config.json").read_text(encoding="utf-8"))
            entry = cfg["onnx_bundle"]["files"].pop("encoder/model.onnx")
            cfg["onnx_bundle"]["files"][bad_path] = entry
            (root / "config.json").write_text(json.dumps(cfg), encoding="utf-8")
            with self.subTest(bad_path=bad_path), self.assertRaisesRegex(ValueError, "Unsafe bundle path"):
                worker["ensure_cohere_unpacked"](root)

        root = Path(self.enterContext(scratch.directory("cohere-link-")))
        outside = Path(self.enterContext(scratch.directory("cohere-ext-")))
        secret = outside / "secret"
        secret.write_bytes(b"onnx-graph-bytes")
        self._build_packed_bundle(root)
        target = root / "encoder" / "model.onnx"
        target.unlink()
        target.symlink_to(secret)
        with self.assertRaisesRegex(ValueError, "symlink"):
            worker["ensure_cohere_unpacked"](root)


class CohereLanguageAndInferenceTests(unittest.TestCase):
    def test_language_normalization(self):
        norm = worker["normalize_cohere_language"]
        for code in ("ar", "de", "el", "en", "es", "fr", "it", "ja", "ko", "nl", "pl", "pt", "vi", "zh"):
            self.assertEqual(norm(code), code)
        self.assertEqual(norm("en-US"), "en")
        self.assertEqual(norm("en_GB"), "en")
        self.assertEqual(norm("ZH-CN"), "zh")
        self.assertEqual(norm("  fr-CA "), "fr")
        # Unsupported languages (including Norwegian) and multi-language sets fall back to auto.
        for unsupported in (None, "", "   ", "auto", "no", "nb", "nn", "nb-NO", "no,en", "sv", "da"):
            self.assertEqual(norm(unsupported), "auto", f"for {unsupported!r}")

    def test_cohere_model_decode_loop_and_clean_default_mode(self):
        root = Path(self.enterContext(scratch.directory("cohere-infer-")))
        tables = make_tables()
        (root / "frontend.f32").write_bytes(tables.astype("<f4").tobytes())
        (root / "tokenizer.json").write_text("{}", encoding="utf-8")
        for stage in ("encoder", "cache_init", "decoder"):
            (root / stage).mkdir()
            (root / stage / "model.onnx").write_bytes(b"g")
            (root / stage / "model.onnx.data").write_bytes(b"d")

        files = {}
        for rel in (
            "frontend.f32",
            "tokenizer.json",
            "encoder/model.onnx",
            "encoder/model.onnx.data",
            "cache_init/model.onnx",
            "cache_init/model.onnx.data",
            "decoder/model.onnx",
            "decoder/model.onnx.data",
        ):
            data = (root / rel).read_bytes()
            files[rel] = {
                "asset": rel,
                "encoding": "raw",
                "bytes": len(data),
                "sha256": hashlib.sha256(data).hexdigest(),
                "asset_bytes": len(data),
                "asset_sha256": hashlib.sha256(data).hexdigest(),
            }
        manifest = make_bundle_config(files)["onnx_bundle"]
        (root / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")

        wav_path = root / "speech.wav"
        with wave.open(str(wav_path), "wb") as handle:
            handle.setnchannels(1)
            handle.setsampwidth(2)
            handle.setframerate(16000)
            handle.writeframes(np.zeros(1600, dtype="<i2").tobytes())

        seen_prompt_tokens = []

        class FakeSession:
            def __init__(self, model_path, options, providers):
                self.stage = Path(model_path).parent.name
                self.step_count = 0

            def get_inputs(self):
                if self.stage == "encoder":
                    return [SimpleNamespace(name="input_features"), SimpleNamespace(name="input.attention_mask")]
                if self.stage == "cache_init":
                    return [
                        SimpleNamespace(name="encoder_outputs.last_hidden_state"),
                        SimpleNamespace(name="encoder_outputs.attention_mask"),
                    ]
                return [
                    SimpleNamespace(name="decoder_input_ids"),
                    SimpleNamespace(name="encoder_outputs.attention_mask"),
                    SimpleNamespace(name="input.cache.self_attention_cache.layers.0.keys", shape=[1, 4, "p", 128]),
                    SimpleNamespace(name="input.cache.cross_attention_cache.layers.0.keys", shape=[1, 8, "s", 128]),
                ]

            def get_outputs(self):
                if self.stage == "encoder":
                    return [SimpleNamespace(name="last_hidden_state"), SimpleNamespace(name="output.attention_mask")]
                if self.stage == "cache_init":
                    return [SimpleNamespace(name="cache.cross_attention_cache.layers.0.keys")]
                return [
                    SimpleNamespace(name="logits"),
                    SimpleNamespace(name="output.cache.self_attention_cache.layers.0.keys"),
                ]

            def run(self, _names, feeds):
                if self.stage == "encoder":
                    return [np.zeros((1, 2, 768), dtype=np.float32), np.ones((1, 2), dtype=np.int32)]
                if self.stage == "cache_init":
                    return [np.zeros((1, 8, 2, 128), dtype=np.float32)]
                token = int(feeds["decoder_input_ids"][0, 0])
                seen_prompt_tokens.append(token)
                self.step_count += 1
                prev = feeds["input.cache.self_attention_cache.layers.0.keys"]
                grown = np.zeros((1, 4, prev.shape[2] + 1, 128), dtype=np.float32)
                logits = np.full((1, 1, 100), -10.0, dtype=np.float32)
                # Emit token 42 after 6-token prompt, then EOS (3).
                if self.step_count == 6:
                    logits[0, 0, 42] = 10.0
                else:
                    logits[0, 0, 3] = 10.0
                return [logits, grown]

        class FakeTokenizer:
            @classmethod
            def from_file(cls, _path):
                return cls()

            def decode(self, ids, skip_special_tokens=True):
                return f"decoded:{ids}"

        fake_ort = SimpleNamespace(
            disable_telemetry_events=lambda: None,
            SessionOptions=lambda: SimpleNamespace(),
            GraphOptimizationLevel=SimpleNamespace(ORT_ENABLE_ALL=99, ORT_ENABLE_BASIC=1),
            InferenceSession=FakeSession,
        )
        fake_tokenizers = SimpleNamespace(Tokenizer=FakeTokenizer)

        with patch.dict(os.environ, {"CLARP_WHISPER_FAKE": "0"}), patch.dict(
            "sys.modules", {"onnxruntime": fake_ort, "tokenizers": fake_tokenizers}
        ):
            model = worker["load"]({"model_source": str(root), "cpu_threads": 2})
            segments = worker["hear"](model, {"path": str(wav_path), "language": "en-US"}, None)
        self.assertEqual(segments, [{"text": "decoded:[42]", "no_speech_prob": 0.0}])
        # Confirm clean mode (token 222) and English (token 62) were fed in the prompt.
        self.assertEqual(seen_prompt_tokens[:6], [13764, 7, 4, 5, 222, 62])


if __name__ == "__main__":
    unittest.main()
