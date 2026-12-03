# syntax=docker/dockerfile:1
# The OpenSwarm guest images (SPEC §3.6, docs/GUEST.md, docs/GUEST-IMAGE.md). Built by scripts/build-guest.sh for exactly
# one platform and one target from a context that holds the static musl binaries from `just guest-bins` under
# bin/<arch>/, guest/write-manifest.sh, and for the world target the interpreter archive and the SDK wheel.
#   --target agent   the agent guest: swarm-init, swarm, nanocodex; launch rows swarm, sh, nanocodex
#   --target world   the world guest: the agent image's base plus /opt/python (python-build-standalone 3.12.13) and the
#                    openswarm SDK wheel in its site-packages; launch row world-host; /etc/openswarm/sdk.sha256
# The two targets have distinct image digests; /etc/openswarm/image-role names which one a running guest is.
#
# Base: debian:trixie-slim, pinned by its multi-arch index digest. Not alpine: the pinned nanocodex release asset is a
# glibc (linux-gnu) binary, and agents' shell tools expect bash and coreutils. Slim keeps it to ~30 MB compressed.
ARG BASE=debian:trixie-slim@sha256:a29215f6a35e51e22adffa17f89e9d2ef06214e64a2bad10d765c46aea49f11f
# download (the pinned GitHub asset) or local (NANOCODEX_X86_64 from the context); the script selects.
ARG NANOCODEX_AMD64_STAGE=download
# download (the pinned python-build-standalone release) or local (WORLD_PYTHON_ARCHIVE from the context).
ARG WORLD_PYTHON_STAGE=download

FROM ${BASE} AS base

# nanocodex for x86_64: the pinned nightly release asset, verified by sha256 before it is unpacked (stage
# `download`), or the same asset supplied from the build context by an offline worker (NANOCODEX_X86_64, stage
# `local`), verified by the same sha256. The script picks the stage.
FROM base AS nanocodex-amd64-download
ADD --checksum=sha256:d51260fe47c2377848ae901b1e9bfceb7e6aa9c944a0e481d32e02eccbd397da \
    https://github.com/gakonst/nanocodex/releases/download/nightly-30b36413d7734c2b5946a8829a7c472d042807ee/nanocodex-x86_64-unknown-linux-gnu.gz \
    /nanocodex.gz
ARG NANOCODEX_X86_64_EXE_SHA256=1edec6ab4f91df0f8497190b71bb58e9b706ef4c70318143084afc7ab7527869
RUN mkdir -p /out && gunzip -c /nanocodex.gz > /out/nanocodex && chmod 0755 /out/nanocodex && rm /nanocodex.gz \
 && echo "$NANOCODEX_X86_64_EXE_SHA256  /out/nanocodex" | sha256sum -c -

FROM base AS nanocodex-amd64-local
# The unpacked executable's sha256 (the archive's is d51260fe…; the two differ).
ARG NANOCODEX_X86_64=none
ARG NANOCODEX_X86_64_EXE_SHA256=1edec6ab4f91df0f8497190b71bb58e9b706ef4c70318143084afc7ab7527869
RUN mkdir -p /out
COPY bin/amd64/ /tmp/amd64/
RUN echo "$NANOCODEX_X86_64_EXE_SHA256  /tmp/amd64/$NANOCODEX_X86_64" | sha256sum -c - \
 && install -m 0755 "/tmp/amd64/$NANOCODEX_X86_64" /out/nanocodex && rm -rf /tmp/amd64

FROM nanocodex-amd64-${NANOCODEX_AMD64_STAGE} AS nanocodex-amd64

# nanocodex for aarch64: there is no aarch64 Linux release asset. A static musl build of the same pinned commit is
# copied into the build context (bin/arm64/nanocodex) when NANOCODEX_ARM64 names it, and verified here by sha256;
# without it the arm64 image ships no nanocodex and the nanocodex launch is refused by the manifest.
FROM base AS nanocodex-arm64
ARG NANOCODEX_ARM64=none
ARG NANOCODEX_ARM64_SHA256=89d67098eb28ab8a4ab6807e213c615179f6d8bd7670ae50c89e9b24d8591a31
RUN mkdir -p /out
COPY bin/arm64/ /tmp/arm64/
RUN if [ "$NANOCODEX_ARM64" != none ]; then \
      echo "$NANOCODEX_ARM64_SHA256  /tmp/arm64/$NANOCODEX_ARM64" | sha256sum -c - \
      && install -m 0755 "/tmp/arm64/$NANOCODEX_ARM64" /out/nanocodex; \
    fi; \
    rm -rf /tmp/arm64

FROM nanocodex-${TARGETARCH} AS nanocodex

# The CA bundle, and nothing else of the ca-certificates package, from a pinned Debian snapshot (the mutable archive
# is never consulted). Plain HTTP on purpose: the base has no CA trust before this package, and apt verifies the
# snapshot's signed metadata with the base's debian-archive-keyring, so the package is still authenticated. The guest
# has no network and talks plain HTTP to 127.0.0.1:4000, but nanocodex's HTTP client refuses to start without system
# roots. CA_BUNDLE_SHA256, when given, must match; the build records the observed one.
FROM base AS certs
ARG DEBIAN_SNAPSHOT=20251001T000000Z
ARG CA_BUNDLE_SHA256=
RUN rm -f /etc/apt/sources.list.d/debian.sources /etc/apt/sources.list \
 && printf 'deb [check-valid-until=no] http://snapshot.debian.org/archive/debian/%s trixie main\n' "$DEBIAN_SNAPSHOT" \
      > /etc/apt/sources.list.d/openswarm-pinned.list \
 && apt-get -o Acquire::Check-Valid-Until=false update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && cp /etc/ssl/certs/ca-certificates.crt /ca-certificates.crt \
 && sha256sum /ca-certificates.crt | cut -d' ' -f1 > /ca-certificates.sha256 \
 && if [ -n "$CA_BUNDLE_SHA256" ]; then echo "$CA_BUNDLE_SHA256  /ca-certificates.crt" | sha256sum -c -; fi

