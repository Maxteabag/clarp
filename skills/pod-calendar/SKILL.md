---
name: pod-calendar
description: Ask the Pod iOS app to add an Apple Calendar event. Use when the user provides or approves concrete event details.
---

# Pod Calendar

Use `pod-admin calendar`. Require a title, start, end, and
timezone or explicit offset. Never invent a time. Server acceptance means the
request reached the phone; EventKit permission or validation can still fail on
the device.
