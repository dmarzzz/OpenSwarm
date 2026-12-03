"""Build a pinned OpenSwarm development guest with private task assignments.

The context is an explicit allowlist, never a copy of the dataset or checkout.
Task repository input must be a clean baseline export without Git history.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import shutil
import subprocess
import tomllib
from pathlib import Path

from prepare_llama_cache import validate as validate_llama_cache


# Assignments are the final layer so private role prompts do not duplicate
# compiled baseline dependencies. The parent directory is already root-only.
DOCKERFILE = """ARG BASE
FROM ${BASE}
RUN rm -f /etc/apt/sources.list.d/debian.sources /etc/apt/sources.list \
 && printf 'deb [check-valid-until=no] http://snapshot.debian.org/archive/debian/20261026T000000Z trixie main\\n' > /etc/apt/sources.list.d/cooperbench.list \
 && apt-get -o Acquire::Check-Valid-Until=false update \
 && apt-get install -y --no-install-recommends python3 git @EXTRA_PACKAGES@ \
 && rm -rf /var/lib/apt/lists/* /var/cache/apt/* /var/log/* /tmp/*
COPY --chmod=0444 guest_boot.py guest_client.py /opt/cooperbench/
COPY repo/ /opt/cooperbench/repo/
ENV PYTHONPATH=/work/repo/src:/work/repo
RUN chmod 0700 /etc/openswarm && chmod 0755 /opt/cooperbench && chmod -R go-w /opt/cooperbench \
 && /usr/local/lib/openswarm/write-manifest.sh swarm=/usr/local/bin/swarm sh=/bin/sh python=/usr/bin/python3 \
 && dpkg-query -W > /etc/openswarm/cooperbench-packages.txt
COPY --chmod=0600 assignments.json /etc/openswarm/cooperbench-assignments.json
ENTRYPOINT ["/usr/bin/python3", "-IB", "/opt/cooperbench/guest_boot.py"]
"""

# Versions observed in the pinned Jinja reference image. The repository itself
# is imported from the writable workspace, never installed from a gold patch.
JINJA_PYTHON311 = """execnet==2.1.2
iniconfig==2.3.0
MarkupSafe==3.0.3
packaging==26.3
pluggy==1.6.0
Pygments==2.20.0
pytest==9.1.1
pytest-mock==3.15.1
pytest-xdist==3.8.0
setuptools==79.0.1
wheel==0.46.3
"""


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def run(argv, log):
    result = subprocess.run(argv, capture_output=True, timeout=1800, check=False)
    log.write_bytes(result.stdout + result.stderr)
    if result.returncode:
        raise RuntimeError(f"command failed ({result.returncode}); see {log}")
    return result.stdout


def validate_rust_lockfile(path, repo):
    """Accept a bounded, checksum-pinned crates.io graph for the baseline root."""
    if not path or not path.is_file() or path.stat().st_size > 1 << 20:
        raise ValueError("Rust profile requires a bounded Cargo.lock")
    lock = tomllib.loads(path.read_text())
    baseline = tomllib.loads((repo / "Cargo.toml").read_text())["package"]
    packages = lock.get("package", [])
    if lock.get("version") not in (3, 4) or not packages:
        raise ValueError("unsupported or empty Cargo.lock")
    local = []
    identities = set()
    for package in packages:
        identity = (package.get("name"), package.get("version"))
        if not all(isinstance(v, str) and v for v in identity) or identity in identities:
            raise ValueError("invalid or duplicate Cargo package")
        identities.add(identity)
        if "source" not in package:
            local.append(identity)
        elif package["source"] != "registry+https://github.com/rust-lang/crates.io-index" or not re.fullmatch(
            r"[0-9a-f]{64}", package.get("checksum", "")
        ):
            raise ValueError("Cargo dependencies require crates.io checksums")
    if local != [(baseline["name"], baseline["version"])]:
        raise ValueError("Cargo.lock local root must match the baseline")


def local_base_reference(base: str) -> str:
    """The builder resolves `name@digest` through the public registry, which does not
    hold the local base image. When the local image under that name carries exactly
    the pinned manifest digest, build from the local name; the digest stays in the
    recorded inputs and is checked here, so the pin is unchanged."""
    name, _, digest = base.partition("@")
    try:
        inspected = json.loads(subprocess.check_output(["container", "image", "inspect", name], text=True, stderr=subprocess.DEVNULL))
    except (subprocess.CalledProcessError, FileNotFoundError, json.JSONDecodeError):
        return base
    variants = [v.get("digest") for image in inspected for v in image.get("variants", [])]
    return name if digest in variants else base


def build(
    base,
    assignments,
    output,
    tag,
    repo=None,
    profile="minimal",
    python_image=None,
    pytest_compat=False,
    go_image=None,
    python_requirements=None,
    node_image=None,
    pnpm_version=None,
    rust_image=None,
    rust_lockfile=None,
    llama_cache=None,
):
    if output.exists():
        raise ValueError("retain previous attempts; output already exists")
    if not re.fullmatch(r"[a-z0-9][a-z0-9./_-]*:[a-z0-9][a-z0-9._-]*", tag):
        raise ValueError("invalid image tag")
    if not re.fullmatch(r".+@sha256:[0-9a-f]{64}", base):
        raise ValueError("base must be digest-pinned")
    python_profile = profile in {"jinja-python311", "python311", "python312", "pillow-python311", "tiktoken-python311", "llama-python310"}
    if python_profile and not (
        python_image and re.fullmatch(r".+@sha256:[0-9a-f]{64}", python_image)
    ):
        raise ValueError("Python profile requires a pinned runtime image")
    if python_image and not python_profile:
        raise ValueError("runtime image supplied for an incompatible profile")
    if profile == "python312" and not python_requirements:
        raise ValueError("Python 3.12 requires explicit reference dependency pins")
    if profile == "pillow-python311" and not (
        repo and (repo / "setup.py").is_file() and (repo / "src/PIL").is_dir()
    ):
        raise ValueError("Pillow profile requires its clean source baseline")
    if pytest_compat and profile != "jinja-python311":
        raise ValueError("pytest compatibility requires the pinned pytest 9 environment")
    if profile == "tiktoken-python311":
        if not (
            rust_image and re.fullmatch(r".+@sha256:[0-9a-f]{64}", rust_image)
            and repo and (repo / "Cargo.toml").is_file()
            and (repo / "setup.py").is_file() and (repo / "tiktoken").is_dir()
            and python_requirements
        ):
            raise ValueError("tiktoken profile requires pinned runtimes, requirements and its clean baseline")
        validate_rust_lockfile(rust_lockfile, repo)
    elif rust_image or rust_lockfile:
        raise ValueError("Rust inputs supplied for an incompatible profile")
    if profile == "llama-python310":
        if not (repo and (repo / "llama-index-core/llama_index/core/__init__.py").is_file() and python_requirements):
            raise ValueError("Llama profile requires its clean core baseline and exact requirements")
        validate_llama_cache(llama_cache)
    elif llama_cache:
        raise ValueError("Llama cache supplied for an incompatible profile")
    go_profile = profile in {"go121", "go122"}
    if go_profile and not (
        go_image and re.fullmatch(r".+@sha256:[0-9a-f]{64}", go_image)
    ):
        raise ValueError("Go profile requires a pinned runtime image")
    if go_image and not go_profile:
        raise ValueError("Go runtime supplied for an incompatible profile")
    if profile == "node22" and not (
        node_image and re.fullmatch(r".+@sha256:[0-9a-f]{64}", node_image)
        and pnpm_version and re.fullmatch(r"(?:8|10)\.[0-9]+\.[0-9]+", pnpm_version)
        and repo and (repo / "pnpm-lock.yaml").is_file()
    ):
        raise ValueError("Node profile requires a pinned runtime, exact pnpm version and baseline lockfile")
    if (node_image or pnpm_version) and profile != "node22":
        raise ValueError("Node runtime supplied for an incompatible profile")
    requirements = JINJA_PYTHON311
    if python_requirements:
        if not python_profile or python_requirements.stat().st_size > 65536:
            raise ValueError("requirements need a Python profile and a bounded file")
        requirements = python_requirements.read_text()
        pins = [line.strip() for line in requirements.splitlines() if line.strip()]
        if not pins or any(
            not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]*==[A-Za-z0-9_.+!-]+", pin)
            for pin in pins
        ):
            raise ValueError("requirements must be exact package==version pins only")
        names = [re.sub(r"[-_.]+", "-", pin.split("==")[0].lower()) for pin in pins]
        if len(set(names)) != len(names):
            raise ValueError("duplicate dependency pin")
        if profile == "tiktoken-python311" and not {"setuptools", "setuptools-rust", "semantic-version", "wheel"}.issubset(names):
            raise ValueError("tiktoken requires exact build dependency pins")
    tasks = json.loads(assignments.read_text())
    if not tasks or any(not re.fullmatch(r"agent-[1-9][0-9]*", key) for key in tasks):
        raise ValueError("invalid assignment roster")
    for task in tasks.values():
        if set(task) != {"description", "communication", "peer"}:
            raise ValueError("assignment must contain only description, communication, peer")
        if not isinstance(task["description"], str) or not isinstance(task["communication"], bool):
            raise ValueError("invalid task fields")
    context = output / "context"
    context.mkdir(parents=True)
    here = Path(__file__).resolve().parent
    for name in ("guest_boot.py", "guest_client.py"):
        shutil.copyfile(here / name, context / name)
    shutil.copyfile(assignments, context / "assignments.json")
    packages = {
        "minimal": "",
        "jinja": "python3-pytest python3-markupsafe python3-babel",
        "jinja-python311": "patch less libexpat1 libbz2-1.0 libffi8 liblzma5 libreadline8t64 libsqlite3-0 libssl3t64 zlib1g",
        "go122": "patch",
        "go121": "patch",
        "node22": "patch libstdc++6",
    }
    packages["python311"] = packages["jinja-python311"]
    packages["python312"] = packages["python311"]
    packages["pillow-python311"] = packages["python311"] + (
        " build-essential libjpeg-dev zlib1g-dev libpng-dev libtiff-dev"
        " libfreetype6-dev liblcms2-dev libopenjp2-7-dev libwebp-dev"
        " tcl8.6-dev tk8.6-dev python3-tk"
    )
    packages["tiktoken-python311"] = packages["python311"] + " build-essential ca-certificates"
    packages["llama-python310"] = packages["python311"]
    dockerfile = DOCKERFILE.replace("@EXTRA_PACKAGES@", packages[profile])
    if python_image:
        dockerfile = dockerfile.replace(
            "ARG BASE\nFROM ${BASE}",
            "ARG BASE\nARG PYTHON_BASE\nFROM ${PYTHON_BASE} AS python-runtime\nFROM ${BASE}",
        )
        dockerfile = dockerfile.replace(
            "COPY --chmod=0444 guest_boot.py",
            "COPY --from=python-runtime /usr/local/ /usr/local/\nCOPY requirements.txt /opt/cooperbench/requirements.txt\nRUN ldconfig && python3.11 --version && python3.11 -m pip install --no-cache-dir --no-compile -r /opt/cooperbench/requirements.txt\nCOPY --chmod=0444 guest_boot.py",
        )
        dockerfile = dockerfile.replace(
            "python=/usr/bin/python3", "python=/usr/local/bin/python3.11"
        )
        dockerfile = dockerfile.replace(
            'ENTRYPOINT ["/usr/bin/python3"', 'ENTRYPOINT ["/usr/local/bin/python3.11"'
        )
        dockerfile = dockerfile.replace(
            "dpkg-query -W > /etc/openswarm/cooperbench-packages.txt",
            "(dpkg-query -W && python3.11 --version && python3.11 -m pip freeze --all) > /etc/openswarm/cooperbench-packages.txt",
        )
        (context / "requirements.txt").write_text(requirements)
    if profile == "tiktoken-python311":
        # Build baseline Rust code in the builder guest, with the same absolute
        # paths used by the episode. All caches are public baseline dependencies.
        shutil.copyfile(rust_lockfile, context / "Cargo.lock")
        for name in ("tiktoken-build.sh", "tiktoken-cache.sh"):
            shutil.copyfile(here / name, context / name)
        dockerfile = dockerfile.replace(
            "FROM ${PYTHON_BASE} AS python-runtime",
            "ARG RUST_BASE\nFROM ${RUST_BASE} AS rust-runtime\nFROM ${PYTHON_BASE} AS python-runtime",
        ).replace(
            "COPY --chmod=0444 guest_boot.py",
            "COPY --from=rust-runtime /usr/local/cargo/ /usr/local/cargo/\n"
            "COPY --from=rust-runtime /usr/local/rustup/ /usr/local/rustup/\n"
            "ENV RUSTUP_HOME=/usr/local/rustup\n"
            "ENV PATH=/usr/local/cargo/bin:${PATH}\n"
            "COPY --chmod=0444 guest_boot.py",
        ).replace(
            "COPY repo/ /opt/cooperbench/repo/",
            "COPY repo/ /opt/cooperbench/repo/\n"
            "COPY Cargo.lock /opt/cooperbench/rust-Cargo.lock\n"
            "COPY --chmod=0444 tiktoken-cache.sh /etc/profile.d/cooperbench-tiktoken.sh\n"
            "COPY --chmod=0444 tiktoken-build.sh /opt/cooperbench/tiktoken-build.sh\n"
            "RUN sh /opt/cooperbench/tiktoken-build.sh",
        ).replace(
            "python3.11 -m pip freeze --all)",
            "python3.11 -m pip freeze --all && rustc --version && cargo --version "
            "&& sha256sum /opt/cooperbench/rust-Cargo.lock "
            "&& cat /opt/cooperbench/tiktoken-cache-sha256.txt)",
        )
    if profile == "pillow-python311":
        # Compile only the clean baseline in the builder guest. Seed extensions
        # after Git commits the baseline, preserving writable source imports and
        # the ability to rebuild after C edits. Pillow ignores these .so files.
        (context / "pillow-cache.sh").write_text(
            'if [ -d /work/repo/src/PIL ] && [ ! -e /work/.pillow-cache-ready ]; then\n'
            '  cp /opt/cooperbench/pillow-cache/*.so /work/repo/src/PIL/ && '
            'touch /work/.pillow-cache-ready\n'
            'fi\n'
        )
        dockerfile = dockerfile.replace(
            "COPY repo/ /opt/cooperbench/repo/",
            "COPY repo/ /opt/cooperbench/repo/\n"
            "COPY --chmod=0444 pillow-cache.sh /etc/profile.d/cooperbench-pillow.sh\n"
            "RUN cp -R /opt/cooperbench/repo /opt/cooperbench/pillow-build "
            "&& cd /opt/cooperbench/pillow-build "
            "&& python3.11 setup.py build_ext --inplace "
            "&& mkdir /opt/cooperbench/pillow-cache "
            "&& cp src/PIL/*.so /opt/cooperbench/pillow-cache/ "
            "&& cd / && rm -rf /opt/cooperbench/pillow-build",
        )
    if go_image:
        # The first cold Go compile can exceed a single shell action's deadline.
        # Seed only baseline build artifacts, never hidden tests or gold code.
        # Copy into the agent's writable /work after swarm-init mounts it.
        (context / "go-cache.sh").write_text(
            "export GOCACHE=/work/.cache/go-build\n"
            "if [ ! -d \"$GOCACHE\" ]; then\n"
            "  mkdir -p /work/.cache && cp -R /opt/cooperbench/go-cache \"$GOCACHE\"\n"
            "fi\n"
        )
        dockerfile = dockerfile.replace(
            "ARG BASE\nFROM ${BASE}",
            "ARG BASE\nARG GO_BASE\nFROM ${GO_BASE} AS go-runtime\nFROM ${BASE}",
        )
        dockerfile = dockerfile.replace(
            "COPY --chmod=0444 guest_boot.py",
            "COPY --from=go-runtime /usr/local/go/ /usr/local/go/\n"
            "RUN ln -s /usr/local/go/bin/go /usr/local/bin/go "
            "&& ln -s /usr/local/go/bin/gofmt /usr/local/bin/gofmt "
            f"&& go version | grep -E '^go version go1[.]{profile[-2:]}[.][0-9]+ linux/arm64$'\n"
            "COPY --chmod=0444 guest_boot.py",
        )
        dockerfile = dockerfile.replace(
            "dpkg-query -W > /etc/openswarm/cooperbench-packages.txt",
            "(dpkg-query -W && go version) > /etc/openswarm/cooperbench-packages.txt",
        )
        dockerfile = dockerfile.replace(
            "COPY repo/ /opt/cooperbench/repo/",
            "COPY repo/ /opt/cooperbench/repo/\n"
            "COPY --chmod=0444 go-cache.sh /etc/profile.d/cooperbench-go.sh\n"
            "RUN cd /opt/cooperbench/repo "
            "&& GOCACHE=/opt/cooperbench/go-cache go test -run '^$' ./...",
        )
    if node_image:
        # Build dependencies from the public baseline lockfile in the builder
        # guest. Never reuse amd64 reference dependencies or hidden test files.
        # Keep the exported repository unchanged and seed writable dependencies
        # after the episode has created and committed its baseline workspace.
        (context / "node-cache.sh").write_text(
            'if [ -d /work/repo ] && [ ! -e /work/repo/node_modules ]; then\n'
            '  cp -R /opt/cooperbench/node-cache /work/repo/node_modules\n'
            'fi\n'
        )
        dockerfile = dockerfile.replace(
            "ARG BASE\nFROM ${BASE}",
            "ARG BASE\nARG NODE_BASE\nFROM ${NODE_BASE} AS node-runtime\nFROM ${BASE}",
        ).replace(
            "COPY --chmod=0444 guest_boot.py",
            "COPY --from=node-runtime /usr/local/ /usr/local/\n"
            "RUN node --version | grep -E '^v22[.][0-9]+[.][0-9]+$' "
            f"&& npm install --global pnpm@{pnpm_version} "
            f"&& test \"$(pnpm --version)\" = {pnpm_version}\n"
            "COPY --chmod=0444 guest_boot.py",
        ).replace(
            "COPY repo/ /opt/cooperbench/repo/",
            "COPY repo/ /opt/cooperbench/repo/\n"
            "COPY --chmod=0444 node-cache.sh /etc/profile.d/cooperbench-node.sh\n"
            "RUN cp -R /opt/cooperbench/repo /opt/cooperbench/node-build "
            "&& cd /opt/cooperbench/node-build "
            "&& CYPRESS_INSTALL_BINARY=0 pnpm install --frozen-lockfile "
            "&& pnpm list --depth 0 --json > /opt/cooperbench/node-dependencies.json "
            "&& find node_modules/.pnpm -mindepth 1 -maxdepth 1 -type d -printf '%f\\n' "
            "> /opt/cooperbench/node-packages-unsorted.txt "
            "&& sort /opt/cooperbench/node-packages-unsorted.txt > /opt/cooperbench/node-packages.txt "
            "&& rm /opt/cooperbench/node-packages-unsorted.txt "
            "&& mv node_modules /opt/cooperbench/node-cache "
            "&& cd / && rm -rf /opt/cooperbench/node-build /root/.cache /root/.local/share/pnpm/store",
        ).replace(
            "dpkg-query -W > /etc/openswarm/cooperbench-packages.txt",
            "(dpkg-query -W && node --version && pnpm --version "
            "&& sha256sum /opt/cooperbench/repo/pnpm-lock.yaml "
            "&& cat /opt/cooperbench/node-dependencies.json /opt/cooperbench/node-packages.txt) "
            "> /etc/openswarm/cooperbench-packages.txt",
        )
    if pytest_compat:
        # Click's unchanged baseline treats this pytest API deprecation as an
        # error. Filter only that category, preserving ordinary test failures.
        (context / "pytest-compat.sh").write_text(
            "export PYTEST_ADDOPTS='-W ignore::pytest.PytestRemovedIn10Warning'\n"
        )
        dockerfile = dockerfile.replace(
            "COPY repo/",
            "COPY --chmod=0444 pytest-compat.sh /etc/profile.d/cooperbench-pytest.sh\nCOPY repo/",
        )
    if profile == "llama-python310":
        # Explicit allowlist: public corpus/tokenizer bytes, never reference
        # environments or benchmark gold/hidden files. The writable namespace
        # precedes any installed integration dependencies' core distribution.
        cache_context = context / "llama-inputs"
        cache_context.mkdir()
        for name in ("receipt.json", "stopwords.zip", "punkt_tab.zip", "cl100k_base.tiktoken", "vocab.bpe", "encoder.json"):
            shutil.copyfile(llama_cache / name, cache_context / name)
        shutil.copyfile(here / "prepare_llama_cache.py", context / "prepare_llama_cache.py")
        # swarm-init clears image environment variables. The login shell must
        # restore the writable namespace and offline cache paths explicitly.
        (context / "llama-cache.sh").write_text(
            "export PYTHONPATH=/work/repo/llama-index-core:/work/repo/src:/work/repo\n"
            "export NLTK_DATA=/opt/cooperbench/llama-cache/nltk\n"
            "export TIKTOKEN_CACHE_DIR=/opt/cooperbench/llama-cache/tiktoken\n"
        )
        dockerfile = dockerfile.replace(
            "COPY repo/ /opt/cooperbench/repo/",
            "COPY repo/ /opt/cooperbench/repo/\n"
            "COPY --chmod=0444 llama-cache.sh /etc/profile.d/cooperbench-llama.sh\n"
            "COPY llama-inputs/ /opt/cooperbench/llama-inputs/\n"
            "COPY --chmod=0444 prepare_llama_cache.py /opt/cooperbench/prepare_llama_cache.py\n"
            "RUN python3.11 /opt/cooperbench/prepare_llama_cache.py /opt/cooperbench/llama-inputs /opt/cooperbench/llama-cache\n"
            "ENV NLTK_DATA=/opt/cooperbench/llama-cache/nltk\n"
            "ENV TIKTOKEN_CACHE_DIR=/opt/cooperbench/llama-cache/tiktoken",
        ).replace(
            "ENV PYTHONPATH=/work/repo/src:/work/repo",
            "ENV PYTHONPATH=/work/repo/llama-index-core:/work/repo/src:/work/repo",
        ).replace(
            "python3.11 -m pip freeze --all)",
            "python3.11 -m pip freeze --all && cat /opt/cooperbench/llama-cache/sha256.txt)",
        ).replace("python3.11", "python3.10")
    if profile == "python312":
        # Keep install, package provenance, manifest and guest boot on the same
        # pinned interpreter; shell commands resolve the copied Python runtime.
        dockerfile = dockerfile.replace("python3.11", "python3.12")
    (context / "Dockerfile").write_text(dockerfile)
    if repo:
        if any(p.name == ".git" or p.is_symlink() for p in repo.rglob("*")):
            raise ValueError("baseline export must contain no Git history or symlinks")
        shutil.copytree(repo, context / "repo")
    else:
        (context / "repo").mkdir()
        (context / "repo" / "README.md").write_text("Transport fixture, not a benchmark task.\n")
    inputs = {
        str(p.relative_to(context)): sha(p) for p in sorted(context.rglob("*")) if p.is_file()
    }
    (output / "inputs.json").write_text(
        json.dumps({"base": base, "python_image": python_image, "go_image": go_image,
                    "node_image": node_image, "pnpm_version": pnpm_version,
                    "rust_image": rust_image,
                    "files": inputs}, indent=2) + "\n"
    )
    run(
        [
            "container",
            "build",
            "--platform",
            "linux/arm64",
            "--progress",
            "plain",
            "--build-arg",
            f"BASE={local_base_reference(base)}",
            *(["--build-arg", f"PYTHON_BASE={python_image}"] if python_image else []),
            *(["--build-arg", f"GO_BASE={go_image}"] if go_image else []),
            *(["--build-arg", f"NODE_BASE={node_image}"] if node_image else []),
            *(["--build-arg", f"RUST_BASE={rust_image}"] if rust_image else []),
            "--tag",
            tag,
            str(context),
        ],
        output / "build.log",
    )
    metadata = json.loads(run(["container", "image", "inspect", tag], output / "inspect.json"))
    variants = [
        v
        for v in metadata[0]["variants"]
        if v["platform"].get("os") == "linux" and v["platform"].get("architecture") == "arm64"
    ]
    if len(variants) != 1:
        raise RuntimeError("expected one arm64 image")
    manifest = variants[0]["digest"]
    # Temporary inspectors have unique names and --rm, never host mounts or secrets.
    for name, source in (
        ("launches.json", "/etc/openswarm/launches.json"),
        ("packages.txt", "/etc/openswarm/cooperbench-packages.txt"),
    ):
        run(
            [
                "container",
                "run",
                "--rm",
                "--network",
                "none",
                "--entrypoint",
                "/bin/cat",
                tag,
                source,
            ],
            output / name,
        )
    receipt = {
        "schema": "cooperbench-guest/1",
        "tag": tag,
        "manifest_digest": manifest,
        "index_digest": metadata[0]["configuration"]["descriptor"]["digest"],
        "inputs_sha256": sha(output / "inputs.json"),
        "launches_sha256": sha(output / "launches.json"),
        "packages_sha256": sha(output / "packages.txt"),
        "platform": "linux/arm64",
    }
    (output / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
    return receipt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", required=True)
    parser.add_argument("--assignments", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--repo", type=Path)
    parser.add_argument(
        "--profile", choices=("minimal", "jinja", "jinja-python311", "python311", "python312", "pillow-python311", "tiktoken-python311", "llama-python310", "go121", "go122", "node22"),
        default="minimal"
    )
    parser.add_argument("--python-image")
    parser.add_argument("--pytest-compat", action="store_true")
    parser.add_argument("--go-image")
    parser.add_argument("--python-requirements", type=Path)
    parser.add_argument("--node-image")
    parser.add_argument("--pnpm-version")
    parser.add_argument("--rust-image")
    parser.add_argument("--rust-lockfile", type=Path)
    parser.add_argument("--llama-cache", type=Path)
    args = parser.parse_args()
    print(
        json.dumps(
            build(
                args.base,
                args.assignments,
                args.output,
                args.tag,
                args.repo,
                args.profile,
                args.python_image,
                args.pytest_compat,
                args.go_image,
                args.python_requirements,
                args.node_image,
                args.pnpm_version,
                args.rust_image,
                args.rust_lockfile,
                args.llama_cache,
            ),
            indent=2,
        )
    )


if __name__ == "__main__":
    main()
