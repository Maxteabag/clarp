# Pod organizations

The organization service manages accounts, rooms, shared agents, policies and Host assignments. The Pod Host runs coding agents. An organization can assign an existing Host to a member. Installing the organization service alone does not create a Host or a workstation.

## Connect as a member

Use the address supplied by your administrator. It can include a port or a deployment path.

- **Working with a managed Host** — Choose **Add Managed Host** on iOS or Desktop, or **Sign in with a managed Host** on Android. Enter the organization domain. Complete sign-in in the browser and return to Pod. Verify the organization and the Host name before starting work.
- **Joining a workspace** — Open Organization and choose **Sign in with SSO** to use shared rooms and agents. Android offers **Add my managed Host** as a separate choice. An organization can offer workspace access without assigning a Host.
- **Using an invitation** — Open the invitation in the app or enter its code in Organization. If the invitation omits the server address, supply the organization domain. Use the account shown in the app to confirm you joined the intended organization.

A personal Host uses a one-time pairing code. See [personal setup](../README.md#quick-start). Keep invitation and pairing links private.

## Start a local organization

Use [the deployment guide](deploy/README.md) to create the bootstrap file, start the service and register the first owner. Run these checks on the server after startup.

```sh
curl -fsS http://127.0.0.1:8787/healthz
curl -fsS http://127.0.0.1:8787/.well-known/pod-org.json
```

Check the organization name and ID on both responses. The discovery response also reports whether SSO and managed mode are enabled. Publish a trusted HTTPS address for clients before enrolling devices.

For multiple users, keep the service data volume and signing keys together. Assign personal work environments deliberately. The [enterprise example](deploy/enterprise-pilot/README.md) describes optional gateway and Host integration. The [Terraform](deploy/terraform/main.tf) and [Bicep](deploy/azure/main.bicep) examples have different scopes and prerequisites.

## Configure browser sign-in

The organization owner configures an OIDC provider. Use the issuer, authorization endpoint, token endpoint, client ID and JWKS address from that provider. Map identity groups to the least privileged suitable roles. An owner account is created during bootstrap.

Register the callback destinations that your identity provider supports for native clients. Mobile uses `pod://org-oidc-callback`. Desktop opens a temporary loopback listener at `http://127.0.0.1:<port>/callback` and selects a free port for each login. Confirm support for a changing loopback port before rollout. Both clients use the authorization code flow with PKCE.

Owners can edit group mappings without resubmitting a stored client secret. Changing the issuer, client ID or token endpoint requires a new secret for a confidential client. Explicitly submitting an empty string or `null` removes it. See the [organization protocol](../contract/org/SPEC.md).

## Account data and retention

Signing out disconnects the current client. **Delete Account** permanently
removes a personal account from the connected organization server. Verify the
organization before confirming. The last active owner must arrange an active
successor first. The service does not transfer ownership automatically.

The [account endpoint](../contract/org/SPEC.md) removes the user, memberships,
device sessions, personal Host assignments, invitations to that address,
authored room messages and agent turns, owned artifacts, and approval requests.
A removed file can have been shared with other people. Embedded copies are
independent. The service retains other members’ work, shared rooms, previously
transferred agents, administrative settings and the append-only audit log.
Earlier audit entries may still identify the account.

Operators should document backup retention and handle copies already
delivered to clients. Deletion does not erase workstations or revoke
independent Host credentials and subscriptions. Coordinate identity-provider
and directory provisioning separately to prevent automatic re-enrollment.
Before offering deletion, test with a disposable member, a second device and
another member. Check that the second session loses access and shared work
is still available to its other authors.

## Build and test

From this directory with a stable Rust toolchain, run the following commands.

```sh
cargo build --locked -p org-server --bin pod-org-host
cargo test --locked --workspace
```

The tests use local fixtures. They do not establish sign-in with a production provider. Before deployment, verify login and logout with a test member, check group access, and verify a separate member receives only their assigned Host. See [security reporting](../SECURITY.md) and the [license](../LICENSE.md).
