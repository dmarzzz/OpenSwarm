# OpenSwarm development recipes. `just -l` lists every recipe.
#
# Each gate recipe runs the same steps, working directory and environment as the
# Smithers target of that name (src/smithers/gate.py), with output streaming and
# no receipt. Builds, the SDK environment and evidence land under .build/,
# .venv-rust-sdk/ and .runs/rust-migration/, never under src/. `just check` runs
# the whole graph without cache and retains receipts; see src/docs/SMITHERS.md.

set shell := ["bash", "-euo", "pipefail", "-c"]

gate := "python3 src/smithers/gate.py"

default:
    @just -l

# the canonical graph, no cache, receipts under .flows/openswarm-evidence/
check:
    npm run check

# render the graph without running it
plan:
    npm run check:plan

# print one gate's working directory, environment and steps
show GATE:
    {{gate}} --show {{GATE}}

# --- legacy Python runtime (repository root) ---

lint:
    {{gate}} --exec lint

test:
    {{gate}} --exec test

# free CooperBench operator contracts; no model calls or container launches
cooperbench-operator:
    {{gate}} --exec cooperbench-operator

demo:
    {{gate}} --exec demo

build:
    {{gate}} --exec build

# --- Rust workspace (src/rust, pinned toolchain, CARGO_TARGET_DIR=.build/target) ---

rust-fmt:
    {{gate}} --exec rust-fmt

rust-clippy:
    {{gate}} --exec rust-clippy

rust-test:
    {{gate}} --exec rust-test

rust-doctest:
    {{gate}} --exec rust-doctest

rust-doc:
    {{gate}} --exec rust-doc

# licenses, bans, sources, and advisories against the pinned advisory-db snapshot under .build/advisory-db
rust-deny:
    {{gate}} --exec rust-deny

typos:
    {{gate}} --exec typos

# --- Python SDK (src/rust/py, environment .venv-rust-sdk) ---

sdk-ruff:
    {{gate}} --exec sdk-ruff

sdk-format:
    {{gate}} --exec sdk-format

sdk-pyright:
    {{gate}} --exec sdk-pyright

sdk-pytest:
    {{gate}} --exec sdk-pytest

# the final parity gate: the SDK suite against the pinned lab reference (OPENSWARM_LAB_HARNESS), no skips
sdk-parity-reference:
    {{gate}} --exec sdk-parity-reference

# --- built artifacts and journeys ---

# release openswarm + swarm and the SDK wheel under .build/rust/<commit>/, digests in build.json
build-rust-sdk:
    {{gate}} --exec build-rust-sdk

# unsandboxed trusted rehearsal: the 3- and 50-agent process journeys of the built binary
integration-process:
    {{gate}} --exec integration-process

# root's installed-SDK smoke on the built artifacts (src/migration/installed_smoke.py)
smoke-installed:
    {{gate}} --exec smoke-installed

# the ignored pinned-client journey against the binary OPENSWARM_PINNED_NANOCODEX names (admission host only)
rust-pinned-client:
    {{gate}} --exec rust-pinned-client

# src/rust is exactly the donor snapshot plus the adaptations in src/docs/imports/claude-local.json
migration-check:
    {{gate}} --exec migration-check

# the documentation against itself and the code (src/docs/check.py, llms.txt)
docs:
    {{gate}} --exec docs

# record adapted or added files under src/rust (after editing them) for migration-check
adopt +PATHS:
    python3 src/migration/check.py adopt {{PATHS}}

# `openswarm bench` of the built binary, once that command lands; arguments pass through
rust-bench *ARGS:
    #!/usr/bin/env bash
    set -euo pipefail
    record=".build/rust/$(git rev-parse HEAD)/build.json"
    [ -f "$record" ] || { echo "no build record at $record: run just build-rust-sdk" >&2; exit 1; }
    bin=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["artifacts"]["openswarm"]["path"])' "$record")
    "$bin" bench {{ARGS}}

# --- the carried viewer (src/viewer/PROVENANCE.md) ---

# import src/viewer from one commit of an openswarm-viewer checkout (read only) and rewrite vendor.json
viewer-sync SOURCE="~/openswarm-viewer" REV="main":
    python3 -I src/viewer/sync.py import --source {{SOURCE}} --rev {{REV}}

# the carried viewer equals vendor.json and the recorded commit's bytes in SOURCE
viewer-check SOURCE="~/openswarm-viewer":
    python3 -I src/viewer/sync.py check --source {{SOURCE}}
