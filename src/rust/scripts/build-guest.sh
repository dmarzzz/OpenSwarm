#!/usr/bin/env bash
# Build the guest image for exactly one platform and print `<tag> <manifest digest>`: the digest of the image manifest
# for that platform, which is what a run pins and records (not the config digest, which no runtime resolves).
#   scripts/build-guest.sh <aarch64|x86_64> [tag]      (run `just guest-bins <arch>` first; `just guest` does both)
#   NANOCODEX_ARM64=/path/to/nanocodex scripts/build-guest.sh aarch64   (ship a prebuilt aarch64 nanocodex)
#   NANOCODEX_X86_64=/path/to/nanocodex scripts/build-guest.sh x86_64   (the pinned x86_64 asset from disk, offline)
#   TARGET=world WORLD_PYTHON_ARCHIVE=/path/cpython-3.12.13+20260807-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz \
#     WORLD_SDK_WHEEL=/path/openswarm-0.1.0.dev0-py3-none-any.whl scripts/build-guest.sh x86_64 openswarm-world:dev
#   TARGET selects the Dockerfile target: agent (default) or world (docs/GUEST-IMAGE.md §9). For world, the archive is
#   verified by its pinned sha256 before entering the context (or downloaded by the Dockerfile when unset) and the SDK
#   wheel is taken from WORLD_SDK_WHEEL or built here from py/openswarm with hatchling 1.28.0 at
#   SOURCE_DATE_EPOCH=315532800; its sha256 becomes /etc/openswarm/sdk.sha256 in the image.
# Prints `<tag> <manifest digest> <launches_digest>` (docs/GUEST-IMAGE.md): the third is sha256 over the canonical
# bytes of /etc/openswarm/launches.json, which init emits as its `launches` fact and the recipe pins. The manifest and
# every build input land beside the build as $OUT/launches.json and $OUT/inputs.json (OUT defaults to .runs/guest-image).
# BUILDER=docker explicitly selects Docker; auto prefers Apple's running service. No attestations, no cache
# export; the build context is a scratch directory holding only the Dockerfile and the two static binaries.
set -euo pipefail
builder=${BUILDER:-auto}
case "$builder" in
  auto)
    if command -v container >/dev/null 2>&1 && container system status >/dev/null 2>&1; then
      builder=apple
    else
      builder=docker
    fi ;;
  apple|docker) ;;
  *) echo "build-guest.sh: BUILDER must be auto, apple or docker" >&2; exit 2 ;;
esac
arch=${1:?usage: build-guest.sh <aarch64|x86_64> [tag]}
target=${TARGET:-agent}
case "$target" in agent|world) ;; *) echo "build-guest.sh: TARGET must be agent or world (got $target)" >&2; exit 2 ;; esac
tag=${2:-openswarm-${target/agent/guest}:dev}
case "$arch" in
  aarch64 | arm64) arch=aarch64 platform=linux/arm64 darch=arm64 ;;
  x86_64 | amd64) arch=x86_64 platform=linux/amd64 darch=amd64 ;;
  *) echo "build-guest.sh: unknown arch $arch (aarch64 or x86_64)" >&2; exit 2 ;;
esac
root=$(cd "$(dirname "$0")/.." && pwd)
# The aarch64 nanocodex built from the pinned commit (statically linked); see docs/GUEST.md.
NANOCODEX_ARM64_SHA256=89d67098eb28ab8a4ab6807e213c615179f6d8bd7670ae50c89e9b24d8591a31
# The unpacked x86_64 executable (the release archive hashes to d51260fe…; the Dockerfile pins both).
NANOCODEX_X86_64_SHA256=1edec6ab4f91df0f8497190b71bb58e9b706ef4c70318143084afc7ab7527869
out=${OUT:-$root/../../.runs/guest-image}
bins=${CARGO_TARGET_DIR:-$root/target}/$arch-unknown-linux-musl/release
ctx=$(mktemp -d "${TMPDIR:-/tmp}/openswarm-guest.XXXXXX")
trap 'rm -rf "$ctx"' EXIT
mkdir -p "$ctx/bin/arm64" "$ctx/bin/amd64"
for b in swarm-init swarm; do
  [ -x "$bins/$b" ] || { echo "build-guest.sh: $bins/$b is missing; run just guest-bins $arch" >&2; exit 1; }
  file "$bins/$b" | grep -qE 'statically linked|static-pie linked' || { echo "build-guest.sh: $bins/$b is not static" >&2; exit 1; }
  cp "$bins/$b" "$ctx/bin/$darch/$b"
