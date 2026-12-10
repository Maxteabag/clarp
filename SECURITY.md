# Security Policy

Pod runs AI coding agents on your own machines and bridges them to native desktop and mobile clients. Because the Pod Host can execute local commands and read project workspaces on behalf of your paired devices, we treat security reports as a top priority.

## Supported Versions

Security fixes are released on the latest `main` branch and current pre-release / release builds:

| Component | Supported |
| --- | --- |
| Pod Host (`server-rs/`) | Latest release & `main` |
| Pod Desktop (`desktop-rs/`) | Latest release & `main` |
| Pod Org Server (`org-rs/`) | Latest release & `main` |
| Pod Relay (`relay/`) | Latest release & `main` |

Older snapshots are not backported. Please upgrade to the latest release before reporting an issue if possible.

## Reporting a Vulnerability

**Please do not report security vulnerabilities in public GitHub issues, pull requests, or discussions.**

Report vulnerabilities privately through **GitHub Security Advisories**:

- **Private Vulnerability Reporting:** <https://github.com/Maxteabag/pod/security/advisories/new>

When submitting a report, please include:

- The affected component(s) and commit SHA or release version.
- A clear description of the vulnerability and its potential impact.
- Step-by-step reproduction instructions or a minimal proof of concept.
- Any suggested mitigations, if known.

### What to Expect

- **Acknowledgement:** Within 3 business days.
- **Triage & Assessment:** Within 7 business days, including severity classification and expected remediation timeline.
- **Coordinated Disclosure:** We will work with you to validate a fix and coordinate public disclosure once patched builds are available.

## Scope & Trust Boundaries

### In Scope

- Authentication, pairing, bearer/HMAC token verification, and rate-limiting bypasses across the Host, Desktop, Org Server, and Relay.
- Path traversal, command injection, or privilege escalation across Host routes, Desktop artifact/file openers, settings import, and MCP gateways.
- Sandbox escapes, XSS, CSP bypasses, or unauthorized native-bridge execution in HTML dashboards, HTML forms, and embedded WebViews.
- Cross-tenant / RBAC / SCIM / OIDC authorization bypasses in `org-rs/`.
- Credential storage exposures (file permissions, plaintext secret persistence, cross-origin token leakage).
- Denial-of-service vulnerabilities in network parsers (e.g., unbounded SSE/HTTP buffers).

### Out of Scope

- Arbitrary command execution performed intentionally by an authenticated owner's own local AI coding agent within its configured permissions.
- Vulnerabilities requiring physical access to an already-unlocked workstation with full OS user privileges.
- Issues in third-party AI CLI binaries themselves (please report those directly to their respective vendors).
