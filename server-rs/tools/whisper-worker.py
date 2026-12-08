#!/usr/bin/env python3
"""The Rust Host's own engine that listens: a worker that keeps a local speech model loaded.

Started by the Host (`crates/clarp-speech/src/whisper.rs`) with the Host's speech Python
environment, and kept for as long as the Host runs. It reads a line of JSON at a time
on standard input and answers each with one line on standard output:

    -> {"op":"load","model_source":"small.en","compute_type":"int8","cpu_threads":0,"language":"en"}
    <- {"event":"ready"} | {"event":"load_error","error":"..."}
    -> {"op":"transcribe","id":"c1","path":"/.../clip.m4a","prompt":"...","beam_size":1,"language":"nb"}
    <- {"id":"c1","segments":[{"text":"...","no_speech_prob":0.1}]} | {"id":"c1","error":"..."}
    -> {"op":"probe","id":"p1","path":"/.../clip.m4a"}
    <- {"id":"p1","seconds":30.0}  # zero when unknown
    -> {"op":"quit"}

Supports both faster-whisper models and Cohere Transcribe 2 ONNX bundles (using pure NumPy,
ONNX Runtime, tokenizers, and PyAV from the existing speech environment).

With CLARP_WHISPER_FAKE=1 (or CLAUDE_PWA_STT_FAKE=1) no model is loaded and every clip is
heard as the same words for tests. CLARP_WHISPER_FAKE_SAYS names other words for it to hear.
"""
from __future__ import annotations

import copy
import gzip
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import traceback

COHERE_SUPPORTED_LANGUAGES = frozenset({
    'ar', 'de', 'el', 'en', 'es', 'fr', 'it', 'ja', 'ko', 'nl', 'pl', 'pt', 'vi', 'zh',
})
COHERE_MAX_BLOCK_BYTES = 16 * 1024 * 1024


class _FakeModel:
    """Hears the same thing in every clip for tests."""

    def transcribe(self, path, **asked):
        class Piece:
            text = ' ' + (os.environ.get('CLARP_WHISPER_FAKE_SAYS') or 'fake transcript.')
            no_speech_prob = 0.0
        return iter([Piece()]), None


def fake() -> bool:
    return (os.environ.get('CLARP_WHISPER_FAKE') == '1' or os.environ.get('CLAUDE_PWA_STT_FAKE') == '1'
            or bool(os.environ.get('CLARP_WHISPER_FAKE_SAYS')))


def _safe_bundle_path(raw: str) -> Path:
    if not isinstance(raw, str) or not raw or '\0' in raw or '\\' in raw:
        raise ValueError(f'Unsafe bundle path: {raw!r}')
    trail = raw.split('/')
    if any(part in ('', '.', '..') for part in trail):
        raise ValueError(f'Unsafe bundle path: {raw!r}')
    rel = Path(*trail)
    if rel.is_absolute():
        raise ValueError(f'Unsafe bundle path: {raw!r}')
    return rel


def _ensure_no_symlink_components(base: Path, rel: Path) -> Path:
    cur = base
    for part in rel.parts:
        cur = cur / part
        if cur.is_symlink():
            raise ValueError(f'Unsafe symlink in bundle path: {rel}')
    return cur


def _sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open('rb') as stream:
        while chunk := stream.read(256 * 1024):
            digest.update(chunk)
    return digest.hexdigest()