done
cp "$root/guest/Dockerfile" "$ctx/Dockerfile"
cp "$root/guest/write-manifest.sh" "$ctx/write-manifest.sh"
build_args=(--target "$target")
WORLD_PYTHON_ARCHIVE_SHA256=506191be3ee7bd190a8834dcdc1b3bc70aab50608deccc711935aa007239cabd
sha() { sha256sum "$1" 2>/dev/null | cut -d' ' -f1 || shasum -a 256 "$1" | cut -d' ' -f1; }
sdk_sha=
if [ "$target" = world ]; then
  [ "$arch" = x86_64 ] || { echo "build-guest.sh: the world target is x86_64 only (the pinned interpreter)" >&2; exit 2; }
  mkdir -p "$ctx/world"
  if [ -n "${WORLD_PYTHON_ARCHIVE:-}" ]; then
    [ -f "$WORLD_PYTHON_ARCHIVE" ] || { echo "build-guest.sh: WORLD_PYTHON_ARCHIVE=$WORLD_PYTHON_ARCHIVE is not a file" >&2; exit 1; }
    got=$(sha "$WORLD_PYTHON_ARCHIVE")
    [ "$got" = "$WORLD_PYTHON_ARCHIVE_SHA256" ] || {
      echo "build-guest.sh: $WORLD_PYTHON_ARCHIVE has sha256 $got, not the pinned $WORLD_PYTHON_ARCHIVE_SHA256" >&2; exit 1; }
    cp "$WORLD_PYTHON_ARCHIVE" "$ctx/world/cpython.tar.gz"
    build_args+=(--build-arg WORLD_PYTHON_STAGE=local)
  fi
  if [ -n "${WORLD_SDK_WHEEL:-}" ]; then
    [ -f "$WORLD_SDK_WHEEL" ] || { echo "build-guest.sh: WORLD_SDK_WHEEL=$WORLD_SDK_WHEEL is not a file" >&2; exit 1; }
    cp "$WORLD_SDK_WHEEL" "$ctx/world/"
  else
    # Reproducible wheel from this tree's SDK: hatchling 1.28.0 (the pyproject pin), a fixed SOURCE_DATE_EPOCH, no
    # build isolation so the backend is exactly the one installed here.
    python3 -c 'import sys; from importlib.metadata import version; v = version("hatchling"); sys.exit(0 if v == "1.28.0" else f"hatchling {v}, need 1.28.0")' || {
      echo "build-guest.sh: install hatchling==1.28.0 in python3, or pass WORLD_SDK_WHEEL" >&2; exit 1; }
    SOURCE_DATE_EPOCH=315532800 python3 -m pip wheel --no-deps --no-build-isolation --no-cache-dir -w "$ctx/world" "$root/py/openswarm" >&2
  fi
  whl=$(ls "$ctx"/world/openswarm-*.whl)
  [ "$(printf '%s\n' "$whl" | wc -l)" = 1 ] || { echo "build-guest.sh: expected exactly one SDK wheel in the context" >&2; exit 1; }
  sdk_sha=$(sha "$whl")
  build_args+=(--build-arg "WORLD_SDK_SHA256=$sdk_sha")
fi
if [ -n "${NANOCODEX_ARM64:-}" ]; then
  [ "$arch" = aarch64 ] || { echo "build-guest.sh: NANOCODEX_ARM64 is for aarch64 only" >&2; exit 2; }
  [ -f "$NANOCODEX_ARM64" ] || { echo "build-guest.sh: NANOCODEX_ARM64=$NANOCODEX_ARM64 is not a file" >&2; exit 1; }
  # Pinned like the x86_64 asset: only the arm64 build we checked (`run --help` has every flag the runner passes).
  got=$(shasum -a 256 "$NANOCODEX_ARM64" | cut -d' ' -f1)
  [ "$got" = "$NANOCODEX_ARM64_SHA256" ] || {
    echo "build-guest.sh: $NANOCODEX_ARM64 has sha256 $got, not the pinned $NANOCODEX_ARM64_SHA256" >&2; exit 1; }
  cp "$NANOCODEX_ARM64" "$ctx/bin/arm64/nanocodex"
  build_args+=(--build-arg NANOCODEX_ARM64=nanocodex)
fi
if [ -n "${NANOCODEX_X86_64:-}" ]; then
  [ "$arch" = x86_64 ] || { echo "build-guest.sh: NANOCODEX_X86_64 is for x86_64 only" >&2; exit 2; }
  [ -f "$NANOCODEX_X86_64" ] || { echo "build-guest.sh: NANOCODEX_X86_64=$NANOCODEX_X86_64 is not a file" >&2; exit 1; }
  got=$(sha256sum "$NANOCODEX_X86_64" 2>/dev/null | cut -d' ' -f1 || shasum -a 256 "$NANOCODEX_X86_64" | cut -d' ' -f1)
  [ "$got" = "$NANOCODEX_X86_64_SHA256" ] || {
    echo "build-guest.sh: $NANOCODEX_X86_64 has sha256 $got, not the pinned $NANOCODEX_X86_64_SHA256" >&2; exit 1; }
  cp "$NANOCODEX_X86_64" "$ctx/bin/amd64/nanocodex"
  build_args+=(--build-arg NANOCODEX_X86_64=nanocodex --build-arg NANOCODEX_AMD64_STAGE=local)