# ---- the agent guest ------------------------------------------------------------------------------------------------
FROM base AS agent
ARG TARGETARCH
RUN groupadd --gid 1000 agent \
 && useradd --uid 1000 --gid 1000 --home-dir /work --no-create-home --shell /bin/bash agent \
 && groupadd --gid 1001 runner \
 && useradd --uid 1001 --gid 1001 --home-dir /run/runner --no-create-home --shell /usr/sbin/nologin runner \
 && install -d -m 0700 -o 1000 -g 1000 /work \
 && install -d -m 0700 -o 0 -g 0 /run/openswarm /etc/openswarm \
 && install -d -m 0755 -o 0 -g 0 /etc/ssl/certs /usr/local/lib/openswarm \
 && chmod 0700 /root \
 && rm -rf /var/lib/apt/lists/* /var/cache/apt/* /var/cache/debconf/*-old /var/log/* /tmp/*
COPY --chmod=0755 bin/${TARGETARCH}/swarm-init bin/${TARGETARCH}/swarm /usr/local/bin/
COPY --chmod=0755 write-manifest.sh /usr/local/lib/openswarm/write-manifest.sh
COPY --from=nanocodex --chmod=0755 /out/ /usr/local/bin/
# No --chmod: with it, the directories the COPY creates get 0644 too, and uid agent cannot reach the bundle.
COPY --from=certs /ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=certs /ca-certificates.sha256 /etc/openswarm/ca-certificates.sha256
# The launch manifest (docs/GUEST-IMAGE.md §3), written and checked by write-manifest.sh; the image's role.
RUN /usr/local/lib/openswarm/write-manifest.sh swarm=/usr/local/bin/swarm sh=/bin/sh '?nanocodex=/usr/local/bin/nanocodex' \
 && printf 'agent\n' > /etc/openswarm/image-role && chmod 0644 /etc/openswarm/image-role
WORKDIR /
ENTRYPOINT ["/usr/local/bin/swarm-init"]

# ---- the world guest ------------------------------------------------------------------------------------------------
# The interpreter: python-build-standalone 20260807, cpython-3.12.13, install_only_stripped, verified as an archive
# and again as the installed executable (docs/GUEST-IMAGE.md §9). Either downloaded by its pinned URL or supplied
# from the build context by an offline worker (WORLD_PYTHON_ARCHIVE); the script picks the stage.
FROM base AS world-python-download
ADD --checksum=sha256:506191be3ee7bd190a8834dcdc1b3bc70aab50608deccc711935aa007239cabd \
    https://github.com/astral-sh/python-build-standalone/releases/download/20260807/cpython-3.12.13+20260807-x86_64-unknown-linux-gnu-install_only_stripped.tar.gz \
    /cpython.tar.gz

FROM base AS world-python-local
COPY world/cpython.tar.gz /cpython.tar.gz

FROM world-python-${WORLD_PYTHON_STAGE} AS world-python
ARG WORLD_PYTHON_ARCHIVE_SHA256=506191be3ee7bd190a8834dcdc1b3bc70aab50608deccc711935aa007239cabd
ARG WORLD_PYTHON_EXE_SHA256=021044895e95be79dc2f110367607e684119afbc8ce75f6f0eec94844e0acec7
RUN echo "$WORLD_PYTHON_ARCHIVE_SHA256  /cpython.tar.gz" | sha256sum -c - \
 && mkdir -p /opt && tar -xzf /cpython.tar.gz -C /opt && rm /cpython.tar.gz \
 && test -x /opt/python/bin/python3.12 \
 && echo "$WORLD_PYTHON_EXE_SHA256  /opt/python/bin/python3.12" | sha256sum -c - \
 && chown -R 0:0 /opt/python && chmod -R go-w /opt/python

FROM agent AS world
ARG WORLD_SDK_SHA256
COPY --from=world-python /opt/python /opt/python
COPY world/openswarm-*.whl /tmp/world/
# The SDK wheel (hatchling 1.28.0, SOURCE_DATE_EPOCH=315532800, built from the registered commit on the worker):
# verified by sha256, installed into the image's site-packages with no index and no dependencies, no .pyc (the host
# runs the interpreter with -IB), and recorded as root-owned provenance: /etc/openswarm/sdk.sha256 is the wheel's
# lowercase hex sha256 and a newline, which swarm-init emits as Fact::World.sdk_sha256.
RUN set -e; whl=$(ls /tmp/world/openswarm-*.whl); \
    [ -n "$WORLD_SDK_SHA256" ] || { echo "WORLD_SDK_SHA256 is required"; exit 1; }; \
    echo "$WORLD_SDK_SHA256  $whl" | sha256sum -c -; \
    /opt/python/bin/python3.12 -m pip install --no-index --no-deps --no-compile --no-cache-dir "$whl"; \
    /opt/python/bin/python3.12 -IB -c 'import openswarm.host'; \
    printf '%s\n' "$WORLD_SDK_SHA256" > /etc/openswarm/sdk.sha256; chmod 0600 /etc/openswarm/sdk.sha256; \
    rm -rf /tmp/world /root/.cache; \
    /usr/local/lib/openswarm/write-manifest.sh swarm=/usr/local/bin/swarm sh=/bin/sh world-host=/opt/python/bin/python3.12; \
    printf 'world\n' > /etc/openswarm/image-role
WORKDIR /
ENTRYPOINT ["/usr/local/bin/swarm-init"]