def restore_bundle_file(source: Path, target: Path, entry: dict, block_bytes: int) -> None:
    """Restore one raw or byte-shuffle-gzip-v1 bundle file and verify its SHA-256."""
    import numpy as np

    encoding = entry.get('encoding')
    expected_bytes = int(entry['bytes'])
    expected_sha256 = entry['sha256']
    if expected_bytes < 0:
        raise ValueError(f'Invalid target size for {target}')
    target.parent.mkdir(parents=True, exist_ok=True)
    if encoding == 'raw':
        shutil.copyfile(source, target)
        actual_sha256 = _sha256_file(target)
    elif encoding == 'byte-shuffle-gzip-v1':
        if not isinstance(block_bytes, int) or block_bytes < 4 or block_bytes % 4 != 0 or block_bytes > COHERE_MAX_BLOCK_BYTES:
            raise ValueError(f'Unsupported storage block size: {block_bytes!r}')
        digest = hashlib.sha256()
        with gzip.open(source, 'rb') as stream, target.open('wb') as output:
            remaining = expected_bytes
            while remaining > 0:
                count = min(remaining, block_bytes)
                block = stream.read(count)
                if len(block) != count:
                    raise ValueError(f'Truncated packed file: {source}')
                aligned = (count // 4) * 4
                if aligned:
                    restored = np.frombuffer(block[:aligned], dtype=np.uint8).reshape(4, -1).T.tobytes()
                else:
                    restored = b''
                if aligned < count:
                    restored += block[aligned:]
                output.write(restored)
                digest.update(restored)
                remaining -= count
            if stream.read(1):
                raise ValueError(f'Oversized packed file: {source}')
        actual_sha256 = digest.hexdigest()
    else:
        raise ValueError(f'Unsupported encoding: {encoding!r}')
    if target.stat().st_size != expected_bytes or actual_sha256 != expected_sha256:
        raise ValueError(f'Restored file checksum mismatch: {target}')


def _unpacked_bundle_valid(directory: Path, expected_files: dict | None = None) -> bool:
    manifest_path = directory / 'manifest.json'
    if not manifest_path.is_file() or manifest_path.is_symlink():
        return False
    try:
        manifest = json.loads(manifest_path.read_text(encoding='utf-8'))
    except (OSError, ValueError):
        return False
    if not isinstance(manifest, dict) or manifest.get('architecture') != 'encoder-cached-decoder':
        return False
    files = manifest.get('files')
    if not isinstance(files, dict) or not files:
        return False
    if expected_files is not None:
        if set(files.keys()) != set(expected_files.keys()):
            return False
        for name, expected in expected_files.items():
            actual = files.get(name)
            if not isinstance(actual, dict):
                return False
            if actual.get('sha256') != expected.get('sha256') or actual.get('bytes') != expected.get('bytes'):
                return False
    root_resolved = directory.resolve()
    for name, entry in files.items():
        try:
            rel = _safe_bundle_path(name)
            candidate = _ensure_no_symlink_components(directory, rel)
        except ValueError:
            return False
        if not candidate.is_file():
            return False
        try:
            if not candidate.resolve().is_relative_to(root_resolved):
                return False
            if candidate.stat().st_size != int(entry['bytes']):
                return False
        except (OSError, ValueError, KeyError, TypeError):
            return False
    return True


def ensure_cohere_unpacked(source: Path) -> Path:
    """Return a verified unpacked Cohere ONNX bundle directory, unpacking atomically on first load."""
    if (source / 'manifest.json').is_file():
        if not _unpacked_bundle_valid(source):
            raise ValueError(f'Invalid unpacked Cohere ONNX bundle: {source}')
        return source

    config_path = source / 'config.json'
    config = json.loads(config_path.read_text(encoding='utf-8'))
    bundle = config.get('onnx_bundle')
    if not isinstance(bundle, dict) or bundle.get('architecture') != 'encoder-cached-decoder':
        raise ValueError(f'Missing Cohere ONNX bundle metadata in {config_path}')
    files = bundle.get('files')
    if not isinstance(files, dict) or not files:
        raise ValueError('Cohere ONNX bundle manifest has no files')

    target = source / 'unpacked'
    if _unpacked_bundle_valid(target, expected_files=files):
        return target

    block_bytes = bundle.get('storage_block_bytes')
    if not isinstance(block_bytes, int) or block_bytes < 4 or block_bytes % 4 != 0 or block_bytes > COHERE_MAX_BLOCK_BYTES:
        raise ValueError(f'Unsupported storage block size: {block_bytes!r}')

    tmp = source / f'.unpacked.{os.getpid()}.tmp'
    if tmp.exists() or tmp.is_symlink():
        if tmp.is_dir() and not tmp.is_symlink():
            shutil.rmtree(tmp)
        else:
            tmp.unlink()
    tmp.mkdir(mode=0o700, parents=False, exist_ok=False)

    source_resolved = source.resolve()
    tmp_resolved = tmp.resolve()
    unpacked_manifest = copy.deepcopy(bundle)
    try:
        for name, entry in files.items():
            name_rel = _safe_bundle_path(name)
            asset_rel = _safe_bundle_path(entry['asset'])
            src = _ensure_no_symlink_components(source, asset_rel)
            if not src.is_file() or not src.resolve().is_relative_to(source_resolved):
                raise ValueError(f'Unsafe or missing bundle asset: {entry["asset"]}')
            packed_size = src.stat().st_size
            packed_hash = _sha256_file(src)
            if packed_size != int(entry['asset_bytes']) or packed_hash != entry['asset_sha256']:
                raise ValueError(f'Packed file checksum mismatch: {src}')
            dst = _ensure_no_symlink_components(tmp, name_rel)
            if not dst.parent.resolve().is_relative_to(tmp_resolved) if dst.parent.exists() else False:
                raise ValueError(f'Unsafe bundle destination: {name}')
            restore_bundle_file(src, dst, entry, block_bytes)
            if not dst.resolve().is_relative_to(tmp_resolved):
                raise ValueError(f'Unsafe bundle destination: {name}')
            unpacked_manifest['files'][name].update(
                asset=name,
                encoding='raw',
                asset_bytes=entry['bytes'],
                asset_sha256=entry['sha256'],
            )
        manifest_out = tmp / 'manifest.json'
        manifest_text = json.dumps(unpacked_manifest, ensure_ascii=False, indent=2) + '\n'
        with manifest_out.open('w', encoding='utf-8') as out:
            out.write(manifest_text)
            out.flush()
            os.fsync(out.fileno())
        if target.exists() or target.is_symlink():
            if _unpacked_bundle_valid(target, expected_files=files):
                shutil.rmtree(tmp, ignore_errors=True)
                return target
            if target.is_dir() and not target.is_symlink():
                shutil.rmtree(target)
            else:
                target.unlink()
        try:
            os.rename(tmp, target)
        except OSError:
            if _unpacked_bundle_valid(target, expected_files=files):
                shutil.rmtree(tmp, ignore_errors=True)
                return target
            raise
        return target
    except Exception:
        shutil.rmtree(tmp, ignore_errors=True)
        raise


def is_cohere_bundle(model_source: str) -> bool:
    source = Path(model_source)
    if not source.is_dir():
        return False
    manifest_path = source / 'manifest.json'
    if manifest_path.is_file():
        try:
            manifest = json.loads(manifest_path.read_text(encoding='utf-8'))
            if isinstance(manifest, dict) and manifest.get('architecture') == 'encoder-cached-decoder':
                return True
        except (OSError, ValueError):
            pass
    config_path = source / 'config.json'
    if config_path.is_file():
        try:
            config = json.loads(config_path.read_text(encoding='utf-8'))
            bundle = config.get('onnx_bundle')
            if isinstance(bundle, dict) and bundle.get('architecture') == 'encoder-cached-decoder':
                return True
        except (OSError, ValueError):
            pass
    return False


def normalize_cohere_language(language: str | None, prompts: dict | None = None) -> str:
    """Normalize a requested language tag to Cohere's supported codes, else 'auto'.

    Cohere Transcribe 2 supports 14 languages (ar, de, el, en, es, fr, it, ja, ko, nl, pl,
    pt, vi, zh). Norwegian (no/nb/nn), empty tags, and multi-language sets fall back to 'auto'.
    """
    supported = set(prompts.keys()) if isinstance(prompts, dict) and prompts else set(COHERE_SUPPORTED_LANGUAGES) | {'auto'}
    fallback = 'auto' if 'auto' in supported else next(iter(sorted(supported)))
    if not language or not isinstance(language, str):
        return fallback
    text = language.strip()
    if not text or ',' in text:
        return fallback
    primary = text.replace('_', '-').split('-', 1)[0].lower()
    if primary in supported:
        return primary
    return fallback


def decode_audio_mono_16k(path: str, sample_rate: int = 16000):
    """Decode any audio container to mono float32 PCM at sample_rate via PyAV."""
    import av
    import numpy as np

    resampler = av.audio.resampler.AudioResampler(
        format='fltp', layout='mono', rate=sample_rate,
    )
    pieces = []
    # A file-like input and restricted protocols keep a container within the uploaded clip.
    with open(path, 'rb') as stream_file, av.open(
        stream_file, mode='r', options={'protocol_whitelist': 'pipe'},
    ) as container:
        audio_stream = next((s for s in container.streams if s.type == 'audio'), None)
        if audio_stream is None:
            return np.zeros(0, dtype=np.float32)
        for frame in container.decode(audio_stream):
            for resampled in resampler.resample(frame):
                arr = resampled.to_ndarray()
                pieces.append(np.asarray(arr, dtype=np.float32).reshape(-1))
        for resampled in resampler.resample(None):
            arr = resampled.to_ndarray()
            pieces.append(np.asarray(arr, dtype=np.float32).reshape(-1))
    if not pieces:
        return np.zeros(0, dtype=np.float32)
    audio = np.concatenate(pieces).astype(np.float32, copy=False)
    if not np.isfinite(audio).all():
        audio = np.nan_to_num(audio, nan=0.0, posinf=0.0, neginf=0.0).astype(np.float32, copy=False)
    return audio


def cohere_features(audio, tables, config: dict) -> dict:
    """Compute normalized log-Mel features and boolean attention mask in pure NumPy."""
    import numpy as np

    waveform = np.asarray(audio, dtype=np.float32).reshape(-1).copy()
    count = int(waveform.shape[0])
    hop_size = int(config['hop_size'])
    valid_frames = count // hop_size
    if valid_frames < 2:
        raise ValueError('Audio must contain at least two feature frames (20 ms).')

    dither = float(config.get('dither', 0.0))
    if dither != 0.0:
        rng = np.random.default_rng(count)
        waveform += np.float32(dither) * rng.standard_normal(count, dtype=np.float32)

    preemphasis = np.float32(config.get('preemphasis', 0.0))
    if preemphasis != 0.0:
        emphasized = np.empty_like(waveform)
        emphasized[0] = waveform[0]
        emphasized[1:] = waveform[1:] - preemphasis * waveform[:-1]
        waveform = emphasized

    fft_size = int(config['fft_size'])
    window_size = int(config['window_size'])
    feature_bins = int(config['feature_bins'])
    freq_bins = fft_size // 2 + 1
    needed = window_size + feature_bins * freq_bins
    if len(tables) < needed:
        raise ValueError(f'frontend.f32 too small: expected at least {needed} float32 values, got {len(tables)}')
    window = np.asarray(tables[:window_size], dtype=np.float32)
    mel = np.asarray(tables[window_size:needed], dtype=np.float32).reshape(
        feature_bins, freq_bins,
    )

    # Center-pad waveform and window to match centered constant-padded STFT framing.
    pad = fft_size // 2
    padded = np.pad(waveform, (pad, pad), mode='constant')
    frames = np.lib.stride_tricks.sliding_window_view(padded, fft_size)[::hop_size]
    left = (fft_size - window_size) // 2
    right = fft_size - window_size - left
    padded_window = np.pad(window, (left, right), mode='constant')

    spectrum = np.fft.rfft(frames * padded_window, n=fft_size, axis=-1)
    power = (spectrum.real * spectrum.real + spectrum.imag * spectrum.imag).astype(np.float32)
    mel_energies = power @ mel.T
    values = np.log(mel_energies + np.float32(2.0 ** -24)).astype(np.float32)

    num_frames = int(values.shape[0])
    mask_1d = np.arange(num_frames) < valid_frames
    mask_col = mask_1d[:, None]
    masked = np.where(mask_col, values, np.float32(0.0))
    mean = masked.sum(axis=0, keepdims=True, dtype=np.float64) / valid_frames
    diff = np.where(mask_col, values - mean, 0.0)
    variance = (diff * diff).sum(axis=0, keepdims=True, dtype=np.float64) / (valid_frames - 1)
    norm = ((values - mean) / (np.sqrt(variance) + 1e-5)).astype(np.float32)
    norm = np.where(mask_col, norm, np.float32(0.0))
    return {
        'input_features': norm[None, :, :].astype(np.float32, copy=False),
        'attention_mask': mask_1d[None, :].astype(np.bool_, copy=False),
    }


def cohere_chunks(audio, config: dict):
    """Split long audio near low-energy boundaries within the model's chunk window."""
    import numpy as np

    start = 0
    total = int(len(audio))
    maximum = int(config['max_chunk_samples'])
    search_window = int(config['boundary_search_samples'])
    energy_window = int(config['energy_window_samples'])
    while start < total:
        end = min(start + maximum, total)
        if end < total:
            search_start = max(start, end - search_window)
            candidates = range(search_start, end - energy_window, energy_window)
            end = min(
                candidates,
                key=lambda offset: float(np.mean(audio[offset:offset + energy_window] ** 2)),
                default=(search_start + end) // 2,
            )
            if end <= start:
                end = min(start + maximum, total)
        yield audio[start:end]
        start = end


def _canonical_ort_name(name: str) -> str:
    return name.removeprefix('input.').removeprefix('output.')


def _run_ort(session, values: dict) -> dict:
    feeds = {item.name: values[_canonical_ort_name(item.name)] for item in session.get_inputs()}
    outputs = session.run(None, feeds)
    return {_canonical_ort_name(item.name): value for item, value in zip(session.get_outputs(), outputs)}


class _CohereModel:
    """Pure-NumPy + ONNX Runtime + PyAV runtime for Cohere Transcribe 2 models."""

    def __init__(self, source: Path, cpu_threads: int = 0) -> None:
        import numpy as np
        import onnxruntime as ort
        from tokenizers import Tokenizer

        model_dir = ensure_cohere_unpacked(source)
        self.config = json.loads((model_dir / 'manifest.json').read_text(encoding='utf-8'))
        self.tables = np.fromfile(model_dir / 'frontend.f32', dtype='<f4')
        self.tokenizer = Tokenizer.from_file(str(model_dir / 'tokenizer.json'))

        threads = int(cpu_threads) if cpu_threads and int(cpu_threads) > 0 else max(1, min(4, (os.cpu_count() or 4) // 2))
        ort.disable_telemetry_events()
        nano = self.config.get('source', {}).get('repository') == 'CohereLabs/cohere-transcribe-2.0-nano'
        self.sessions = []
        for stage in ('encoder', 'cache_init', 'decoder'):
            options = ort.SessionOptions()
            options.intra_op_num_threads = threads
            options.inter_op_num_threads = 1
            options.graph_optimization_level = (
                ort.GraphOptimizationLevel.ORT_ENABLE_ALL
                if nano
                else ort.GraphOptimizationLevel.ORT_ENABLE_BASIC
            )
            options.enable_cpu_mem_arena = stage == 'decoder'
            self.sessions.append(
                ort.InferenceSession(
                    str(model_dir / stage / 'model.onnx'),
                    options,
                    providers=['CPUExecutionProvider'],
                )
            )

    def _transcribe_chunk(self, chunk, language: str, mode: str) -> str:
        import numpy as np

        encoder, initializer, decoder = self.sessions
        encoded = _run_ort(encoder, cohere_features(chunk, self.tables, self.config))
        values = {
            'encoder_outputs.last_hidden_state': encoded['last_hidden_state'],
            'encoder_outputs.attention_mask': encoded['attention_mask'],
        }
        values.update(_run_ort(initializer, values))
        del values['encoder_outputs.last_hidden_state']
        del encoded
        for item in decoder.get_inputs():
            if 'self_attention_cache' in item.name:
                shape = [1, int(item.shape[1]), 0, int(item.shape[3])]
                values[_canonical_ort_name(item.name)] = np.zeros(shape, dtype=np.float32)

        def step(token: int) -> int:
            values['decoder_input_ids'] = np.array([[token]], dtype=np.int64)
            result = _run_ort(decoder, values)
            values.update({key: value for key, value in result.items() if key.startswith('cache.')})
            return int(result['logits'].reshape(-1).argmax())

        lang_prompts = self.config['prompts'][language]
        prompt = lang_prompts.get(mode) or lang_prompts.get('clean') or lang_prompts['verbatim']
        next_token = int(self.config['eos_token_id'])
        for token in prompt:
            next_token = step(int(token))
        generated = []
        eos = int(self.config['eos_token_id'])
        limit = max(0, int(self.config['max_length']) - len(prompt))
        for _ in range(limit):
            if next_token == eos:
                break
            generated.append(next_token)
            next_token = step(next_token)
        return self.tokenizer.decode(generated, skip_special_tokens=True).strip()

    def transcribe_segments(self, path: str, language: str | None = None, mode: str | None = None) -> list[dict]:
        sample_rate = int(self.config.get('sample_rate', 16000))
        hop_size = int(self.config.get('hop_size', 160))
        audio = decode_audio_mono_16k(path, sample_rate=sample_rate)
        min_samples = 2 * hop_size
        if len(audio) < min_samples:
            return []
        lang = normalize_cohere_language(language, self.config.get('prompts'))
        chosen_mode = mode if mode in ('clean', 'verbatim') else 'clean'
        texts = []
        for chunk in cohere_chunks(audio, self.config):
            if len(chunk) < min_samples:
                continue
            text = self._transcribe_chunk(chunk, lang, chosen_mode)
            if text:
                texts.append(text)
        joined = ' '.join(texts).strip()
        if not joined:
            return []
        return [{'text': joined, 'no_speech_prob': 0.0}]


def load(asked: dict):
    if fake():
        return _FakeModel()
    source = asked['model_source']
    if isinstance(source, str) and is_cohere_bundle(source):
        return _CohereModel(Path(source), cpu_threads=int(asked.get('cpu_threads') or 0))
    from faster_whisper import WhisperModel  # the heavy import, only where a model is wanted
    return WhisperModel(
        source, device='cpu', local_files_only=True,
        compute_type=asked.get('compute_type') or 'int8',
        cpu_threads=int(asked.get('cpu_threads') or 0),
    )


def beam_size(asked: dict) -> int:
    given = asked.get('beam_size', 1)
    if isinstance(given, bool) or not isinstance(given, int) or given < 1:
        raise ValueError(f'beam_size must be a positive int, got {given!r}')
    return min(given, 8)


def hear(model, asked: dict, language: str | None) -> list[dict]:
    if isinstance(model, _CohereModel):
        return model.transcribe_segments(
            asked['path'],
            language=asked.get('language') or language,
            mode=asked.get('mode'),
        )
    pieces, _about = model.transcribe(
        asked['path'],
        language=asked.get('language') or language,
        beam_size=beam_size(asked),
        condition_on_previous_text=False,
        initial_prompt=asked.get('prompt') or '',
        no_speech_threshold=0.7,
        log_prob_threshold=-0.9,
        compression_ratio_threshold=2.4,
        vad_filter=True,
        vad_parameters={'min_silence_duration_ms': 400, 'speech_pad_ms': 150},
    )
    return [{'text': piece.text, 'no_speech_prob': float(getattr(piece, 'no_speech_prob', 0.0))}
            for piece in pieces]


def say(answer: dict) -> None:
    sys.stdout.write(json.dumps(answer, separators=(',', ':')) + '\n')
    sys.stdout.flush()


def container_seconds(path: str) -> float:
    import av
    # A file-like input and restricted protocols keep a container within the uploaded clip.
    with open(path, 'rb') as audio, av.open(audio, mode='r', options={'protocol_whitelist': 'pipe'}) as container:
        stream = next((s for s in container.streams if s.type == 'audio'), None)
        if stream is None:
            return 0.0
        if container.duration:
            return float(container.duration) / av.time_base
        if stream.duration and stream.time_base:
            return float(stream.duration * stream.time_base)
        rate = int(stream.rate or 0)
        samples = sum(frame.samples for frame in container.decode(stream))
        return samples / rate if rate > 0 else 0.0


def probe(path: str) -> float:
    # A stuck decoder must not cost the loaded Whisper model or consume CPU beyond the deadline.
    try:
        result = subprocess.run([sys.executable, __file__, '--probe-file', path], stdout=subprocess.PIPE,
                                stderr=subprocess.DEVNULL, timeout=5, check=True)
        return float(result.stdout)
    except (OSError, ValueError, subprocess.SubprocessError):
        return 0.0


def main() -> int:
    model = None
    language: str | None = None
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            asked = json.loads(line)
        except json.JSONDecodeError:
            continue
        op = asked.get('op')
        if op == 'load':
            try:
                language = asked.get('language') or None
                model = load(asked)
                say({'event': 'ready'})
            except Exception as error:  # noqa: BLE001 - whatever the library fails with is the answer
                say({'event': 'load_error', 'error': f'{error}\n{traceback.format_exc()[-800:]}'})
                return 1
        elif op == 'probe':
            say({'id': asked.get('id'), 'seconds': probe(asked['path'])})
        elif op == 'transcribe':
            ident = asked.get('id')
            if model is None:
                say({'id': ident, 'error': 'model not loaded'})
                continue
            try:
                say({'id': ident, 'segments': hear(model, asked, language)})
            except Exception as error:  # noqa: BLE001 - one clip that fails is not the worker's end
                say({'id': ident, 'error': str(error)})
        elif op == 'quit':
            break
    return 0


if __name__ == '__main__':
    if len(sys.argv) == 3 and sys.argv[1] == '--probe-file':
        print(container_seconds(sys.argv[2]))
    else:
        sys.exit(main())
