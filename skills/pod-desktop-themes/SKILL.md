---
name: pod-desktop-themes
description: Author a theme document for the Rust desktop Theme Studio and check its colors, geometry, type and motion.
---

# Pod desktop themes

Only the Rust desktop builds with **Theme Studio** can import a theme.
Check Settings → Appearance or Ctrl+K for that action. It requires no Host
contract or server setting. Older desktops and other clients do not load
these documents. If Studio is unavailable, offer a built-in reading theme.

Start from one complete object in `desktop-rs/core/src/personalities.json`
in a matching desktop checkout, or from a copy opened in Studio. Preserve
the field names, change the identity, then design the surfaces, typography
and grammar together. Use the schema and limits in
`desktop-rs/docs/theme-engine.md`. A document contains exactly one object,
in JSON or TOML. Supply opaque sRGB hex or [lightness, chroma, hue] in OKLCH.
Only the scrim accepts alpha. The outer radius equals inner radius plus inset.

The editor validates a draft before applying it. Report the diagnostic and
adjust the source if validation fails. A preview is not a saved change.
Applying replaces the local custom slot. The button states when it will also
clear that slot's color and font overrides. Preserve unrelated preferences.
For a requested portable theme, supply the standalone document via pod-files.
Do not publish a desktop theme as a dashboard, a Host setting or a full
settings export.
