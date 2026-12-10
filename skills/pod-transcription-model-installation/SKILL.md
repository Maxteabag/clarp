---
name: pod-transcription-model-installation
description: Recommend and install a managed Pod server transcription model. Use when a user wants model options, a model download, better language coverage, or help enabling Host transcription. Do not use for custom adapter installation.
---

# Pod Transcription Model Installation

Start by inspecting the Host's live catalog:

```bash
pod-admin transcription list
```

Offer two or three models marked `download` or `installed`, prioritizing the
catalog's recommendation. Explain language coverage, download size, and weight
in plain language. Never suggest a model marked `unsupported`.

Note on Cohere Transcribe 2 (`cohere-transcribe:2.0-nano`, `cohere-transcribe:2.0`):
these ONNX models support 14 languages (`ar`, `de`, `el`, `en`, `es`, `fr`, `it`,
`ja`, `ko`, `nl`, `pl`, `pt`, `vi`, `zh`). They do **not** support Norwegian
(`no`/`nb`/`nn`); recommend a multilingual `faster-whisper` model instead when
Norwegian is needed. Unsupported language tags fall back to automatic detection.

Before downloading or changing the active model, get explicit authorization
for the exact model and whether it should become the Host default. A model
download can be large and changes Host storage; selecting it changes future
transcription behavior.

Install the approved model:

```bash
pod-admin transcription install <model-id>
```

If the user also approved making it the default:

```bash
pod-admin transcription use <model-id>
```

Restart the Pod server after changing the default, using the platform and
service path reported by `pod-admin paths`. Then verify the live catalog:

```bash
pod-admin transcription test
```

Report the installed model ID, whether it became the default, and the test
result. Do not claim success from downloaded files alone; the live capability
response must advertise the model.

Use `pod-transcription` for removal, diagnostics, or custom adapters.
