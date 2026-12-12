# Pod Organizations

`pod-org-host` manages membership, device enrollment, signed policy, shared rooms, skills and model routing. Each person works on a separate Rust Host. The [enterprise pilot](deploy/enterprise-pilot/README.md) includes a private inference service and both Host options.

## What members choose

The [example policy](deploy/enterprise-pilot/routing.example.json) offers three profiles.

- **Local** (`local`) uses the organization's own inference service. Its route has no cloud fallback.
- **Europe** (`europe`) is the default. Map it to a deployment approved for processing in Europe.
- **Global** (`global`) permits worldwide processing for eligible work. When the Host detects secrets or personal information in a managed prompt, the example sends the scrubbed request to **Local**. An organization can choose **Europe** as its DLP fallback if its policy permits.

These names are examples. The profile ID selects the route. Keep each ID in sync with the [private routing rules](deploy/enterprise-pilot/bifrost-config.example.json). Verify deployment locations, failover and egress controls independently. A label cannot enforce residency. Voice, external tools and direct CLI traffic have their own destinations.

The public discovery document lists labels and profile metadata. The Host reads the member's verified `GET /v1/bundle` and publishes the effective choices on `GET /server-info` and `GET /agent-model-options`. On builds with effort support, set `supports_effort` only for routes that accept low, medium and high effort. Medium is the default. Omit the field for other routes and for compatibility with older bundles.

## Who can use their own service

Keep `managed_mode` true and `allow_raw_models` explicitly false in organization policy. A member normally sees only managed profiles. An owner can [grant direct selection to individual members](docs/developer-routing.md). Those members retain the managed choices and sign in to their own provider accounts on an [optional developer Host](deploy/enterprise-pilot/developer/README.md). This leaves personal installations unchanged.

## Collaboration

[Propose a reusable skill or ask a team front desk](docs/team-sharing.md). Members choose their subscriptions. A desk answers from approved group publications and sends requests for judgment to its designated owner.

## Administration

- [MCP connector catalogs, individual consent and write approvals](../docs/connectors.md)
- [Declarative administration, compliance evidence and usage value](docs/pod-ctl.md)
- [Members, invitations and Host assignments](member-api.md)
- [Automatic provisioning, retirement and reserved identities](docs/host-lifecycle.md)
- [Host credentials, wake and active work](docs/managed-activity.md)
- [Metered chat, transcription and speech](docs/http-gateway.md)
- [Usage and budgets](docs/usage.md)
- [Live voice proxy](docs/live-proxy.md)
- [Organization API and trust model](../contract/org/SPEC.md)
