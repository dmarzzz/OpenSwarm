> **Legacy.** This page describes the retired Python runtime under `src/openswarm/`, kept as the
> compatibility reference and the record of what the Rust runtime had to match. Its commands and paths are
> not the current product's. The current equivalent: [`RELEASING.md`](../../rust/docs/RELEASING.md) in the Rust workspace and product roadmap S7.

# Preparing a release candidate

OpenSwarm has no released candidate yet. A development build is not a release
candidate until all acceptance gates in ROADMAP.md are proven. Keep repository
visibility private and package publication disabled until the owner changes that
decision.

The release standard follows the documentation and evidence practices reviewed in
[shade-tree-node](https://github.com/dmarzzz/shade-tree-node). Its application
code and architecture are unrelated to OpenSwarm.

## Candidate evidence

A candidate records the exact source revision, locked dependencies, toolchain,
supported platforms, limitations and command results. The evidence includes:

1. A fresh Smithers graph, without cache reuse, on the candidate revision.
2. CI results on Linux and macOS, on the oldest supported Python and current
   supported Python. The installed wheel must work outside the source checkout.
3. Exact world parity and complete replay for concurrent runs, including missing,
   corrupt and forged evidence tests.
4. Official-client protocol journeys for every compatibility claim.
5. Actual jailed guest boot, confinement probes as the agent uid, network denials,
   credential checks, resource exhaustion, snapshot/fork and teardown read-back.
6. A few real agents and the fifty-agent market workload, with all attempted model
   calls reconciled and model cost bounded.
7. Independent security review and the closed findings, plus explicit residual
   limitations. An untouched checklist is not evidence.

## Packaging and publication

Build wheel and sdist from the candidate revision. Verify the version agrees in
package metadata, CLI output, changelog and tag. Test both the wheel and a rebuilt
sdist in clean environments. Inspect package contents for secrets and unintended
research files. Generate SHA-256 checksums, a dependency SBOM, provenance and
third-party notices. File the report through the project's artifact workflow.

The future release workflow must rebuild the tag independently, require all jobs
before publication, grant write permissions only to publication, verify that the
tag has not moved, and mark `rc` versions as prereleases rather than Latest.
No publication workflow is enabled while runtime/security gates remain open.

The [control reconciliation](../SECURITY_GATES.md) maps all P1–P14 and S1–S18
requirements to code, observed receipts and explicit gaps. Its demonstrated
fixtures do not waive partial or blocked rows. In particular, nested-host
mitigation observations, KVM timer work outside VM cgroups, a successful
fifty-guest workload, full distributed lifecycle and exact-candidate CI remain
separate acceptance gates. A failed workload with successful cleanup is still
a failed workload.

## Evidence retention

Raw rehearsal and protocol recordings live in `.runs/`. Smithers receipts live in
`.flows/openswarm-evidence/`. Those working directories are ignored. Keep evidence
for a candidate in a governed artifact with source revision and input hashes;
attach that artifact to the private GitHub prerelease. Record the dedicated test
host's provider ID and its confirmed teardown, not only the CLI's intention to
destroy it.
