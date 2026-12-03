#!/usr/bin/env bash
# Build one native kit from one committed source archive on a disposable x86_64 Ubuntu 24.04 host.
#
#   bash build_kit.sh check                      first-stage host check; prints JSON, changes nothing
#   bash build_kit.sh build <commit> <bundle sha>  all stages; reruns skip every stamped stage
#
# A kit carries no world: one kit runs any world, whose drive is built per run on the controller
# (`openswarm world drive`, src/docs/WORLD_DRIVES.md).
#
# Run as root over SSH by `openswarm-host build-kit`, which uploads this script, the helper
# render_registration.py and $B/source.bundle (a git bundle containing <commit>) first. Everything lives under
# /opt/openswarm-build/<commit>/ ($B). Each stage writes $B/stamps/<stage> only after it succeeds,
# so a failed or interrupted build resumes at the failed stage. Compilation runs as the
# unprivileged `openswarm-build` user; root only installs packages and Nix and runs `nix build`.
#
# The guest drives come from the Nix flake in src/rust/nix (docs/GUEST_IMAGES_NIX.md): every
# image input is locked in flake.lock or pinned by hash, the build is sandboxed without network,
# and two clean builds give the same ext4 bytes. No Docker is installed. IMAGE_BUILDER=docker
# selects the old Dockerfile path (build-guest.sh + build-rootfs.sh) as a one-release fallback.
#
# Pins: Rust 1.94.1 via checksum-pinned rustup-init 1.28.2 (host binaries); nix-installer 3.23.2
# by sha256; Firecracker/jailer 1.17.0 and vmlinux 6.1.188 by sha256 (from the 2026-10-13
# campaign's reviewed playbooks); the Nanocodex release asset by the executable's sha256. Ubuntu
# packages come from the signed archive at their current versions (recorded, not pinned); they no
# longer enter the guest images.
set -euo pipefail
umask 022

ROOT=/opt/openswarm-build
RUSTUP_SHA256=20a06e644b0d9bd2fbdbfd52d42540bdde820ea7df86e92e533c073da0cdd43c
FIRECRACKER_SHA256=06094a1108ae9e82aa4c23a775aa92758f53f1175d422270d9d6162cb9ade558
VMLINUX_SHA256=6e105082d617064296680262ddf53844f292da803165e74e1a4f051940de48ef
NANOCODEX_EXE_SHA256=1edec6ab4f91df0f8497190b71bb58e9b706ef4c70318143084afc7ab7527869
FIRECRACKER_URL=https://github.com/firecracker-microvm/firecracker/releases/download/v1.17.0/firecracker-v1.17.0-x86_64.tgz
VMLINUX_URL=https://s3.amazonaws.com/spec.ccfc.min/firecracker-ci/20261008-40f3a4819490-0/x86_64/vmlinux-6.1.188
NANOCODEX_URL=https://github.com/gakonst/nanocodex/releases/download/nightly-30b36413d7734c2b5946a8829a7c472d042807ee/nanocodex-x86_64-unknown-linux-gnu.gz
NIX_INSTALLER_URL=https://github.com/DeterminateSystems/nix-installer/releases/download/v3.23.2/nix-installer-x86_64-linux
NIX_INSTALLER_SHA256=d3c174b95b948ab1744a9a3507599d030bf31a39033305e8769b51c3134daeff
NIX=/nix/var/nix/profiles/default/bin/nix
# CooperBench task kit: the task layer is a Dockerfile, so this branch builds images with Docker.
IMAGE_BUILDER=${IMAGE_BUILDER:-docker}
JOBS=${JOBS:-8}

die() { echo "build_kit: $*" >&2; exit 1; }
sha() { sha256sum "$1" | cut -d' ' -f1; }

