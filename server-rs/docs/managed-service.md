# Using a managed Host

A managed member signs in to Organization and opens their assigned Host.
An owner can issue the single-use join code in Members. Store the invitation
link privately. Offboard signs out the member, cancels outstanding invitations,
suspends personal assignments and asks the configured platform to stop them.
Shared Hosts stay up. A former member who returns must sign in again.

## Model selection

Choose a **Tier** when starting or updating a managed session. For example,
an organization might offer Local, Europe and Global. The displayed names
come from policy. The protocol still sends the stable backend and profile ID.
A tier shows an effort control only when its signed profile supports it.
The organization can set a more restrictive profile for detected sensitive
input. The filter handles selected patterns and cannot classify every document.
A tier's name alone cannot establish where inference or storage takes place.

Administrators register the user, assignment and permitted profiles in the
[control plane](../../org-rs/member-api.md). An approved
[personal developer exception](../../org-rs/docs/developer-routing.md)
can allow separate services. Those services may use the member's individual
billing and data processing agreements. Disable or remove the assignment
before reusing any workspace. A cloud callback failure can leave a container
running even though organization access has already been revoked.

## Host and speech configuration

Use a distinct device-to-Host owner credential and an organization-issued
Host credential scoped to the actual member. Store both privately. Pin
`POD_ORG_URL` to the HTTPS organization origin and use the corresponding
`POD_ORG_PUBLIC_KEY` and `POD_ORG_TOKEN`. Set `POD_HOST_MODE=managed` for
[activity reporting and wake](../../org-rs/docs/managed-activity.md).
Supply the same organization origin and organization bearer under
`[gateway]` as described in [Oracle configuration](oracle-live.md).
Keep `allow_raw_models=false` in static settings. Wait for the signed
policy to arrive. A rejected policy credential clears previously cached
permissions. Temporary transport failures do not constitute a new grant.

An eligible chat uses the [organization speech and chat service](../../org-rs/docs/http-gateway.md).
The Host transcribes uploaded audio and sends a normal user turn. When
speech is requested, the answer is synthesized and retained as a playable
clip in that message. A request for local processing or a policy denial
must not silently switch to a personal cloud key. Chat clients can send
the existing `POST /transcribe` and `POST /send` requests, then retrieve
the event from `GET /clips/message`. A subscription claim on a different
personal Host uses [Pod Voice](audio-central.md). Managed enrollment takes
priority over a personal claim. Oracle can use either authorized path.

Use [Usage & Budgets](../../org-rs/docs/usage.md) to check recorded charges.
Hard limits stop new admissions. A call already in progress may cross its
limit before the provider reports usage. Live disconnects at the reported
crossing. Check the provider's actual rates and supported region before
activation, including the [Live model lifecycle](../../org-rs/docs/live-proxy.md).
