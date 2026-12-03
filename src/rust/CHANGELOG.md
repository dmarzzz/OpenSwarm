# Changelog

> Imported donor document (openswarm-prototype @ 146fd68fe3ccb7b07bfd5cb4513556a89a314616). Claims of
> isolation, security or release status are not authoritative for canonical OpenSwarm until the corresponding
> gate in [src/docs/RUST_MIGRATION.md](../docs/RUST_MIGRATION.md) passes.
> Security and reporting policy for canonical OpenSwarm is the root [SECURITY.md](../../SECURITY.md); the front
> door is the [root README](../../README.md).

All notable changes to OpenSwarm. Versions follow [Semantic Versioning](https://semver.org/); a release's section
here becomes its GitHub release notes (`scripts/release-check.py` extracts it).

## Unreleased

## 0.1.0-rc.1 — first release candidate

Private preview. Unaudited. Not yet tagged: this section fills in as the v0.1 milestones land
(`docs/ROADMAP.md`), and each bullet below is a target until its evidence is recorded.

- One host binary, `openswarm`, with every host process as a subcommand: orchestrator, edge, gateway, world server.
- A pure, deterministic Rust engine; every run writes an input log that `openswarm replay` re-executes byte for byte.
- Sandbox providers: `apple` (macOS 26 VMs) and `firecracker` (Linux, jailer, vsock only). `docker` and `process` run
  only when the spec names them with a reason.
- Built-in worlds `market`, `commons` and `echo`, and a Python SDK for writing more.
- A model gateway that holds the provider key, enforces per-agent budgets, and ships a mock model for runs with no spend.
- Release engineering: macOS arm64 and Linux x86_64/aarch64 (musl) binaries with SHA-256 files, SPDX SBOMs and
  build-provenance attestations; a multi-arch guest image; a checksum-verifying installer.
