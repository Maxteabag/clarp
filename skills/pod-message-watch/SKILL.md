---
name: pod-message-watch
description: Watch for expected WhatsApp or email replies and wake a Pod agent when matching messages arrive. Requires a configured provider CLI.
---

# Pod Message Watch

This optional integration requires `wacli` for WhatsApp or `himalaya` for
email. Register one Pod background job per watched target and use
`pod-self-prompt` for matching deliveries. Outbound replies remain separate
external actions requiring the user's authorization. The shared message-watch
worker is an adopted lifecycle worker: registration captures its process
identity, its status heartbeat renews the exact target IDs encoded in its launch
arguments, every delivery checks the cancellation gate, and normal shutdown
finishes each target job.

Run the managed worker at
`pod-message-watch`.
It stores the generation-specific handle returned for each target and fails
closed when registration or the cancellation gate is unavailable.
