## Summary

<!-- Describe what this PR changes and why. Link any related issues (e.g. Closes #123). -->

## Component(s)

- [ ] Pod Host (`server-rs/`)
- [ ] Pod Desktop (`desktop-rs/`)
- [ ] Pod Relay (`relay/`)
- [ ] Pod Org Server (`org-rs/`)
- [ ] Docs / Packaging / Repo templates

## Verification

<!-- Describe the tests, clippy checks, or manual verification you ran. -->

- [ ] Relevant unit/integration tests pass
- [ ] `cargo clippy --workspace --all-targets -- -D warnings` passes with zero warnings (for touched Rust workspaces)

## Checklist

- [ ] Wire/API changes are additive and, if client-visible, update `HOST_CONTRACT`, `FEATURES`, `docs/protocol.md`, and `docs/compatibility.md`
- [ ] No personal hostnames, local home paths, API keys, or secrets appear in code, tests, fixtures, or docs
- [ ] My contribution complies with [CONTRIBUTING.md](CONTRIBUTING.md), [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md), and [CLA.md](CLA.md)
