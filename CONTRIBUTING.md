# Contributing

Thanks for contributing to Pod. This guide covers the local development and test workflows. For system architecture see [ARCHITECTURE.md](ARCHITECTURE.md), and for the Host wire protocol see [docs/protocol.md](docs/protocol.md).

## Setup

```bash
git clone https://github.com/Maxteabag/pod
cd pod
```

You will need a recent Rust toolchain (`rustup` / `cargo`). Node.js (`npm`) is only needed if you are working on the Cloudflare Worker relay under `relay/`.

## Repository Layout

- `server-rs/` — The Pod Host (`clarp-host`, `clarp-shim`, `clarp-admin` / `pod-admin`) in Rust.
- `desktop-rs/` — The native Rust desktop client (Slint UI + headless `core`, `net`, `engine`, `input`, and `presenter` crates).
- `org-rs/` — Self-hosted organization control plane (`pod-org-host` and `pod-bridge-mcp`).
- `relay/` — Optional Cloudflare Workers relay for remote access without VPN.
- `docs/` — Protocol, compatibility, and architecture documentation.

## Building & Testing

### Pod Host (`server-rs/`)

Run targeted feature tests with the Host test runner:

```bash
server-rs/tools/test-feature stories
```

Build the shim before running the workspace tests. Integration tests launch it from the debug output directory.

```bash
cargo build --locked --manifest-path server-rs/Cargo.toml -p clarp-shim --bin clarp-shim
cargo test --locked --manifest-path server-rs/Cargo.toml --workspace
```

### Pod Desktop (`desktop-rs/`)

Run the fast headless Desktop test suite (tests the toolkit-free `clarp-core`, `clarp-net`, `clarp-engine`, `clarp-input`, and `clarp-presenter` crates without `slint-build` overhead):

```bash
desktop-rs/tools/test-fast
```

To verify the full Slint UI binary and lints:

```bash
cargo check --locked --manifest-path desktop-rs/Cargo.toml -p clarp-slint
cargo clippy --locked --manifest-path desktop-rs/Cargo.toml --workspace --all-targets -- -D warnings
```

If you add or change user-facing strings (`@tr(...)` or `tr!(...)`), include a `// i18n:` translator note above the string and keep the catalogs under `desktop-rs/i18n/` in sync using `desktop-rs/tools/i18n-export` and `desktop-rs/tools/i18n-import`.

For the native sign-in checks on Linux, build the test driver and run it with isolated local fixtures. These checks use a private bus and a test browser that records the authorization address. They never open an external identity provider.

```bash
cargo build --locked --manifest-path desktop-rs/Cargo.toml -p clarp-slint --features e2e
for check in organization organization-sso organization-storage organization-selection; do
  desktop-rs/slint-app/tests/check.sh "$check" "target/checks/$check" || exit 1
done
```

### Pod Org (`org-rs/`) & Relay (`relay/`)

```bash
cargo test --locked --manifest-path org-rs/Cargo.toml --workspace
npm --prefix relay ci
npm --prefix relay test
```

## Making Changes

- **Client contract & compatibility:** The Host and native clients release independently. Keep the wire contract additive, ignore unknown response fields, and gate new capabilities behind `FEATURES` in `server-rs/crates/clarp-host/src/edge.rs`. When adding or changing a client-visible endpoint or capability, update `docs/protocol.md`, bump `HOST_CONTRACT`, and add a row to `docs/compatibility.md`.
- **No personal or machine-specific references:** Never commit personal hostnames, tailnet domains, local home paths, or credentials in code, tests, fixtures, or docs.
- **Security:** See [SECURITY.md](SECURITY.md) for reporting vulnerabilities privately.

## Commits & Pull Requests

Write clear, concrete commit messages explaining what changed and why. Keep pull requests focused on one logical change, include regression tests for bug fixes, and confirm that the relevant tests and clippy checks pass before submitting.

Contributions are accepted under the [CLA](CLA.md); the project is licensed under [PolyForm Shield 1.0.0](LICENSE.md).
