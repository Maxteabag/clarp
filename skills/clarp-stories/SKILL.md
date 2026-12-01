---
name: clarp-stories
description: Publish bite-sized, visual-first Clarp Stories (screenshots, animated GIFs, or short videos) of anything the user would find genuinely interesting or fun to glance at.
---

# Clarp Stories

Share quick, visual-first Stories in the user's Clarp Story strip whenever you have something genuinely worth seeing: a slick UI build, a before/after screenshot, an animated GIF or short video clip of an app, game, chart, or animation in action, a visual milestone, or a cool discovery.

## Visuals First

Stories are meant to be glanced at, not read like reports. Always lead with a real visual:

- **Screenshots**: Prefer crisp, cropped PNG/JPEG/WebP screenshots that frame the interesting part cleanly.
- **Animated GIFs**: Great for quick loops, transitions, micro-interactions, and before/after toggles.
- **Short videos**: Keep clips punchy (**3–15 seconds**, MP4 H.264 recommended, or MOV/M4V/WebM). Add `--thumbnail` if the first frame is blank or dark.
- **Captions**: Keep `--caption` to **1–2 punchy lines** — never walls of text.
- **Text-only stories**: Supported when there is truly no visual, but strongly prefer a screenshot, GIF, or clip whenever one exists.

## Commands

`clarp-story` auto-resolves `--session` from `CLARP_SESSION` or `CLAUDE_PWA_SESSION` when omitted.

### Publish a screenshot or GIF

```bash
clarp-story publish --media ./dashboard.png \
  --title "New live metrics view" \
  --caption "Latency sparklines now update smoothly at 60 fps."
```

Shorthand (positional path works directly):

```bash
clarp-story ./transition.gif --caption "Spring physics on the new drawer"
```

### Publish a short video clip (with optional poster thumbnail)

```bash
clarp-story publish --media ./demo-clip.mp4 \
  --thumbnail ./demo-poster.png \
  --title "Physics sandbox in motion" \
  --caption "10s capture of the new particle collision shader."
```

### Publish a multi-slide Story sequence

Pass `--media` multiple times to publish ordered slides in one Story group (for example, before/after or a 3-step visual progression):

```bash
clarp-story publish \
  --media ./before.png \
  --media ./after.png \
  --title "Layout polish" \
  --caption "Before and after tightening the card spacing."
```

### List or delete your Stories

```bash
clarp-story list
clarp-story delete <ARTIFACT_ID>
```

You can also attach `--url https://...` to link to a live preview, PR, or page.

## Judgment and Restraint

- **Post what's worth a glance**: Share real visual highlights, working demos, surprising findings, or finished visual milestones — not routine plumbing, passing unit tests, or plain text status updates.
- **Never fabricate visuals**: Only publish real captures, renders, or outputs from actual work.
- **Never bypass approvals**: Stories are for sharing highlights, not asking for permission or sneaking past explicit approval flows.