fi
[ -n "${CA_BUNDLE_SHA256:-}" ] && build_args+=(--build-arg "CA_BUNDLE_SHA256=$CA_BUNDLE_SHA256")
[ -n "${DEBIAN_SNAPSHOT:-}" ] && build_args+=(--build-arg "DEBIAN_SNAPSHOT=$DEBIAN_SNAPSHOT")
export BUILDX_NO_DEFAULT_ATTESTATIONS=1
# BUILD_NETWORK (e.g. host) gives ONLY the trusted apt stage a network when the builder's default bridge is off
# (root's private builder runs --bridge=none). It affects the build host, never the guest: the guest ships with no
# NIC (ADR 0002, the `no-iface` probes), whatever the build used to fetch the pinned, sha256-checked packages.
net_args=()
[ -n "${BUILD_NETWORK:-}" ] && net_args=(--network "$BUILD_NETWORK")
if [ "$builder" = apple ]; then
  container build --progress plain --platform "$platform" ${net_args[@]+"${net_args[@]}"} ${build_args[@]+"${build_args[@]}"} --tag "$tag" --file "$ctx/Dockerfile" "$ctx" >&2
  # The variant for our platform is the image manifest; `configuration.descriptor` may be an index over it.
  digest=$(container image inspect "$tag" | python3 -c '
import json, sys
d = json.load(sys.stdin)
d = d[0] if isinstance(d, list) else d
want = sys.argv[1].split("/")[1]
ms = [v["digest"] for v in d["variants"] if v["platform"]["os"] == "linux" and v["platform"]["architecture"] == want]
if len(ms) != 1:
    sys.exit(f"build-guest.sh: expected one linux/{want} manifest, found {len(ms)}")
print(ms[0])' "$platform")
else
  docker buildx build --platform "$platform" --provenance=false --sbom=false ${net_args[@]+"${net_args[@]}"} ${build_args[@]+"${build_args[@]}"} \
    --metadata-file "$ctx/metadata.json" --load --tag "$tag" "$ctx" >&2
  digest=$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["containerimage.digest"])' "$ctx/metadata.json")
fi
case "$digest" in sha256:????????????????????????????????????????????????????????????????) ;; *)
  echo "build-guest.sh: no manifest digest (got ${digest:-nothing})" >&2; exit 1 ;; esac

# The launch manifest out of the image, its canonical digest, and every input the build took (docs/GUEST-IMAGE.md §3-4).
mkdir -p "$out"
if [ "$builder" = apple ]; then
  container run --rm --entrypoint /bin/cat "$tag" /etc/openswarm/launches.json > "$out/launches.json"
  ca_sha=$(container run --rm --entrypoint /bin/cat "$tag" /etc/openswarm/ca-certificates.sha256)
else
  docker run --rm --network none --entrypoint /bin/cat "$tag" /etc/openswarm/launches.json > "$out/launches.json"
  ca_sha=$(docker run --rm --network none --entrypoint /bin/cat "$tag" /etc/openswarm/ca-certificates.sha256)
fi
nano_sha=$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["rows"].get("nanocodex", {}).get("sha256", ""))' "$out/launches.json")
launches=$(python3 -c 'import hashlib, json, sys
d = json.load(open(sys.argv[1]))
print(hashlib.sha256(json.dumps(d, sort_keys=True, separators=(",", ":")).encode()).hexdigest())' "$out/launches.json")
python3 - "$out/inputs.json" "$tag" "$digest" "$launches" "$(sha "$ctx/Dockerfile")" "$(sha "$bins/swarm-init")" \
  "$(sha "$bins/swarm")" "$ca_sha" "${DEBIAN_SNAPSHOT:-20251001T000000Z}" "$platform" "$nano_sha" "$target" "$sdk_sha" \
  "$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["rows"].get("world-host", {}).get("sha256", ""))' "$out/launches.json")" <<'PY'
import json, sys
k = ["tag", "image_manifest_digest", "launches_digest", "dockerfile_sha256", "swarm_init_sha256", "swarm_sha256",
     "ca_bundle_sha256", "debian_snapshot", "platform", "nanocodex_sha256", "target", "sdk_wheel_sha256",
     "world_host_sha256"]
json.dump(dict(zip(k, sys.argv[2:])) | {"base": "debian:trixie-slim@sha256:a29215f6a35e51e22adffa17f89e9d2ef06214e64a2bad10d765c46aea49f11f"},
          open(sys.argv[1], "w"), indent=1, sort_keys=True)
PY
echo "$tag $digest $launches"
