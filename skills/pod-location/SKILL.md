---
name: pod-location
description: Request the user's current location through the Pod phone app. Use when a task genuinely requires current physical position.
---

# Pod Location

Run `pod-admin location --session "$CLARP_SESSION"`. The phone owns the
permission prompt and the user may decline. Reuse a sufficiently recent fix and
continue without location when approval is not provided.