check() {
    local arch os disk mem kvm failed=()
    arch=$(uname -m)
    os=$(. /etc/os-release && echo "${ID:-}-${VERSION_ID:-}")
    disk=$(df -B1 --output=avail /opt 2>/dev/null | tail -1 | tr -d ' ')
    mem=$(awk '/MemTotal/ {print $2 * 1024}' /proc/meminfo)
    [ "$(id -u)" = 0 ] || failed+=(root)
    [ "$arch" = x86_64 ] || failed+=(x86_64)
    [ "$os" = ubuntu-24.04 ] || failed+=(ubuntu-24.04)
    [ "${disk:-0}" -ge 64424509440 ] || failed+=(disk-60GiB)
    [ "${mem:-0}" -ge 15032385536 ] || failed+=(memory-14GiB)
    kvm=false; [ -c /dev/kvm ] && kvm=true
    printf '{"schema":"openswarm.host.build-check.v1","ok":%s,"failed":[%s],"arch":"%s","os":"%s","disk_free":%s,"memory":%s,"kvm_device":%s}\n' \
        "$([ ${#failed[@]} = 0 ] && echo true || echo false)" \
        "$(printf '"%s",' "${failed[@]+"${failed[@]}"}" | sed 's/,$//')" "$arch" "$os" "${disk:-0}" "${mem:-0}" "$kvm"
    [ ${#failed[@]} = 0 ]
}

stage() {  # stage NAME FUNCTION: run once, stamp on success
    local name=$1; shift
    if [ -e "$B/stamps/$name" ]; then echo "build_kit: $name already done" >&2; return; fi
    echo "build_kit: stage $name" >&2
    "$@"
    date -u +%Y-%m-%dT%H:%M:%SZ > "$B/stamps/$name"
}

as_builder() { runuser -u openswarm-build -- env HOME="$B/home" RUSTUP_HOME="$ROOT/rustup" \
    CARGO_HOME="$ROOT/cargo" CARGO_TARGET_DIR="$B/target" PATH="$ROOT/cargo/bin:/usr/bin:/bin" "$@"; }

# A fresh droplet may still run cloud-init's own apt, and DigitalOcean's mirror is sometimes mid-sync (a hash-sum
# mismatch on update, 2026-10-14): wait for cloud-init, take the lock with a timeout, retry the update, and fall back
# to the signed archive.ubuntu.com once if the mirror keeps failing. Package versions stay recorded, not pinned.
apt_ready() {
    if command -v cloud-init >/dev/null; then cloud-init status --wait >/dev/null || true; fi
    local try
    for try in 1 2 3; do
        apt-get -o DPkg::Lock::Timeout=600 update -q && return 0
        if [ "$try" = 2 ] && grep -qs mirrors.digitalocean.com /etc/apt/sources.list.d/ubuntu.sources; then
            sed -i 's#http://mirrors.digitalocean.com/ubuntu/#http://archive.ubuntu.com/ubuntu/#' \
                /etc/apt/sources.list.d/ubuntu.sources
        fi
        sleep 10
    done
    die "apt-get update failed three times"
}

toolchain() {
    export DEBIAN_FRONTEND=noninteractive
    apt_ready
    apt-get -o DPkg::Lock::Timeout=600 install -y -q build-essential musl-tools pkg-config cmake git curl ca-certificates file \
        iproute2 xz-utils
    if [ "$IMAGE_BUILDER" = docker ]; then
        apt-get -o DPkg::Lock::Timeout=600 install -y -q docker.io docker-buildx e2fsprogs python3-venv
    elif [ ! -x "$NIX" ]; then
        curl -fsSL -o "$ROOT/nix-installer" "$NIX_INSTALLER_URL"
        [ "$(sha "$ROOT/nix-installer")" = "$NIX_INSTALLER_SHA256" ] || die "nix-installer hash mismatch"
        chmod 0555 "$ROOT/nix-installer"
        "$ROOT/nix-installer" install linux --no-confirm
    fi
    id openswarm-build >/dev/null 2>&1 || useradd -r -M -d /nonexistent -s /usr/sbin/nologin openswarm-build
    install -d -o openswarm-build -g openswarm-build "$ROOT/rustup" "$ROOT/cargo"
    curl -fsSL -o "$ROOT/rustup-init" https://static.rust-lang.org/rustup/archive/1.28.2/x86_64-unknown-linux-gnu/rustup-init
    [ "$(sha "$ROOT/rustup-init")" = "$RUSTUP_SHA256" ] || die "rustup-init hash mismatch"
    chmod 0555 "$ROOT/rustup-init"
    runuser -u openswarm-build -- env RUSTUP_HOME="$ROOT/rustup" CARGO_HOME="$ROOT/cargo" \
        "$ROOT/rustup-init" -y --no-modify-path --profile minimal --default-toolchain 1.94.1 \
        --target x86_64-unknown-linux-musl
    if [ "$IMAGE_BUILDER" = docker ]; then
        python3 -m venv "$ROOT/venv"
        "$ROOT/venv/bin/pip" install -q hatchling==1.28.0 pip
    fi
}

source_tree() {
    # A clone (not an archive) so build.rs embeds the real commit as OPENSWARM_COMMIT.
    [ "$(sha "$B/source.bundle")" = "$BUNDLE_SHA" ] || die "source bundle hash differs from the uploaded one"
    rm -rf "$B/src"
    # $B is root's; the builder clones into a directory it owns (git clones into an empty one).
    install -d -o openswarm-build -g openswarm-build "$B/src" "$B/target" "$B/home"
    chmod 0644 "$B/source.bundle"
    runuser -u openswarm-build -- git clone -q --no-checkout "$B/source.bundle" "$B/src"
    runuser -u openswarm-build -- git -C "$B/src" -c advice.detachedHead=false checkout -q --detach "$COMMIT"
    # As the builder: root's git refuses a repository another user owns ("dubious ownership").
    [ "$(runuser -u openswarm-build -- git -C "$B/src" rev-parse HEAD)" = "$COMMIT" ] || die "checked-out commit differs"
}

host_bins() {
    # OPENSWARM_NO_SOURCE_BUNDLE: the kit's `openswarm` embeds no git bundle of its source (build.rs): a run host
    # never reads one, and its bytes followed git's packing of the uploaded bundle (a bake and a run host built
    # 5af8ab8 into different kit digests, 2026-10-17)
    (cd "$B/src/src/rust" && as_builder env OPENSWARM_NO_SOURCE_BUNDLE=1 cargo build --release --locked -j "$JOBS" \
        -p openswarm -p openswarm-witness -p openswarm-lifecycle)
}

guest_bins() {
    # The Nix flake builds swarm-init and swarm itself (crane, static musl); only the Dockerfile path copies these.
    [ "$IMAGE_BUILDER" = docker ] || return 0
    (cd "$B/src/src/rust" && as_builder cargo build --release --locked -j "$JOBS" \
        --target x86_64-unknown-linux-musl -p swarm-init -p swarm)
}

downloads() {
    local d=$B/downloads
    install -d "$d"
    curl -fsSL -o "$d/firecracker.tgz" "$FIRECRACKER_URL"
    [ "$(sha "$d/firecracker.tgz")" = "$FIRECRACKER_SHA256" ] || die "firecracker archive hash mismatch"
    tar -C "$d" -xzf "$d/firecracker.tgz"
    curl -fsSL -o "$d/vmlinux" "$VMLINUX_URL"
    [ "$(sha "$d/vmlinux")" = "$VMLINUX_SHA256" ] || die "vmlinux hash mismatch"
    curl -fsSL "$NANOCODEX_URL" | gunzip -c > "$d/nanocodex"
    [ "$(sha "$d/nanocodex")" = "$NANOCODEX_EXE_SHA256" ] || die "nanocodex hash mismatch"
    chmod 0555 "$d/nanocodex"
}

images() {
    if [ "$IMAGE_BUILDER" = docker ]; then images_docker; else images_nix; fi
}

images_nix() {
    # The flake at the exact commit (flake.lock is part of it). Outputs: <name>.ext4, .sha256,
    # launches.json and inputs.json per image; the rootfs-*.out lines keep build-rootfs.sh's shape.
    local flake="git+file://$B/src?dir=src/rust/nix&rev=$COMMIT" role name out
    # nix runs as root and reads the builder-owned clone through libgit2, which applies git's owner check.
    git config --global --get-all safe.directory 2>/dev/null | grep -qxF "$B/src" ||
        git config --global --add safe.directory "$B/src"
    for role in agent world; do
        name=$([ "$role" = agent ] && echo guest-x86_64 || echo world-x86_64)
        out=$B/nix-$role
        "$NIX" --extra-experimental-features 'nix-command flakes' build --print-build-logs --option sandbox true \
            --out-link "$out" "$flake#$name" >&2
        rm -rf "$B/image-$role" && install -d "$B/image-$role"
        cp "$out/inputs.json" "$out/launches.json" "$B/image-$role/"
        echo "nix:$(readlink -f "$out") $out/$name.ext4 $(cat "$out/$name.ext4.sha256")" > "$B/rootfs-$role.out"
        [ "$(sha "$out/$name.ext4")" = "$(cat "$out/$name.ext4.sha256")" ] || die "$name drive hash differs"
    done
}

images_docker() {
    systemctl start docker
    trap 'systemctl stop docker docker.socket || true' RETURN
    local scripts=$B/src/src/rust/scripts
    (cd "$B/src/src/rust" && CARGO_TARGET_DIR="$B/target" OUT="$B/image-agent" \
        NANOCODEX_X86_64="$B/downloads/nanocodex" bash "$scripts/build-guest.sh" x86_64 "openswarm-guest:$SHORT") \
        > "$B/image-agent.out"
    (cd "$B/src/src/rust" && CARGO_TARGET_DIR="$B/target" OUT="$B/image-world" TARGET=world \
        PATH="$ROOT/venv/bin:$PATH" bash "$scripts/build-guest.sh" x86_64 "openswarm-world:$SHORT") \
        > "$B/image-world.out"
    # The task layer (src/native/cooperbench-task): repository, dependencies, Python, git and the coding client on
    # top of the agent image; its launch manifest (swarm, sh, python) replaces the agent image's pins.
    local task=$B/src/src/native/cooperbench-task agent_tag="openswarm-guest:$SHORT"
    if [ -f "$task/Dockerfile" ]; then
        BUILDX_NO_DEFAULT_ATTESTATIONS=1 docker buildx build --platform linux/amd64 --provenance=false --sbom=false \
            --build-arg "BASE=openswarm-guest:$SHORT" $(sed 's/^/--build-arg /' "$task/build-args") \
            --load --tag "openswarm-guest-task:$SHORT" "$task" >&2
        agent_tag="openswarm-guest-task:$SHORT"
        docker run --rm --network none --entrypoint /bin/cat "$agent_tag" /etc/openswarm/launches.json \
            > "$B/image-agent/launches.json"
        docker run --rm --network none --entrypoint /bin/cat "$agent_tag" /etc/openswarm/cooperbench-packages.txt \
            > "$B/image-agent/cooperbench-packages.txt"
        python3 - "$B/image-agent" "$agent_tag" "$(sha "$task/Dockerfile")" <<'PY'
import hashlib, json, sys
from pathlib import Path
d, tag, dockerfile = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
launches = json.loads((d / "launches.json").read_text())
inputs = json.loads((d / "inputs.json").read_text())
inputs["launches_digest"] = hashlib.sha256(json.dumps(launches, sort_keys=True, separators=(",", ":")).encode()).hexdigest()
inputs["task_layer"] = {"tag": tag, "dockerfile_sha256": dockerfile}
(d / "inputs.json").write_text(json.dumps(inputs, indent=1, sort_keys=True))
PY
    fi
    bash "$scripts/build-rootfs.sh" "$agent_tag" "$B/drives" > "$B/rootfs-agent.out"
    bash "$scripts/build-rootfs.sh" "openswarm-world:$SHORT" "$B/drives" > "$B/rootfs-world.out"
}

register_input() {
    local a=$B/artifacts
    rm -rf "$a" && install -d "$a"
    install -m 0555 "$B/target/release/openswarm" "$a/openswarm"
    install -m 0555 "$B/target/release/openswarm-witness" "$a/witness"
    install -m 0555 "$B/target/release/openswarm-lifecycle-helper" "$a/lifecycle-helper"
    install -m 0555 "$B/downloads/release-v1.17.0-x86_64/firecracker-v1.17.0-x86_64" "$a/firecracker"
    install -m 0555 "$B/downloads/release-v1.17.0-x86_64/jailer-v1.17.0-x86_64" "$a/jailer"
    install -m 0444 "$B/downloads/vmlinux" "$a/kernel"
    install -m 0555 "$(readlink -f "$(command -v ip)")" "$a/ip"
    install -m 0555 "$B/downloads/nanocodex" "$a/nanocodex"
    install -m 0444 "$(cut -d' ' -f2 "$B/rootfs-agent.out")" "$a/guest-image"
    install -m 0444 "$(cut -d' ' -f2 "$B/rootfs-world.out")" "$a/world-image"
    python3 - "$B" <<'PY'
import json, sys
from pathlib import Path
b = Path(sys.argv[1])
agent = json.loads((b / "image-agent/inputs.json").read_text())
world = json.loads((b / "image-world/inputs.json").read_text())
names = ["openswarm", "witness", "lifecycle-helper", "firecracker", "jailer", "kernel", "ip",
         "nanocodex", "guest-image", "world-image"]
pins = {"artifacts": {n: str(b / "artifacts" / n) for n in names},
        "guest_launches_digest": agent["launches_digest"], "world_launches_digest": world["launches_digest"],
        "sdk_sha256": world["sdk_wheel_sha256"], "python_sha256": world["world_host_sha256"]}
(b / "pins.json").write_text(json.dumps(pins, indent=1, sort_keys=True))
PY
    rm -f "$B/registration.toml"
    python3 -I "$B/render_registration.py" "$B/src/src/native/registration.example.toml" "$B/pins.json" \
        "$B/registration.toml"
}

pack() {
    if [ -e "$B/kit" ] && [ ! -e "$B/kit/kit.json" ]; then mv "$B/kit" "$B/kit.incomplete-$(date +%s)"; fi
    if [ ! -e "$B/kit/kit.json" ]; then
        "$B/artifacts/openswarm" native kit pack --input "$B/registration.toml" \
            --source-revision "$COMMIT" --out "$B/kit"
    fi
    "$B/artifacts/openswarm" native kit verify "$B/kit" --digest "$(sha "$B/kit/kit.json")" >/dev/null
}

receipt() {
    python3 - "$B" "$COMMIT" "$BUNDLE_SHA" "$IMAGE_BUILDER" <<'PY'
import json, subprocess, sys, time, hashlib
from pathlib import Path
b, commit, bundle_sha, builder = Path(sys.argv[1]), sys.argv[2], sys.argv[3], sys.argv[4]
def out(*argv):
    return subprocess.run(argv, capture_output=True, text=True).stdout.strip()
receipt = {"schema": "openswarm.host.build-kit.v1", "commit": commit, "source_bundle_sha256": bundle_sha,
           "kit_digest": hashlib.sha256((b / "kit/kit.json").read_bytes()).hexdigest(),
           "finished_at": time.time(),
           "images": {"agent": json.loads((b / "image-agent/inputs.json").read_text()),
                      "world": json.loads((b / "image-world/inputs.json").read_text())},
           "image_builder": builder,
           "tools": {"rustc": out("/opt/openswarm-build/cargo/bin/rustc", "--version"),
                     "kernel": out("uname", "-r"), "git": out("git", "--version")}
                    | ({"docker": out("docker", "--version"), "buildx": out("docker", "buildx", "version")}
                       if builder == "docker" else
                       {"nix": out("/nix/var/nix/profiles/default/bin/nix", "--version")}),
           "unpinned": ["Ubuntu package versions (signed archive, recorded only)"]
                       + (["hatchling 1.28.0 from PyPI without a hash"] if builder == "docker" else [])}
(b / "build-receipt.json").write_text(json.dumps(receipt, indent=1, sort_keys=True) + "\n")
print(json.dumps({"kit_digest": receipt["kit_digest"], "kit": str(b / "kit")}))
PY
}

case "${1:-}" in
    check) check ;;
    build)
        COMMIT=${2:?commit}; BUNDLE_SHA=${3:?source bundle sha256}
        [[ "$COMMIT" =~ ^[0-9a-f]{40}$ ]] || die "commit must be 40 hex characters"
        SHORT=${COMMIT:0:12}
        B=$ROOT/$COMMIT
        check >/dev/null || die "host check failed; run: bash build_kit.sh check"
        install -d -m 0755 "$ROOT" "$B" && install -d "$B/stamps"  # the builder user traverses $B
        stage toolchain toolchain
        stage source source_tree
        stage host-bins host_bins
        stage guest-bins guest_bins
        stage downloads downloads
        stage images images
        stage registration register_input
        stage pack pack
        receipt ;;
    *) die "usage: build_kit.sh check | build <commit> <source bundle sha256> " ;;
esac
