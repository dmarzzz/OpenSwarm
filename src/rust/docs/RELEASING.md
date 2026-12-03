# Releasing

> Imported donor document (openswarm-prototype @ 146fd68fe3ccb7b07bfd5cb4513556a89a314616). Claims of
> isolation, security or release status are not authoritative for canonical OpenSwarm until the corresponding
> gate in [src/docs/RUST_MIGRATION.md](../../docs/RUST_MIGRATION.md) passes.

`.github/workflows/release.yml` builds, attests and publishes. A tag is the only way to publish; a manual run is a
rehearsal that publishes nothing.

| Job | Does | Permissions |
|---|---|---|
| `verify` | `just check` on the tagged commit | `contents: read` |
| `set-version` | `scripts/release-check.py`: tag == Cargo workspace version == Python version, tag is an ancestor of `origin/main`, `CHANGELOG.md` has a non-empty section; writes `release-notes.md` | `contents: read` |
| `build` | `aarch64-apple-darwin` on `macos-14`; `x86_64`/`aarch64-unknown-linux-musl` with cargo-zigbuild (plus guest `swarm-init` and `swarm`); `.sha256` per binary; SPDX SBOM; provenance and SBOM attestations | `id-token`, `attestations: write` |
| `guest-image` | `guest/Dockerfile` for `linux/amd64` + `linux/arm64`; on a tag, pushes `ghcr.io/dmarzzz/openswarm-guest:<version>` and attests it | `packages`, `id-token`, `attestations: write` |
| `publish` | tags only: re-checks every `.sha256`, creates the GitHub release with the notes as body; a version containing `-` is a prerelease | `contents: write` (the only job with it) |

## 1. Rehearse

From the branch you intend to release:

```sh
python3 scripts/release-check.py --dry-run v0.1.0-rc.1    # versions + the notes that will be published
sh scripts/install-selftest.sh                            # the installer, offline
actionlint
gh workflow run release.yml --ref <branch>                # builds and attests; version dev-<sha>; no release
gh run watch
```

A rehearsal produces the same assets as workflow artifacts (named `openswarm-dev-<sha>-<target>`) and real
attestations for them, builds the guest image without pushing it, and creates no release.

**Attestations.** GitHub issues artifact attestations for public repositories (and for private ones only on GitHub
Enterprise Cloud). Confirm with a rehearsal before the first tag. Do not delete the attestation steps to get a green
run.

## 2. Cut

1. Set the version in three places: `Cargo.toml` `[workspace.package] version` (`0.1.0-rc.1`),
   `py/openswarm/pyproject.toml` and `py/openswarm/src/openswarm/__init__.py` (PEP 440: `0.1.0rc1`). Run
   `cargo check` so `Cargo.lock` follows, and `uv lock`.
2. Move the `## Unreleased` entries in `CHANGELOG.md` under `## <version> — <title>`.
3. Merge to `main`. `python3 scripts/release-check.py --dry-run v<version>` passes.
4. Tag the merged commit on `main` and push the tag:

   ```sh
   git switch main && git pull --ff-only
   git tag -s v0.1.0-rc.1 -m "v0.1.0-rc.1"
   git push origin v0.1.0-rc.1
   ```

A tag that is not on `main`, or that disagrees with any version or lacks a changelog section, stops at `set-version`
before anything is built.

## 3. Verify

```sh
v=0.1.0-rc.1
mkdir -p /tmp/os-verify && cd /tmp/os-verify
gh release download "v$v" --repo dmarzzz/OpenSwarm
for f in *.sha256; do shasum -a 256 -c "$f"; done
# --repo alone would accept a rehearsal's attestations; pin the release workflow and the tag.
id="--repo dmarzzz/OpenSwarm --signer-workflow dmarzzz/OpenSwarm/.github/workflows/release.yml"
id="$id --source-ref refs/tags/v$v --deny-self-hosted-runners"
for f in $(ls | grep -v -e '\.sha256$' -e '\.spdx\.json$' -e '\.txt$'); do
  gh attestation verify "$f" $id                                             # provenance
  gh attestation verify "$f" $id --predicate-type https://spdx.dev/Document/v2.3   # SBOM
done
gh attestation verify "oci://ghcr.io/dmarzzz/openswarm-guest:$v" $id
OPENSWARM_VERSION="v$v" GITHUB_TOKEN="$(gh auth token)" OPENSWARM_INSTALL_DIR=/tmp/os-verify/bin sh <installer>
/tmp/os-verify/bin/openswarm --version
cd / && rm -rf /tmp/os-verify
```

Then run the README quickstart on a clean machine.

## Credentials

| Credential | Where | Used by | Scope |
|---|---|---|---|
| `GITHUB_TOKEN` (automatic) | Actions | `publish` | `contents: write`, this run only |
| `GITHUB_TOKEN` (automatic) | Actions | `guest-image` | `packages: write` to `ghcr.io/dmarzzz/openswarm-guest` |
| OIDC token (automatic) | Actions | `build`, `guest-image` | `id-token: write`: a short-lived Sigstore certificate for attestations; no stored key |
| Tag signing key | maintainer's machine | `git tag -s` | never in CI |
| Apple Developer ID | not used yet | macOS signing and notarization | planned; until then, verify with checksums and attestations |

No long-lived secret is stored in the repository's Actions settings.
