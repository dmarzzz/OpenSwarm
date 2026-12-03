# Reth guidance and configuration attribution

OpenSwarm adapts selected coding guidance and formatter/lint conventions from
[Reth](https://github.com/paradigmxyz/reth), pinned to commit
[`44958846936ed9ff4748ecfc1ac6d68af9e88af4`](https://github.com/paradigmxyz/reth/commit/44958846936ed9ff4748ecfc1ac6d68af9e88af4).
The source was inspected on October 13, 2026. Reth's workspace declares
`MIT OR Apache-2.0`; these adapted portions are used under its MIT option.
[LICENSE-MIT](LICENSE-MIT) preserves the source copyright and permission notice.

| Upstream source at the pinned commit | OpenSwarm adaptation |
| --- | --- |
| [AGENTS.md](https://github.com/paradigmxyz/reth/blob/44958846936ed9ff4748ecfc1ac6d68af9e88af4/AGENTS.md) | Canonical `AGENTS.md`, `src/rust/AGENTS.md` and `src/docs/RUST_STANDARDS.md`: structure, Rust style and behavioral-test guidance. |
| [rustfmt.toml](https://github.com/paradigmxyz/reth/blob/44958846936ed9ff4748ecfc1ac6d68af9e88af4/rustfmt.toml) | `src/rust/rustfmt.toml`: formatter options, with an explicit 100-column limit, attribution and a separate dated toolchain pin. |
| [Cargo.toml](https://github.com/paradigmxyz/reth/blob/44958846936ed9ff4748ecfc1ac6d68af9e88af4/Cargo.toml#L162) | Selected lint conventions and the staged lint guidance; OpenSwarm retains its stronger unsafe-code policy. |
| [CONTRIBUTING.md](https://github.com/paradigmxyz/reth/blob/44958846936ed9ff4748ecfc1ac6d68af9e88af4/CONTRIBUTING.md), [repository layout](https://github.com/paradigmxyz/reth/blob/44958846936ed9ff4748ecfc1ac6d68af9e88af4/docs/repo/layout.md), [E2E guide](https://github.com/paradigmxyz/reth/blob/44958846936ed9ff4748ecfc1ac6d68af9e88af4/crates/e2e-test-utils/README.md) | Reference for focused reviews, component interfaces and shared test helpers. No Reth implementation or test harness is copied. |
| [lint CI](https://github.com/paradigmxyz/reth/blob/44958846936ed9ff4748ecfc1ac6d68af9e88af4/.github/workflows/lint.yml), [unit CI](https://github.com/paradigmxyz/reth/blob/44958846936ed9ff4748ecfc1ac6d68af9e88af4/.github/workflows/unit.yml), [reproducible builds](https://github.com/paradigmxyz/reth/blob/44958846936ed9ff4748ecfc1ac6d68af9e88af4/.github/workflows/reproducible-build.yml) | Reference for documentation/doctest and independent-build requirements. No upstream workflow is activated. |

Adaptations replace Ethereum paths, services, commands and contribution policies
with OpenSwarm's. They omit Reth's public publishing process, organization
credentials, automatic test retries, advisory exceptions and chain-specific
feature matrix. Reth's `CLAUDE.md` symlink is not copied. No Reth runtime crate or
vendored dependency is introduced by this standards slice.

Reth's MIT grant applies to these upstream-derived portions; the rest of OpenSwarm is
MIT-licensed by its author (see `LICENSE`). This import does not assert equivalent security or maturity. Any later code import needs
its own file-level provenance and license review.
