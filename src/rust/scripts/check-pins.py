#!/usr/bin/env python3
"""Reconcile the pinned artifact digests across the build sources and the pages that quote them.

    python3 -I scripts/check-pins.py            # from src/rust; `just docs-check` runs it last

Every pin is a row of PINS: a label naming one object (the nanocodex release archive and the executable unpacked
from it are two objects), the file that pins it and a regex whose group `d` captures the value as that file
states it, in full (64 hex for sha256, 40 for a git commit, an SRI string for a Nix hash) or as a prefix a
comment quotes (`d51260fe…`). The pages in DOCS are scanned for every full digest and every `<8+hex>…[hex]`
quote. The check fails when:

- a regex no longer matches its file (the pin moved or was renamed; update the row),
- one label is stated with two different full values (drift between build sources),
- a prefix a source states does not agree with the label's full value,
- a page quotes a sha256 (in full or as a prefix) that no source pins and that OBSERVED does not list (a stale
  page), or
- an OBSERVED entry is no longer quoted by its page (prune the list).

A full 40-hex git commit that matches no pin is listed as unchecked, not failed: pages name import commits and
lanes, and only the nanocodex nightly commit is a pin.

OBSERVED lists the digests the pages quote as evidence of a build's outputs (a drive, a launches digest, a kit),
which nothing pins and which therefore cannot drift; each carries what it is. Nothing is downloaded or built; the
script reads the files named here and prints every pin with its sources.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent  # src/rust

HEX64 = r"(?P<d>[0-9a-f]{64})"
HEX40 = r"(?P<d>[0-9a-f]{40})"
PREFIX = r"(?P<d>[0-9a-f]{8,63}…)"
SRI = r"(?P<d>sha256-[A-Za-z0-9+/]{43}=)"

# (label, file relative to src/rust, regex). A label may appear in several rows; one row may match several times.
PINS = [
    # guest/Dockerfile: the Docker path of the guest images.
    ("base-image-index debian:trixie-slim", "guest/Dockerfile", r"ARG BASE=debian:trixie-slim@sha256:" + HEX64),
    ("nanocodex-nightly-commit", "guest/Dockerfile", r"nanocodex/releases/download/nightly-" + HEX40 + "/"),
    ("nanocodex-x86_64-archive (.gz release asset)", "guest/Dockerfile",
     r"--checksum=sha256:" + HEX64 + r"\s*\\?\s*https://github\.com/gakonst/nanocodex/"),
    ("nanocodex-x86_64-archive (.gz release asset)", "guest/Dockerfile", r"the archive's is " + PREFIX),
    ("nanocodex-x86_64-executable (unpacked)", "guest/Dockerfile", r"ARG NANOCODEX_X86_64_EXE_SHA256=" + HEX64),
    ("nanocodex-aarch64-executable (built from the commit)", "guest/Dockerfile",
     r"ARG NANOCODEX_ARM64_SHA256=" + HEX64),
    ("python-3.12.13-archive (python-build-standalone 20260807)", "guest/Dockerfile",
     r"--checksum=sha256:" + HEX64 + r"\s*\\?\s*https://github\.com/astral-sh/python-build-standalone/"),
    ("python-3.12.13-archive (python-build-standalone 20260807)", "guest/Dockerfile",
     r"ARG WORLD_PYTHON_ARCHIVE_SHA256=" + HEX64),
    ("python-3.12.13-executable (/opt/python/bin/python3.12)", "guest/Dockerfile",
     r"ARG WORLD_PYTHON_EXE_SHA256=" + HEX64),
    # scripts/build-guest.sh: the same pins, checked before a file enters the build context.
    ("base-image-index debian:trixie-slim", "scripts/build-guest.sh", r"debian:trixie-slim@sha256:" + HEX64),
    ("nanocodex-x86_64-archive (.gz release asset)", "scripts/build-guest.sh",
     r"release archive hashes to " + PREFIX),
    ("nanocodex-x86_64-executable (unpacked)", "scripts/build-guest.sh", r"^NANOCODEX_X86_64_SHA256=" + HEX64),
    ("nanocodex-aarch64-executable (built from the commit)", "scripts/build-guest.sh",
     r"^NANOCODEX_ARM64_SHA256=" + HEX64),
    ("python-3.12.13-archive (python-build-standalone 20260807)", "scripts/build-guest.sh",
     r"^WORLD_PYTHON_ARCHIVE_SHA256=" + HEX64),
    # nix/: the flake path of the guest images (no Debian base, no aarch64 nanocodex).
    ("nanocodex-nightly-commit", "nix/packages.nix", r"nanocodex/releases/download/nightly-" + HEX40 + "/"),
    ("nanocodex-x86_64-archive (.gz release asset)", "nix/packages.nix",
     r"nanocodexGz = pkgs\.fetchurl \{.*?sha256 = \"" + HEX64 + '"'),
    ("nanocodex-x86_64-executable (unpacked)", "nix/packages.nix", r"nanocodexExeSha256 = \"" + HEX64 + '"'),
    ("python-3.12.13-archive (python-build-standalone 20260807)", "nix/packages.nix",
     r"pythonTgz = pkgs\.fetchurl \{.*?sha256 = \"" + HEX64 + '"'),
    ("python-3.12.13-executable (/opt/python/bin/python3.12)", "nix/packages.nix",
     r"pythonExeSha256 = \"" + HEX64 + '"'),
    ("hatchling-1.28.0-sdist (Nix SRI)", "nix/packages.nix", r"pname = \"hatchling\";.*?hash = \"" + SRI + '"'),
    ("nanocodex-x86_64-executable (unpacked)", "nix/check-image.py", r"^NANOCODEX = \"" + HEX64 + '"'),
    ("python-3.12.13-executable (/opt/python/bin/python3.12)", "nix/check-image.py", r"^PYTHON = \"" + HEX64 + '"'),
    # src/smithers/gate.py: the client the rust-pinned-client gate approves (the executable, by host).
    ("nanocodex-nightly-commit", "../smithers/gate.py", r"\"nightly\": \"" + HEX40 + '"'),
    ("nanocodex-nightly-commit", "../smithers/gate.py", r"by host: nightly\n# " + HEX40 + ", archive sha256"),
    ("nanocodex-x86_64-executable (unpacked)", "../smithers/gate.py", r"\"sha256\": \"" + HEX64 + '"'),
    ("nanocodex-x86_64-archive (.gz release asset)", "../smithers/gate.py", r"\"archive_sha256\": \"" + HEX64 + '"'),
    ("nanocodex-x86_64-archive (.gz release asset)", "../smithers/gate.py", r"archive sha256\n# " + HEX64),
    # src/host/worker/build_kit.sh: the worker's host artifacts, and the same nanocodex executable.
    ("rustup-init-1.28.2", "../host/worker/build_kit.sh", r"^RUSTUP_SHA256=" + HEX64),
    ("firecracker-1.17.0-archive (release .tgz)", "../host/worker/build_kit.sh", r"^FIRECRACKER_SHA256=" + HEX64),
    ("kernel-vmlinux-6.1.188", "../host/worker/build_kit.sh", r"^VMLINUX_SHA256=" + HEX64),
    ("nanocodex-x86_64-executable (unpacked)", "../host/worker/build_kit.sh", r"^NANOCODEX_EXE_SHA256=" + HEX64),
    ("nanocodex-nightly-commit", "../host/worker/build_kit.sh", r"nanocodex/releases/download/nightly-" + HEX40 + "/"),
    ("nix-installer-3.23.2", "../host/worker/build_kit.sh", r"^NIX_INSTALLER_SHA256=" + HEX64),
    # The lifecycle helper's reviewed artifact pins; the kernel must be the one build_kit.sh fetched.
    ("firecracker-1.17.0-executable", "crates/openswarm-lifecycle/src/native.rs",
     r"&config\.firecracker,\s*\"" + HEX64 + '"'),
    ("jailer-1.17.0-executable", "crates/openswarm-lifecycle/src/native.rs", r"&config\.jailer,\s*\"" + HEX64 + '"'),
    ("kernel-vmlinux-6.1.188", "crates/openswarm-lifecycle/src/native.rs", r"&config\.kernel,\s*\"" + HEX64 + '"'),
]

# The pages that quote pins, relative to src/rust.
DOCS = ["docs/GUEST-IMAGE.md", "docs/GUEST.md", "../docs/GUEST_IMAGES_NIX.md"]

# (page, quote exactly as the page writes it, what it is): build outputs recorded as evidence, pinned by nothing.
OBSERVED = [
    # Split: typos reads a two-letter run inside this hex prefix as a word, and typos.toml has no ignore for it.
    ("../docs/GUEST_IMAGES_NIX.md", "3b" "a2000f…", "CA bundle of nixpkgs cacert, 2026-10-14 build; recorded, not asserted"),
    ("../docs/GUEST_IMAGES_NIX.md", "e8fc33489ed4298c369a4badf85021fd77e62986bf9d11613620c58a302c51e7",
     "guest-x86_64.ext4, final 2026-10-14 build"),
    ("../docs/GUEST_IMAGES_NIX.md", "8ecc5bb549c03be1086fa60cfc1972181803964d2d1e9243bccb2f03bd770c8a",
     "world-x86_64.ext4, final 2026-10-14 build"),
    ("../docs/GUEST_IMAGES_NIX.md", "af20b990…3aee", "guest-x86_64 launches_digest, final 2026-10-14 build"),
    ("../docs/GUEST_IMAGES_NIX.md", "ffb3dad2…a84d", "world-x86_64 launches_digest, final 2026-10-14 build"),
    ("../docs/GUEST_IMAGES_NIX.md", "2d93b5a4…6cce", "round 1 agent drive (replaced)"),
    ("../docs/GUEST_IMAGES_NIX.md", "6156f4b5…790b", "round 1 world drive (replaced)"),
    ("../docs/GUEST_IMAGES_NIX.md", "3ef308ca…e91e", "round 2 agent drive (replaced)"),
    ("../docs/GUEST_IMAGES_NIX.md", "89c6d358…df5e", "round 2 world drive (replaced)"),
    ("../docs/GUEST_IMAGES_NIX.md", "2ed94275…33b8", "SDK wheel built from the tree; computed, not pinned"),
    ("../docs/GUEST_IMAGES_NIX.md", "2ed94275…", "SDK wheel built from the tree; computed, not pinned"),
    ("../docs/GUEST_IMAGES_NIX.md", "3df2bb0e…b59a", "kit at commit 68b4fe7"),
    ("../docs/GUEST_IMAGES_NIX.md", "eb98b877…000c", "nixguest-8 archive"),
    ("../docs/GUEST_IMAGES_NIX.md", "0a025213…c84c", "nixguest-9 archive"),
    ("../docs/GUEST_IMAGES_NIX.md", "ee3f39c57ce96841da34c2e1c95e6c66366ab8b322a1a49ec8727219ec5c7dda",
     "kit at commit 28073bd"),
    ("../docs/GUEST_IMAGES_NIX.md", "9b79f06061b762b900604999b5345e412a9411b0dfb9e56b9e4d350938465a2e",
     "kit at commit ababb8e"),
    ("../docs/GUEST_IMAGES_NIX.md", "107f21c8bdce1ce20f3d0c01f05a22c9254fe66f56dca1f55fd05481153f57b0",
     "kit at commit ae4a87c (round 2 images)"),
    ("../docs/GUEST_IMAGES_NIX.md", "3df2bb0ef31b62c92e6a10d706d08ee2707e9d16a457c6f46963f06809eab59a",
     "kit at commit 68b4fe7 (final images)"),
]

QUOTE = re.compile(
    r"(?<![0-9a-zA-Z])(?:(?P<full>[0-9a-f]{64}|[0-9a-f]{40})|(?P<pre>[0-9a-f]{8,63})(?:…|\.\.\.)(?P<suf>[0-9a-f]{0,16}))"
    r"(?![0-9a-zA-Z])"
)


def agrees(full: str, quote: str) -> bool:
    """True when `quote` (a full value, or `prefix…suffix`) is a statement of `full`."""
    if "…" in quote:
        prefix, suffix = quote.split("…", 1)
        return full.startswith(prefix) and full.endswith(suffix)
    return full == quote


def line_of(text: str, pos: int) -> int:
    return text.count("\n", 0, pos) + 1


def main() -> int:
    errors = []
    # label -> list of (file, line, value)
    stated = {}
    files = {}
    for label, rel, pattern in PINS:
        path = ROOT / rel
        if rel not in files:
            try:
                files[rel] = path.read_text(encoding="utf-8")
            except OSError as e:
                errors.append(f"{rel}: cannot read ({e})")
                files[rel] = ""
        text = files[rel]
        hits = list(re.finditer(pattern, text, re.M | re.S))
        if not hits:
            errors.append(f"{rel}: no match for {label!r} ({pattern!r}); the pin moved or was renamed")
        for m in hits:
            stated.setdefault(label, []).append((rel, line_of(text, m.start("d")), m.group("d")))

    # Drift: one full value per label; every prefix agrees with it.
    full = {}
    for label, rows in stated.items():
        values = sorted({v for _, _, v in rows if "…" not in v})
        if not values:
            errors.append(f"{label}: no source states the full value (only prefixes)")
            continue
        if len(values) > 1:
            where = ", ".join(f"{f}:{n} {v[:12]}…" for f, n, v in rows if "…" not in v)
            errors.append(f"{label}: DRIFT, sources disagree: {where}")
            continue
        full[label] = values[0]
        for f, n, v in rows:
            if "…" in v and not agrees(values[0], v):
                errors.append(f"{label}: {f}:{n} states {v} but the pinned value is {values[0]}")

    # Pages: every quote is a pin or a listed observation.
    observed = {(doc, q): what for doc, q, what in OBSERVED}
    seen_observed = set()
    quotes = {}  # label -> list of (doc, line, quote)
    unpinned = []
    commits = []  # 40-hex quotes that are no pin: named, never failed
    for rel in DOCS:
        path = ROOT / rel
        try:
            text = path.read_text(encoding="utf-8")
        except OSError as e:
            errors.append(f"{rel}: cannot read ({e})")
            continue
        for m in QUOTE.finditer(text):
            q = m.group("full") or (m.group("pre") + "…" + m.group("suf"))
            n = line_of(text, m.start())
            labels = [label for label, v in full.items() if agrees(v, q)]
            if labels:
                for label in labels:
                    quotes.setdefault(label, []).append((rel, n, q))
            elif (rel, q) in observed:
                seen_observed.add((rel, q))
                unpinned.append((rel, n, q, observed[(rel, q)]))
            elif len(q) == 40:
                commits.append((rel, n, q))
            else:
                errors.append(f"{rel}:{n}: quotes {q}, which no source pins and OBSERVED does not list (stale page?)")
    for key, what in observed.items():
        if key not in seen_observed:
            errors.append(f"OBSERVED lists {key[1]} for {key[0]} ({what}) but the page no longer quotes it; prune it")

    # The report.
    for label in sorted(stated):
        print(f"{label}: {full.get(label, '(disagreeing)')}")
        for f, n, v in stated[label]:
            kind = "prefix" if "…" in v else "full"
            print(f"  pinned  {f}:{n}  ({kind})")
        for d, n, q in quotes.get(label, []):
            print(f"  quoted  {d}:{n}  {q}")
    if unpinned:
        print("observed values quoted as evidence (pinned by nothing):")
        for d, n, q, what in unpinned:
            print(f"  {d}:{n}  {q}  {what}")
    if commits:
        print("git commits quoted that are no pin (unchecked):")
        for d, n, q in commits:
            print(f"  {d}:{n}  {q}")
    if errors:
        print(f"\n{len(errors)} problem(s):", file=sys.stderr)
        for e in errors:
            print(f"  {e}", file=sys.stderr)
        return 1
    print(f"\nok: {len(full)} pins, {sum(len(v) for v in quotes.values())} page quotes agree")
    return 0


if __name__ == "__main__":
    sys.exit(main())
