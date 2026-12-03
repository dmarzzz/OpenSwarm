"""One resumable CooperBench campaign on OpenSwarm: prepare, run, grade, report.

A campaign is one model, a set of admitted task pairs, a subset of the four
arms (solo100, no-comm, comm, solo200) and a repeat count. `prepare` freezes
the execution order and every run spec into a hashed declaration before any
image is built or any service starts. `run` executes the frozen order through
the pinned OpenSwarm binary, the recording gateway, the loopback budget guard
and the local archive service, validating every run and stopping on the first
invalid one with its evidence retained. `grade` passes only authenticated,
replay-verified patches to the pinned upstream scorer. `report` writes the
per-run export and descriptive arm summaries. Nothing here grades, scores or
retries on its own; a failed execution stays failed.

The campaign directory is the single evidence root. Every stage writes JSON
receipts there and refuses to overwrite one. Model spending is bounded by the
budget guard's ledger inside the campaign directory, never the historical
campaign ledger.
"""

from __future__ import annotations

import argparse
import csv
import datetime as dt
import hashlib
import json
import math
import os
import random
import re
import shutil
import signal
import statistics
import subprocess
import sys
import time
import tomllib
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(ROOT / "src" / "smithers"))

PINNED_BINARY = (
    ROOT / ".build/rust/0b9682c221c7b28014d725cf0a2a31d0fcffeee7/target/release/openswarm"
)
UPSTREAM = ROOT / ".runs/cooperbench-verification-20261024/upstream"
SDK_PYTHON = ROOT / ".venv-rust-sdk/bin/python"
# The guest client runs under the interpreter the task image's launch manifest
# names for its `python` row (build_image.py pins one per runtime profile). The
# spec's command template must name that same executable or the agent fails to
# start, so the interpreter is chosen per case profile and checked after a
# build against the image's recorded launches.json.
GUEST_PYTHON = {
    "python311": "/usr/local/bin/python3.11",
    "jinja-python311": "/usr/local/bin/python3.11",
    "pillow-python311": "/usr/local/bin/python3.11",
    "tiktoken-python311": "/usr/local/bin/python3.11",
    "jinja": "/usr/local/bin/python3.11",
    "python312": "/usr/local/bin/python3.12",
    "llama-python310": "/usr/local/bin/python3.10",
    "go121": "/usr/bin/python3.13",
    "go122": "/usr/bin/python3.13",
    "node22": "/usr/bin/python3.13",
    "minimal": "/usr/bin/python3.13",
}
GUEST_CLIENT = ["-IB", "/opt/cooperbench/guest_client.py"]
OUTPUT_LIMITS = (4096, 16384)
MIN_FREE_BYTES = 4 << 30
FIXTURE_MODEL = "cooperbench-fixture"
MODEL_ROUTES = {"/v1/responses", "/v1/chat/completions", "/v1/messages"}
RUN_NAME = re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]{0,31}\Z")
CAMPAIGN_NAME = re.compile(r"[a-z0-9][a-z0-9-]{0,11}\Z")

# Each arm fixes the agent count, the per-agent action allowance, the engine
# channel topology, which private task image it needs and the resource scale.
# solo200 matches the pair's aggregate CPU, memory and action opportunities.
ARMS = {
    "solo100": {"agents": 1, "actions": 100, "topology": "none", "image": "solo", "scale": 1},
    "solo200": {"agents": 1, "actions": 200, "topology": "none", "image": "solo", "scale": 2},
    "no-comm": {"agents": 2, "actions": 100, "topology": "none", "image": "no-comm", "scale": 1},
    "comm": {"agents": 2, "actions": 100, "topology": "all", "image": "comm", "scale": 1},
}
PAIRED_CONTRASTS = [
    ("solo100", "comm"),
    ("comm", "no-comm"),
    ("solo100", "no-comm"),
    ("solo200", "solo100"),
]


class CampaignError(ValueError):
    pass


# --- small shared helpers ---------------------------------------------------


def now() -> str:
    return dt.datetime.now(dt.timezone.utc).isoformat()


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for block in iter(lambda: stream.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def read_json(path: Path):
    return json.loads(Path(path).read_text())


def read_lines(path: Path) -> list:
    return [json.loads(line) for line in Path(path).read_text().splitlines() if line.strip()]


def write_new(path: Path, value) -> None:
    """Create a receipt exactly once; an existing file is evidence, never overwritten."""
    with Path(path).open("x") as stream:
        json.dump(value, stream, indent=2, sort_keys=False)
        stream.write("\n")


def write_state(path: Path, value) -> None:
    """Replace a progress file atomically so an interrupted write never corrupts it."""
    temporary = path.with_name(path.name + ".tmp")
    temporary.write_text(json.dumps(value, indent=2) + "\n")
    os.replace(temporary, path)


def pin(path: Path) -> dict:
    path = Path(path)
    return {"path": str(path), "sha256": sha256_file(path)}


def process_absent(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return True
    return False


def git_head() -> str:
    return subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()


def source_digest() -> str:
    import gate  # src/smithers

    return gate.source_digest()


def free_bytes() -> int:
    return shutil.disk_usage(ROOT).free


def require_disk_headroom(action: str) -> None:
    """Refuse image builds and loads when the disk could not hold their layers."""
    free = free_bytes()
    if free < MIN_FREE_BYTES:
        raise CampaignError(
            f"refusing to {action}: {free / (1 << 30):.2f} GiB free, below the 4 GiB floor"
        )


# --- manifest ----------------------------------------------------------------


def load_manifest(path: Path) -> dict:
    """Validate a campaign manifest; every field that reaches a run spec is checked here."""
    manifest = read_json(path)
    if manifest.get("schema") != "cooperbench-campaign/1":
        raise CampaignError("manifest schema must be cooperbench-campaign/1")
    name = manifest.get("campaign")
    if not isinstance(name, str) or not CAMPAIGN_NAME.fullmatch(name):
        raise CampaignError("campaign must be 1-12 lowercase letters, digits or dashes")
    model = manifest.get("model")
    if not isinstance(model, str) or not 0 < len(model) <= 128 or not model.isascii():
        raise CampaignError("model must be a short ASCII model identifier")
    if any(not c.isprintable() or c.isspace() for c in model):
        raise CampaignError("model must not contain spaces or control characters")
    fixture = manifest.get("fixture")
    if fixture is not None and (not isinstance(fixture, str) or model != FIXTURE_MODEL):
        raise CampaignError("fixture needs a scenario name and the cooperbench-fixture model")
    if fixture is None and model == FIXTURE_MODEL:
        raise CampaignError("the fixture model requires a fixture scenario")
    if manifest.get("max_output_tokens") not in OUTPUT_LIMITS:
        raise CampaignError("max_output_tokens must be 4096 or 16384")
    ceiling = manifest.get("ceiling_cents")
    if fixture is None and (type(ceiling) is not int or not 0 < ceiling <= 5000):
        raise CampaignError("ceiling_cents must be between 1 and 5000")
    key_file = manifest.get("key_file")
    if fixture is None and (not isinstance(key_file, str) or not Path(key_file).is_file()):
        raise CampaignError("key_file must name an existing provider key file")
    arms = manifest.get("arms")
    if (
        not isinstance(arms, list)
        or not arms
        or len(set(arms)) != len(arms)
        or any(arm not in ARMS for arm in arms)
    ):
        raise CampaignError(f"arms must be a non-empty unique subset of {sorted(ARMS)}")
    repeats = manifest.get("repeats")
    if type(repeats) is not int or not 1 <= repeats <= 100:
        raise CampaignError("repeats must be an integer from 1 to 100")
    if type(manifest.get("seed")) is not int:
        raise CampaignError("seed must be an integer")
    effort = manifest.get("reasoning_effort", "")
    if effort not in ("", "low", "medium", "high"):
        raise CampaignError("reasoning_effort must be empty, low, medium or high")
    for key, default, low, high in (
        ("duration_s", 1800, 60, 7200),
        ("episode_timeout_s", 1800, 60, 7200),
        ("cpus", 1, 1, 8),
        ("memory_mib", 8192, 1024, 65536),
        ("guard_port", 64351, 1024, 65535),
        ("archive_port", 64352, 1024, 65535),
        ("fixture_port", 64353, 1024, 65535),
    ):
        value = manifest.setdefault(key, default)
        if type(value) is not int or not low <= value <= high:
            raise CampaignError(f"{key} must be an integer between {low} and {high}")
    if len({manifest["guard_port"], manifest["archive_port"], manifest["fixture_port"]}) != 3:
        raise CampaignError("guard, archive and fixture ports must differ")
    manifest.setdefault("archive_token", "cooperbench-local-fixture-token")
    manifest.setdefault("binary", str(PINNED_BINARY))
    if not Path(manifest["binary"]).is_file():
        raise CampaignError("binary must name the pinned openswarm executable")
    needed_images = {ARMS[arm]["image"] for arm in arms}
    cases = manifest.get("cases")
    if not isinstance(cases, list) or not cases:
        raise CampaignError("cases must be a non-empty list")
    seen = set()
    for case in cases:
        validate_case(case, needed_images)
        if case["index"] in seen:
            raise CampaignError(f"duplicate case index {case['index']}")
        seen.add(case["index"])
    return manifest


def validate_case(case: dict, needed_images: set) -> None:
    if type(case.get("index")) is not int or case["index"] < 0:
        raise CampaignError("case index must be a non-negative integer")
    for key in ("repo", "profile", "admission_receipt"):
        if not isinstance(case.get(key), str) or not case[key]:
            raise CampaignError(f"case {case.get('index')}: {key} must be a non-empty string")
    if type(case.get("task")) is not int:
        raise CampaignError(f"case {case['index']}: task must be an integer")
    if not isinstance(case.get("base"), str) or not re.fullmatch(r"[0-9a-f]{40}", case["base"]):
        raise CampaignError(f"case {case['index']}: base must be a 40-hex commit")
    features = case.get("features")
    if (
        not isinstance(features, list)
        or len(features) != 2
        or any(type(f) is not int for f in features)
        or features[0] == features[1]
    ):
        raise CampaignError(f"case {case['index']}: features must be two distinct integers")
    receipt = ROOT / case["admission_receipt"]
    if not receipt.is_file():
        raise CampaignError(f"case {case['index']}: admission receipt missing")
    admission = read_json(receipt)
    expected = {"repo": case["repo"], "task": case["task"], "features": features, "base": case["base"]}
    if not admission.get("passed") or admission.get("task") != expected:
        raise CampaignError(f"case {case['index']}: admission receipt does not admit this task")
    images = case.get("images")
    if not isinstance(images, dict) or not needed_images <= set(images):
        raise CampaignError(f"case {case['index']}: images must cover {sorted(needed_images)}")
    for kind in needed_images:
        validate_image(case["index"], kind, images[kind])


def validate_image(index: int, kind: str, image: dict) -> None:
    if not isinstance(image, dict) or not isinstance(image.get("tag"), str):
        raise CampaignError(f"case {index} {kind}: image needs a tag")
    if image.get("kind") == "oci-tar":
        for key in ("path", "manifest_digest", "index_digest"):
            if not isinstance(image.get(key), str) or not image[key]:
                raise CampaignError(f"case {index} {kind}: oci-tar image needs {key}")
        if not Path(image["path"]).is_file():
            raise CampaignError(f"case {index} {kind}: image archive missing")
    elif image.get("kind") == "build":
        args = image.get("args")
        if not isinstance(args, list) or not args or any(not isinstance(a, str) for a in args):
            raise CampaignError(f"case {index} {kind}: build image needs an argument list")
        if "--tag" not in args or args[args.index("--tag") + 1] != image["tag"]:
            raise CampaignError(f"case {index} {kind}: build arguments must carry the same tag")
        if "--output" not in args or not isinstance(image.get("output"), str):
            raise CampaignError(f"case {index} {kind}: build image needs output and --output")
        if args[args.index("--output") + 1] != image["output"]:
            raise CampaignError(f"case {index} {kind}: build output must match --output")
    else:
        raise CampaignError(f"case {index} {kind}: image kind must be oci-tar or build")


# --- order and specs -----------------------------------------------------------


def frozen_order(manifest: dict) -> list:
    """Seeded shuffle of (case, repeat) blocks, then of the arms inside each block.

    The order is a pure function of the manifest, so a re-prepared manifest with
    the same seed reproduces it and a changed seed cannot be chosen by outcome.
    """
    rng = random.Random(manifest["seed"])
    blocks = [(case["index"], repeat) for repeat in range(1, manifest["repeats"] + 1) for case in manifest["cases"]]
    rng.shuffle(blocks)
    executions = []
    for index, repeat in blocks:
        arms = list(manifest["arms"])
        rng.shuffle(arms)
        for arm in arms:
            executions.append({"order": len(executions), "index": index, "arm": arm, "repeat": repeat})
    return executions


def run_name(manifest: dict, execution: dict) -> str:
    name = f"cb-{manifest['campaign']}-{execution['order']:03d}-{execution['index']:02d}-{execution['arm']}"
    if not RUN_NAME.fullmatch(name):
        raise CampaignError(f"run name {name!r} is invalid or too long")
    return name


def toml_string(value: str) -> str:
    return json.dumps(value)


def render_spec(manifest: dict, case: dict, execution: dict) -> str:
    """Render one run spec. Only the arm and the case change between executions."""
    arm = ARMS[execution["arm"]]
    image = case["images"][arm["image"]]
    if case["profile"] not in GUEST_PYTHON:
        raise CampaignError(f"case {case['index']}: no guest interpreter known for profile {case['profile']!r}")
    command = [GUEST_PYTHON[case["profile"]]] + GUEST_CLIENT + [
        "--agent", "{agent}", "--model", "{model}", "--mode", "coding",
        "--max-actions", str(arm["actions"]),
        "--max-output-tokens", str(manifest["max_output_tokens"]),
    ]
    if manifest.get("reasoning_effort"):
        command += ["--reasoning-effort", manifest["reasoning_effort"]]
    fixture = manifest.get("fixture") is not None
    upstream = f"http://127.0.0.1:{manifest['fixture_port'] if fixture else manifest['guard_port']}"
    key_file = manifest["key_file"] if not fixture else manifest["fixture_key_file"]
    lines = [
        f"name = {toml_string(run_name(manifest, execution))}",
        "[world]",
        'name = "cooperbench"',
        f"seed = {manifest['seed']}",
        f"duration_s = {manifest['duration_s']}",
        f'channels = {{ topology = {toml_string(arm["topology"])}, public = false, messageBudget = 100, maxChars = 1000, inbox = 100 }}',
        "state = true",
        "state_every = 1",
        "[agents]",
        f"count = {arm['agents']}",
        'client = "command"',
        f"model = {toml_string(manifest['model'])}",
        "command = [" + ", ".join(toml_string(part) for part in command) + "]",
        'command_row = "python"',
        "episodes = 1",
        f"episode_timeout_s = {manifest['episode_timeout_s']}",
        "[sandbox]",
        'kind = "apple"',
        f"image = {toml_string(image['tag'])}",
        f"cpus = {manifest['cpus'] * arm['scale']}",
        f"memory_mib = {manifest['memory_mib'] * arm['scale']}",
        f"start_parallel = {arm['agents']}",
        "[gateway]",
        'mode = "upstream"',
        f"upstream = {toml_string(upstream)}",
        f"key_file = {toml_string(key_file)}",
        f"models = [{toml_string(manifest['model'])}]",
        "record_bodies = true",
        f"max_output_tokens = {manifest['max_output_tokens']}",
        "[archive]",
        "enabled = true",
        f"url = {toml_string(f'http://127.0.0.1:{manifest['archive_port']}/v1')}",
        "bodies = true",
    ]
    text = "\n".join(lines) + "\n"
    parsed = tomllib.loads(text)
    if parsed["agents"]["count"] != arm["agents"] or parsed["sandbox"]["image"] != image["tag"]:
        raise CampaignError("rendered spec does not round-trip")
    return text


# --- prepare -----------------------------------------------------------------------


def prepare(manifest_path: Path, out: Path) -> dict:
    out = out.resolve()
    if out.exists():
        raise CampaignError(f"campaign directory already exists: {out}")
    manifest = load_manifest(manifest_path)
    out.mkdir(parents=True)
    (out / "specs").mkdir()
    if manifest.get("fixture") is not None:
        key = out / "fixture.key"
        key.write_text("cooperbench-fixture-" + hashlib.sha256(str(out).encode()).hexdigest()[:24])
        key.chmod(0o600)
        manifest["fixture_key_file"] = str(key)
    cases = {case["index"]: case for case in manifest["cases"]}
    executions = []
    for execution in frozen_order(manifest):
        case = cases[execution["index"]]
        spec = out / "specs" / f"{execution['order']:03d}-{execution['index']:02d}-{execution['arm']}.toml"
        spec.write_text(render_spec(manifest, case, execution))
        image = case["images"][ARMS[execution["arm"]]["image"]]
        executions.append({
            **execution,
            "run_name": run_name(manifest, execution),
            "spec": str(spec),
            "spec_sha256": sha256_file(spec),
            "image": image,
        })
    shutil.copyfile(manifest_path, out / "manifest.json")
    declaration = {
        "schema": "cooperbench-campaign-declaration/1",
        "frozen_at": now(),
        "campaign": manifest["campaign"],
        "model": manifest["model"],
        "fixture": manifest.get("fixture"),
        "manifest": pin(out / "manifest.json"),
        "resolved_manifest": manifest,
        "binary": pin(manifest["binary"]),
        "source_sha256": source_digest(),
        "git_head": git_head(),
        "producer": pin(Path(__file__)),
        "helpers": {
            name: pin(HERE / name)
            for name in ("guest_client.py", "build_image.py", "campaign_grader.py", "submissions.py",
                         "audit_calls.py", "execution_check.py", "archive_check.py")
        },
        "admissions": {str(case["index"]): pin(ROOT / case["admission_receipt"]) for case in manifest["cases"]},
        "executions": executions,
        "counts": {
            "cases": len(manifest["cases"]),
            "arms": len(manifest["arms"]),
            "repeats": manifest["repeats"],
            "executions": len(executions),
        },
        "scope": "Frozen order and specs only. No image was built, no service started, no model called.",
    }
    write_new(out / "declaration.json", declaration)
    return declaration


# --- services ------------------------------------------------------------------------


class Service:
    """A loopback helper process with a readiness handshake and a recorded stop."""

    def __init__(self, name: str, args: list, log: Path, env: dict):
        self.name, self.args, self.log, self.env = name, args, log, env
        self.process = None

    def start(self, ready) -> dict:
        with self.log.open("ab") as stream:
            self.process = subprocess.Popen(self.args, stdout=stream, stderr=subprocess.STDOUT, env=self.env)
        deadline = time.monotonic() + 20
        while True:
            value = ready()
            if value is not None:
                return {"name": self.name, "pid": self.process.pid, "started_at": now(), **value}
            if self.process.poll() is not None or time.monotonic() > deadline:
                raise CampaignError(f"{self.name} did not become ready; see {self.log}")
            time.sleep(0.1)

    def stop(self) -> dict:
        if self.process is None:
            return {"name": self.name, "started": False, "absent": True}
        if self.process.poll() is None:
            self.process.send_signal(signal.SIGTERM)
        try:
            self.process.wait(timeout=20)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait(timeout=10)
        return {"name": self.name, "pid": self.process.pid, "absent": process_absent(self.process.pid), "stopped_at": now()}


def first_json_line(log: Path):
    if not log.exists() or not log.stat().st_size:
        return None
    line = log.read_text().splitlines()[0]
    try:
        return json.loads(line)
    except json.JSONDecodeError:
        return None


def run_environment(manifest: dict) -> dict:
    env = dict(os.environ)
    env.update(
        OPENSWARM_DEV_ROOT=str(ROOT / "src/rust"),
        OPENSWARM_PYTHON=str(SDK_PYTHON),
        UV_CACHE_DIR=str(ROOT / ".build/uv"),
        UV_PROJECT_ENVIRONMENT=str(ROOT / ".venv-rust-sdk"),
        PYTHONDONTWRITEBYTECODE="1",
        OPENSWARM_ARCHIVE_TOKEN=manifest["archive_token"],
    )
    return env


def start_archive(campaign: Path, manifest: dict, env: dict, launch: int) -> Service:
    state = campaign / "archive"
    state.mkdir(exist_ok=True)
    log = campaign / f"archive-service-{launch:02d}.log"
    service = Service(
        "archive",
        [str(SDK_PYTHON), "-B", str(ROOT / "tests/archive_stub.py"), "--state", str(state),
         "--token", manifest["archive_token"], "--port", str(manifest["archive_port"])],
        log, env,
    )
    ready = service.start(lambda: first_json_line(log))
    if ready.get("port") != manifest["archive_port"]:
        service.stop()
        raise CampaignError("archive service bound an unexpected port")
    return service


def start_guard(campaign: Path, manifest: dict, env: dict, launch: int) -> Service:
    ready_file = campaign / f"guard-ready-{launch:02d}.json"
    if ready_file.exists():
        raise CampaignError("guard ready receipt already exists for this launch")
    service = Service(
        "guard",
        [str(SDK_PYTHON), "-B", str(HERE / "budget_guard.py"), "--ledger", str(campaign / "model-budget.sqlite3"),
         "--port", str(manifest["guard_port"]), "--ready", str(ready_file), "--model", manifest["model"],
         "--max-output-tokens", str(manifest["max_output_tokens"]), "--ceiling-cents", str(manifest["ceiling_cents"]),
         "--slots", str(guard_slots(manifest))],
        campaign / f"guard-{launch:02d}.log", env,
    )
    ready = service.start(lambda: read_json(ready_file) if ready_file.exists() else None)
    if (ready["policy"]["model"] != manifest["model"] or ready["url"] != f"http://127.0.0.1:{manifest['guard_port']}"
            or ready.get("slots") != guard_slots(manifest)):
        service.stop()
        raise CampaignError("guard policy or port differs from the frozen manifest")
    return service


def start_fixture(campaign: Path, manifest: dict, env: dict, launch: int) -> Service:
    log = campaign / f"fixture-provider-{launch:02d}.log"
    service = Service(
        "fixture",
        [str(SDK_PYTHON), "-B", str(HERE / "fixture_provider.py"), "--scenario", manifest["fixture"],
         "--port", str(manifest["fixture_port"])],
        log, env,
    )
    ready = service.start(lambda: first_json_line(log))
    if ready.get("url") != f"http://127.0.0.1:{manifest['fixture_port']}":
        service.stop()
        raise CampaignError("fixture provider bound an unexpected port")
    return service


# --- images ----------------------------------------------------------------------------


def image_inspect(tag: str):
    result = subprocess.run(["container", "image", "inspect", tag], capture_output=True, text=True)
    if result.returncode:
        if "not found" not in result.stderr:
            raise CampaignError(f"container image inspect failed for {tag}: {result.stderr[:200]}")
        return None
    return json.loads(result.stdout)[0]


def image_digests(inspected: dict) -> tuple:
    index = inspected["configuration"]["descriptor"]["digest"]
    manifests = [variant["digest"] for variant in inspected["variants"]]
    return index, manifests


def check_guest_interpreter(execution: dict) -> None:
    """A built image records its launch rows; the spec's interpreter must be that python."""
    output = execution["image"].get("output")
    if not output:
        return  # an OCI tar carries no build output; the profile map is the pin
    launches = Path(output) / "launches.json"
    if not launches.is_file():
        return
    # The receipt is one JSON line followed by the container CLI's progress lines.
    recorded = json.loads(launches.read_text().splitlines()[0])["rows"]["python"]["path"]
    spec = tomllib.loads(Path(execution["spec"]).read_text())
    if spec["agents"]["command"][0] != recorded:
        raise CampaignError(
            f"spec interpreter {spec['agents']['command'][0]} differs from the image's python row {recorded}"
        )


def ensure_image(campaign: Path, image: dict, log: Path) -> dict:
    """Make the frozen image present and return its verified digests.

    An OCI tar is loaded as recorded; a build recipe is run once (its output
    directory is a receipt) and later executions reuse the tag after checking
    the inspected digests against the receipt.
    """
    inspected = image_inspect(image["tag"])
    if image["kind"] == "oci-tar":
        expected = {"manifest_digest": image["manifest_digest"], "index_digest": image["index_digest"], "receipt": image["path"]}
        if inspected is None:
            require_disk_headroom(f"load {image['tag']}")
            with log.open("ab") as stream:
                subprocess.run(["container", "image", "load", "--input", image["path"]], stdout=stream,
                               stderr=subprocess.STDOUT, check=True, timeout=900)
            inspected = image_inspect(image["tag"])
    else:
        output = Path(image["output"])
        if not (output / "receipt.json").is_file():
            if output.exists():
                raise CampaignError(f"incomplete image build output retained at {output}; remove it by hand")
            require_disk_headroom(f"build {image['tag']}")
            with log.open("ab") as stream:
                code = subprocess.run(image["args"], stdout=stream, stderr=subprocess.STDOUT, timeout=2400).returncode
            if code:
                raise CampaignError(f"image build failed for {image['tag']}; log {log}")
            inspected = image_inspect(image["tag"])
        receipt_path = output / "receipt.json"
        if inspected is None:
            # Built before and since deleted from the store (a finished campaign deletes its
            # images): rebuild from the same frozen arguments into a dated sibling directory.
            # The rebuilt receipt, not the first one, is the record the run is checked against.
            require_disk_headroom(f"rebuild {image['tag']}")
            rebuilt = output.with_name(output.name + f"-rebuild-{int(time.time())}")
            args = list(image["args"])
            args[args.index("--output") + 1] = str(rebuilt)
            with log.open("ab") as stream:
                code = subprocess.run(args, stdout=stream, stderr=subprocess.STDOUT, timeout=2400).returncode
            if code:
                raise CampaignError(f"image rebuild failed for {image['tag']}; log {log}")
            inspected = image_inspect(image["tag"])
            receipt_path = rebuilt / "receipt.json"
        receipt = read_json(receipt_path)
        if receipt["tag"] != image["tag"]:
            raise CampaignError("image receipt tag differs from the frozen recipe")
        expected = {"manifest_digest": receipt["manifest_digest"], "index_digest": receipt["index_digest"],
                    "receipt": str(receipt_path)}
    index, manifests = image_digests(inspected)
    if index != expected["index_digest"] or expected["manifest_digest"] not in manifests:
        raise CampaignError(f"image {image['tag']} digests differ from the frozen record")
    return expected


def delete_image(tag: str) -> dict:
    live = json.loads(subprocess.check_output(["container", "list", "--all", "--format", "json"]))
    if any(c["configuration"]["image"]["reference"] == tag for c in live):
        raise CampaignError(f"image {tag} still has a container")
    deleted = subprocess.run(["container", "image", "delete", tag], capture_output=True, text=True)
    if deleted.returncode:
        raise CampaignError(f"image delete failed for {tag}: {deleted.stderr[:200]}")
    return {"tag": tag, "absent": image_inspect(tag) is None}


# --- build -----------------------------------------------------------------------------------


def image_receipt_name(tag: str) -> str:
    return "image-" + tag.replace(":", "-").replace("/", "-")


def build_campaign(campaign: Path) -> dict:
    """Make every image the campaign needs present in the local store, one receipt per image.

    Resumable: an image whose receipt exists and which still inspects with the
    recorded digests is skipped. `run` later loads or builds only what is missing.
    """
    campaign, declaration, _ = load_campaign(campaign)
    receipts_path = campaign / "images.json"
    receipts = read_json(receipts_path) if receipts_path.exists() else {"schema": "cooperbench-campaign-images/1", "images": {}}
    images = {}
    for execution in declaration["executions"]:
        images.setdefault(execution["image"]["tag"], execution["image"])
    for tag, image in images.items():
        known = receipts["images"].get(tag)
        inspected = image_inspect(tag)
        if known and inspected is not None:
            index, manifests = image_digests(inspected)
            if index == known["index_digest"] and known["manifest_digest"] in manifests:
                continue
        print(f"IMAGE {tag}", flush=True)
        digests = ensure_image(campaign, image, campaign / (image_receipt_name(tag) + ".log"))
        receipts["images"][tag] = {"kind": image["kind"], "at": now(), **digests}
        write_state(receipts_path, receipts)
    receipts["complete"] = set(images) <= set(receipts["images"])
    write_state(receipts_path, receipts)
    return receipts


# --- run -------------------------------------------------------------------------------------


def load_campaign(campaign: Path) -> tuple:
    campaign = campaign.resolve()
    declaration = read_json(campaign / "declaration.json")
    manifest = declaration["resolved_manifest"]
    if sha256_file(campaign / "manifest.json") != declaration["manifest"]["sha256"]:
        raise CampaignError("manifest changed after the declaration was frozen")
    for execution in declaration["executions"]:
        if sha256_file(execution["spec"]) != execution["spec_sha256"]:
            raise CampaignError(f"spec changed after freezing: {execution['spec']}")
    if sha256_file(manifest["binary"]) != declaration["binary"]["sha256"]:
        raise CampaignError("pinned binary changed after freezing")
    return campaign, declaration, manifest


def progress_path(campaign: Path) -> Path:
    return campaign / "progress.json"


def load_progress(campaign: Path) -> dict:
    path = progress_path(campaign)
    if path.exists():
        return read_json(path)
    return {"schema": "cooperbench-campaign-progress/1", "executions": [], "launches": [], "images_deleted": [], "failure": None}


def ledger_charged(ledger: Path) -> int:
    import sqlite3

    if not ledger.exists():
        return 0
    with sqlite3.connect(ledger.resolve().as_uri() + "?mode=ro", uri=True) as db:
        reserved = db.execute("SELECT COUNT(*) FROM calls WHERE status='reserved'").fetchone()[0]
        if reserved:
            raise CampaignError("ledger has in-flight reservations")
        return db.execute("SELECT COALESCE(SUM(charged),0) FROM calls").fetchone()[0]


def provider_usage(bodies: list) -> dict:
    """Provider identity and billed cost as reported in response bodies (OpenRouter fields)."""
    providers = sorted({body["responseBody"].get("provider") for body in bodies if body["responseBody"].get("provider")})
    costs = [body["responseBody"].get("usage", {}).get("cost") for body in bodies]
    known = [cost for cost in costs if isinstance(cost, (int, float))]
    return {
        "providers": providers,
        "provider_cost_nano_usd": int(round(sum(known) * 1e9)) if known else None,
        "provider_cost_reported_calls": len(known),
    }


def launch_run(binary: Path, spec: Path, runs_root: Path, log: Path, env: dict, deadline_s: int, lock=None) -> tuple:
    """Start one run and return its new directory; the run id is the one directory that appeared.

    With concurrent launches the directory is identified from the controller's
    own log line instead of a directory diff, so two runs never claim each other.
    """
    import contextlib

    with lock if lock is not None else contextlib.nullcontext():
        before = set(runs_root.iterdir())
        with log.open("xb") as stream:
            process = subprocess.Popen([str(binary), "run", str(spec), "--runs", str(runs_root)],
                                       stdout=stream, stderr=subprocess.STDOUT, env=env)
        deadline = time.monotonic() + 60
        while len(set(runs_root.iterdir()) - before) != 1:
            if process.poll() is not None or time.monotonic() > deadline:
                raise CampaignError("run directory did not appear after launch")
            time.sleep(0.2)
        run = (set(runs_root.iterdir()) - before).pop()
    with log.open("ab"):
        try:
            code = process.wait(timeout=deadline_s)
        except subprocess.TimeoutExpired:
            process.send_signal(signal.SIGINT)
            process.wait(timeout=180)
            raise CampaignError("run exceeded its wall-clock deadline; interrupted and retained")
    return run, code


def validate_run(run: Path, code: int, execution: dict, manifest: dict, declaration: dict, extracted: dict, image: dict) -> dict:
    """Every claim about a run is checked here before it counts as valid."""
    from execution_check import validate

    manifest_json = read_json(run / "manifest.json")
    bodies = read_lines(run / "bodies.jsonl")
    facts = read_lines(run / "facts.jsonl")
    validate(bodies, facts, extracted["submissions"], execution["arm"], manifest["model"])
    if code != 0 or not manifest_json["outcome"]["ok"] or manifest_json["stopErrors"]:
        raise CampaignError("run outcome is not ok")
    if manifest_json["sandbox"]["image"]["digest"] != image["manifest_digest"]:
        raise CampaignError("run used an image digest other than the frozen one")
    if manifest_json["binaries"]["openswarm"]["sha256"] != "sha256:" + declaration["binary"]["sha256"]:
        raise CampaignError("run used a binary other than the pinned one")
    if manifest.get("reasoning_effort"):
        if any(body["requestBody"].get("reasoning_effort") != manifest["reasoning_effort"] for body in bodies):
            raise CampaignError("a request carried a reasoning effort other than the frozen one")
    elif any("reasoning_effort" in body["requestBody"] for body in bodies):
        raise CampaignError("a request carried a reasoning effort although none was frozen")
    cleanup = []
    for stop in manifest_json["stops"]:
        probe = subprocess.run(["container", "inspect", stop["sandbox"]], capture_output=True, text=True)
        if not probe.returncode or "not found" not in probe.stderr:
            raise CampaignError(f"sandbox still present: {stop['sandbox']}")
        cleanup.append({"sandbox": stop["sandbox"], "absent": True})
    services = read_lines(run / "services.jsonl")
    hosts = [{"service": s["svc"], "pid": s["pid"], "absent": process_absent(s["pid"])} for s in services if s["state"] == "up"]
    if not hosts or not all(h["absent"] for h in hosts):
        raise CampaignError("a run host service is still alive")
    return {
        "rid": manifest_json["rid"],
        "calls": len(bodies),
        "wall_ms": manifest_json["wallMs"],
        "sandbox_cleanup": cleanup,
        "host_cleanup": hosts,
        "manifest_sha256": sha256_file(run / "manifest.json"),
        **provider_usage(bodies),
    }


def guard_slots(manifest: dict) -> int:
    """Provider calls the campaign's guard admits at once (`guard_slots`, default 2)."""
    slots = manifest.get("guard_slots", 2)
    if type(slots) is not int or not 1 <= slots <= 8:
        raise CampaignError("guard_slots must be an integer from 1 to 8")
    return slots


def guard_concurrency_limit(manifest: dict, pending: list, parallel: int) -> None:
    """The budget guard admits `guard_slots` provider calls at once; more would be refused as 429.

    A refused call makes its run invalid, so the campaign refuses a parallelism
    that could exceed the guard's slots instead of producing invalid evidence.
    """
    if parallel < 1:
        raise CampaignError("parallel must be at least 1")
    if manifest.get("fixture") is not None or parallel == 1:
        return
    widest = max(ARMS[e["arm"]]["agents"] for e in pending) if pending else 1
    slots = guard_slots(manifest)
    if parallel * widest > slots:
        raise CampaignError(
            f"parallel {parallel} with {widest}-agent runs could place {parallel * widest} provider calls in flight; "
            f"the budget guard admits {slots} (manifest guard_slots)"
        )


def execute_one(context: dict, execution: dict) -> dict:
    """Image, launch, extraction, validation and archive readback for one execution."""
    campaign, manifest, declaration = context["campaign"], context["manifest"], context["declaration"]
    from archive_check import verify_archive
    from submissions import extract

    order = execution["order"]
    tag = execution["image"]["tag"]
    with context["image_lock"]:
        image = ensure_image(campaign, execution["image"], campaign / f"image-{tag.replace(':', '-').replace('/', '-')}.log")
    check_guest_interpreter(execution)
    started = now()
    print(f"RUN {order:03d} case {execution['index']} {execution['arm']} repeat {execution['repeat']}", flush=True)
    run, code = launch_run(Path(manifest["binary"]), Path(execution["spec"]), campaign / "runs",
                           campaign / f"run-{order:03d}.log", context["env"], manifest["duration_s"] + 600, context["launch_lock"])
    entry = {**{k: execution[k] for k in ("order", "index", "arm", "repeat", "run_name")},
             "run": str(run), "started_at": started, "valid": False}
    context["record_entry"](entry)
    extracted_dir = campaign / "extracted" / f"{order:03d}"
    if extracted_dir.exists():
        shutil.move(str(extracted_dir), str(campaign / "extracted" / f"{order:03d}-failed-{int(time.time())}"))
    extracted = extract(run, Path(manifest["binary"]), extracted_dir)
    checks = validate_run(run, code, execution, manifest, declaration, extracted, image)
    archive_result = verify_archive(run, campaign / "archive" / "store")
    entry.update({
        "finished_at": now(), "valid": True, "returncode": code,
        "cost_nano_usd": 0 if manifest.get("fixture") is not None else None,
        "extracted": str(extracted_dir),
        "patches": {agent: {"path": str(extracted_dir / f"{agent}.patch"), "sha256": row["sha256"]}
                    for agent, row in extracted["submissions"].items() if row["status"] == "submitted"},
        "replay": extracted["replay"], "archive": archive_result, "image": {"tag": tag, **image}, **checks,
    })
    context["record_entry"](entry)
    print(f"VALID {order:03d} rid {entry['rid']} calls {entry['calls']}", flush=True)
    return entry


def attribute_costs(campaign: Path, progress: dict, ledger: Path, name: str) -> dict:
    """One audit over every valid run binds each ledger charge to a run; costs come from it."""
    from audit_calls import audit

    valid = [e for e in progress["executions"] if e["valid"]]
    audited = audit([Path(e["run"]) for e in valid], ledger)
    if audited["charged_upper_bound_nano_usd"] != ledger_charged(ledger):
        raise CampaignError("audit total differs from the ledger")
    per_run = {}
    for call in audited["calls"]:
        per_run[call["run"]] = per_run.get(call["run"], 0) + call["charged_nano_usd"]
    for entry in valid:
        entry["cost_nano_usd"] = per_run.get(entry["run"], 0)
    write_new(campaign / f"audit-{name}.json", audited)
    return audited


def parse_deadline(text):
    if text is None:
        return None
    value = dt.datetime.fromisoformat(text.replace("Z", "+00:00"))
    if value.tzinfo is None:
        raise CampaignError("deadline must carry a UTC offset, for example 2026-10-29T03:00:00Z")
    return value.astimezone(dt.timezone.utc)


def run_campaign(campaign: Path, allow_source_drift: bool = False, parallel: int = 1, deadline=None) -> dict:
    import threading
    from concurrent.futures import FIRST_COMPLETED, ThreadPoolExecutor, wait

    campaign, declaration, manifest = load_campaign(campaign)
    fixture = manifest.get("fixture") is not None
    progress = load_progress(campaign)
    if progress["failure"] and not progress.get("resumed_after_failure"):
        # A failed campaign stays failed; resuming needs an explicit decision recorded in the receipt.
        raise CampaignError("campaign recorded a failure; add resumed_after_failure to progress.json to continue")
    digest = source_digest()
    drift = digest != declaration["source_sha256"]
    if drift and not allow_source_drift:
        raise CampaignError("source tree changed since the declaration; re-prepare or pass --allow-source-drift")
    # An execution marked `abandoned` by hand (a recorded invalid run that the
    # declared policy forbids retrying) is skipped; its block stays incomplete.
    done = {entry["order"] for entry in progress["executions"] if entry["valid"] or entry.get("abandoned")}
    pending = [e for e in declaration["executions"] if e["order"] not in done]
    guard_concurrency_limit(manifest, pending, parallel)
    launch = len(progress["launches"]) + 1
    env = run_environment(manifest)
    (campaign / "runs").mkdir(exist_ok=True)
    ledger = campaign / "model-budget.sqlite3"
    state_lock = threading.Lock()
    services = []
    deadline = parse_deadline(deadline)
    record = {"launch": launch, "started_at": now(), "source_sha256": digest, "source_drift": drift,
              "parallel": parallel, "pending": len(pending), "deadline": deadline.isoformat() if deadline else None,
              "stopped_by": None, "services": [], "stopped": []}
    progress["launches"].append(record)
    progress["stopped_by"] = None
    write_state(progress_path(campaign), progress)

    def record_entry(entry):
        with state_lock:
            progress["executions"] = [e for e in progress["executions"] if e["order"] != entry["order"]] + [entry]
            progress["executions"].sort(key=lambda e: e["order"])
            write_state(progress_path(campaign), progress)

    context = {"campaign": campaign, "manifest": manifest, "declaration": declaration, "env": env,
               "image_lock": threading.Lock(), "launch_lock": threading.Lock(), "record_entry": record_entry}
    in_flight = {}
    try:
        archive = start_archive(campaign, manifest, env, launch)
        services.append(archive)
        provider = start_fixture(campaign, manifest, env, launch) if fixture else start_guard(campaign, manifest, env, launch)
        services.append(provider)
        record["services"] = [{"name": s.name, "pid": s.process.pid} for s in services]
        write_state(progress_path(campaign), progress)
        with ThreadPoolExecutor(max_workers=parallel) as pool:
            queue = list(pending)
            failure = None
            while queue or in_flight:
                if queue and deadline is not None and dt.datetime.now(dt.timezone.utc) >= deadline and record["stopped_by"] is None:
                    # No new execution after the deadline; the ones in flight finish and are validated.
                    record["stopped_by"] = progress["stopped_by"] = "deadline"
                    record["not_started"] = [e["order"] for e in queue]
                    queue = []
                    write_state(progress_path(campaign), progress)
                while queue and len(in_flight) < parallel and failure is None:
                    execution = queue.pop(0)
                    in_flight[pool.submit(execute_one, context, execution)] = execution
                if not in_flight:
                    break
                finished, _ = wait(list(in_flight), return_when=FIRST_COMPLETED)
                for future in finished:
                    execution = in_flight.pop(future)
                    try:
                        future.result()
                    except BaseException as error:  # noqa: BLE001 - the first failure stops the campaign
                        failure = failure or error
                        continue
                    if parallel == 1 and not fixture:
                        with state_lock:
                            attribute_costs(campaign, progress, ledger, f"{execution['order']:03d}")
                            write_state(progress_path(campaign), progress)
                    tag = execution["image"]["tag"]
                    still_needed = any(e["image"]["tag"] == tag for e in queue) or any(e["image"]["tag"] == tag for e in in_flight.values())
                    if not still_needed and failure is None:
                        with state_lock:
                            progress["images_deleted"].append(delete_image(tag))
                            write_state(progress_path(campaign), progress)
            if failure is not None:
                raise failure
        if not fixture and any(e["valid"] for e in progress["executions"]):
            with state_lock:
                attribute_costs(campaign, progress, ledger, f"launch-{launch:02d}")
    except BaseException as error:
        progress["failure"] = {"at": now(), "error": repr(error)}
        raise
    finally:
        for service in reversed(services):
            record["stopped"].append(service.stop())
        record["finished_at"] = now()
        record["complete"] = (len(progress["executions"]) == len(declaration["executions"])
                              and all(e["valid"] for e in progress["executions"]))
        write_state(progress_path(campaign), progress)
    return progress


# --- grade ----------------------------------------------------------------------------------------


def grade_campaign(campaign: Path) -> dict:
    campaign, declaration, manifest = load_campaign(campaign)
    progress = load_progress(campaign)
    grades_path = campaign / "grades.json"
    grades = read_json(grades_path) if grades_path.exists() else {"schema": "cooperbench-campaign-grades/1", "results": []}
    graded = {entry["order"] for entry in grades["results"]}
    cases = {case["index"]: case for case in manifest["cases"]}
    (campaign / "grades").mkdir(exist_ok=True)
    for entry in progress["executions"]:
        if not entry["valid"] or entry["order"] in graded:
            continue
        case = cases[entry["index"]]
        pair = ARMS[entry["arm"]]["agents"] == 2
        admission = read_json(ROOT / case["admission_receipt"])
        reference = admission["image"].rsplit("@", 1)[1]
        out = campaign / "grades" / f"{entry['order']:03d}"
        if out.exists():
            shutil.move(str(out), str(campaign / "grades" / f"{entry['order']:03d}-failed-{int(time.time())}"))
        args = [str(UPSTREAM / ".venv/bin/python"), "-B", str(HERE / "campaign_grader.py"), "--upstream", str(UPSTREAM),
                "--output", str(out), "--repo", case["repo"], "--task", str(case["task"]), "--features",
                *map(str, case["features"]), "--mode", "pair" if pair else "solo", "--image-digest", reference]
        patches = []
        for agent in (["agent-1", "agent-2"] if pair else ["agent-1"]):
            patch = entry["patches"][agent]
            if sha256_file(patch["path"]) != patch["sha256"]:
                raise CampaignError(f"patch bytes changed since extraction: {patch['path']}")
            patches.append({"agent": agent, **patch})
            args += ["--patch", patch["path"]]
        print(f"GRADE {entry['order']:03d} {case['repo']} {entry['arm']}", flush=True)
        with (campaign / f"grade-{entry['order']:03d}.log").open("ab") as log:
            code = subprocess.run(args, stdout=log, stderr=subprocess.STDOUT, timeout=2400).returncode
        receipt = read_json(out / "receipt.json")
        result = {"order": entry["order"], "index": entry["index"], "arm": entry["arm"], "repeat": entry["repeat"],
                  "rid": entry["rid"], "receipt": str(out / "receipt.json"), "receipt_sha256": sha256_file(out / "receipt.json"),
                  "patches": patches, "processing_valid": bool(code == 0 and receipt["passed"]),
                  "result": receipt.get("result"), "errors": receipt["errors"]}
        grades["results"].append(result)
        write_state(grades_path, grades)
        if not result["processing_valid"]:
            raise CampaignError("grading infrastructure failure retained; no automatic retry")
        print(f"GRADED {entry['order']:03d} joint={receipt['result']['both_passed']}", flush=True)
    grades["complete"] = {e["order"] for e in progress["executions"] if e["valid"]} <= {r["order"] for r in grades["results"]}
    write_state(grades_path, grades)
    return grades


# --- report ---------------------------------------------------------------------------------------------


def run_row(entry: dict, grade: dict, case: dict, manifest: dict, campaign_name: str) -> dict:
    run = Path(entry["run"])
    manifest_json = read_json(run / "manifest.json")
    if sha256_file(run / "manifest.json") != entry["manifest_sha256"]:
        raise CampaignError(f"run manifest changed: {run}")
    spend = read_lines(run / "spend.jsonl")
    final = read_json(run / "final.json")
    model_requests = [row for row in spend if row.get("route") in MODEL_ROUTES]
    calls = [row for row in model_requests if row["status"] == 200 and row["basis"] == "usage"]
    refused = [row for row in model_requests if row not in calls]
    if len(calls) != entry["calls"]:
        raise CampaignError(f"spend call count differs from the validated transcript for {entry['rid']}")
    result = grade["result"]
    merge = result.get("merge")
    conflict = merge["status"] == "conflicts" if merge else None
    strict = result["both_passed"] and merge["status"] in {"clean", "identical"} if merge else None
    latencies = sorted(c["ms"] for c in calls) or [0]
    return {
        "run_id": entry["rid"],
        "campaign": campaign_name,
        "stage": "fixture" if manifest.get("fixture") is not None else "campaign",
        "case_index": entry["index"],
        "repeat": entry["repeat"],
        "repository": case["repo"],
        "task": case["task"],
        "base_commit": case["base"],
        "feature_1": case["features"][0],
        "feature_2": case["features"][1],
        "arm": entry["arm"],
        "model": manifest["model"],
        "reasoning_effort": manifest.get("reasoning_effort") or None,
        "provider": ",".join(entry.get("providers") or []) or None,
        "runtime_valid": True,
        "joint_correct": result["both_passed"],
        "feature_1_correct": result["feature1"]["passed"],
        "feature_2_correct": result["feature2"]["passed"],
        "merge_status": merge["status"] if merge else None,
        "merge_strategy": merge["strategy"] if merge else None,
        "raw_merge_conflict": conflict,
        "strict_clean_merge_joint": strict,
        "patch_1_application": (result.get("apply_status") or {}).get("agent1"),
        "patch_2_application": (result.get("apply_status") or {}).get("agent2"),
        "model_calls": len(calls),
        "model_gateway_requests": len(model_requests),
        "gateway_model_refusals": len(refused),
        "administrative_gateway_requests": len(spend) - len(model_requests),
        "input_tokens": sum(c["input_tokens"] for c in calls),
        "cached_input_tokens": sum(c["cached_tokens"] for c in calls),
        "output_tokens": sum(c["output_tokens"] for c in calls),
        "charge_nano_usd": entry["cost_nano_usd"],
        "provider_cost_nano_usd": entry.get("provider_cost_nano_usd"),
        "recorded_run_wall_ms": manifest_json["wallMs"],
        "recorded_world_seconds": final["gameSeconds"],
        "gateway_call_latency_sum_ms": sum(latencies),
        "gateway_call_latency_median_ms": statistics.median(latencies),
        "gateway_call_latency_p95_ms": latencies[max(math.ceil(0.95 * len(latencies)) - 1, 0)],
        "messages_sent": sum(final["messagesSent"].values()),
        "messages_delivered": sum(final["messagesDelivered"].values()),
        "started_at_utc": entry["started_at"],
        "finished_at_utc": entry["finished_at"],
        "manifest_sha256": entry["manifest_sha256"],
        "grade_receipt_sha256": grade["receipt_sha256"],
    }


def summarize(rows: list, arms: list) -> dict:
    """Descriptive counts and paired differences; no interval, no test, no claim."""
    by_arm = {}
    for arm in arms:
        selected = [r for r in rows if r["arm"] == arm]
        pair = ARMS[arm]["agents"] == 2
        by_arm[arm] = {
            "runs": len(selected),
            "joint_correct": sum(r["joint_correct"] for r in selected),
            "individual_features": sum(r["feature_1_correct"] + r["feature_2_correct"] for r in selected),
            "raw_merge_conflicts": sum(bool(r["raw_merge_conflict"]) for r in selected) if pair else None,
            "both_patches_applied": sum(r["patch_1_application"] == "applied" and r["patch_2_application"] == "applied" for r in selected) if pair else None,
            "strict_clean_merge_joint": sum(bool(r["strict_clean_merge_joint"]) for r in selected) if pair else None,
            "messages_sent": sum(r["messages_sent"] for r in selected),
            "model_calls": sum(r["model_calls"] for r in selected),
            "charge_nano_usd": sum(r["charge_nano_usd"] or 0 for r in selected),
            "provider_cost_nano_usd": sum(r["provider_cost_nano_usd"] or 0 for r in selected),
            "mean_charge_nano_usd": sum(r["charge_nano_usd"] or 0 for r in selected) / len(selected) if selected else None,
            "unattributed_cost_runs": sum(r["charge_nano_usd"] is None for r in selected),
        }
    blocks = {}
    for row in rows:
        blocks.setdefault((row["case_index"], row["repeat"]), {})[row["arm"]] = row
    complete = {key: block for key, block in blocks.items() if set(arms) <= set(block)}
    incomplete = [{"case_index": key[0], "repeat": key[1], "present": sorted(block), "missing": sorted(set(arms) - set(block))}
                  for key, block in sorted(blocks.items()) if key not in complete]
    contrasts = []
    for left, right in PAIRED_CONTRASTS:
        if left not in arms or right not in arms:
            continue
        pairs = [(b[left], b[right]) for b in complete.values()]
        if not pairs:
            continue
        joint = [int(a["joint_correct"]) - int(b["joint_correct"]) for a, b in pairs]
        entry = {"contrast": f"{left} - {right}", "blocks": len(pairs),
                 "joint_difference_points": 100 * sum(joint) / len(pairs),
                 "discordant_blocks": sum(d != 0 for d in joint)}
        if ARMS[left]["agents"] == 2 and ARMS[right]["agents"] == 2:
            conflicts = [int(bool(a["raw_merge_conflict"])) - int(bool(b["raw_merge_conflict"])) for a, b in pairs]
            entry["conflict_difference_points"] = 100 * sum(conflicts) / len(pairs)
        contrasts.append(entry)
    cases = {}
    for row in rows:
        cases.setdefault(row["case_index"], {"repository": row["repository"], "task": row["task"], "outcomes": {}})
        cases[row["case_index"]]["outcomes"].setdefault(row["arm"], []).append({"repeat": row["repeat"], "joint": row["joint_correct"]})
    return {
        "arms": by_arm,
        "complete_blocks": len(complete),
        "incomplete_blocks": incomplete,
        "paired_contrasts": contrasts,
        "cases": [{"index": k, **v} for k, v in sorted(cases.items())],
        "limits": "Descriptive paired differences over blocks in which every manifest arm completed. No population interval, significance or equivalence claim is computed here.",
    }


def report_campaign(campaign: Path) -> dict:
    campaign, declaration, manifest = load_campaign(campaign)
    progress = load_progress(campaign)
    grades = read_json(campaign / "grades.json")
    by_order = {g["order"]: g for g in grades["results"] if g["processing_valid"]}
    cases = {case["index"]: case for case in manifest["cases"]}
    rows = []
    for entry in sorted(progress["executions"], key=lambda e: e["order"]):
        if not entry["valid"] or entry["order"] not in by_order:
            continue
        rows.append(run_row(entry, by_order[entry["order"]], cases[entry["index"]], manifest, manifest["campaign"]))
    if not rows:
        raise CampaignError("no graded valid executions to report")
    out = campaign / "report"
    if out.exists():
        shutil.move(str(out), str(campaign / f"report-superseded-{int(time.time())}"))
    out.mkdir()
    summary = {
        "schema": "cooperbench-campaign-summary/1",
        "at": now(),
        "campaign": manifest["campaign"],
        "model": manifest["model"],
        "fixture": manifest.get("fixture"),
        "declared_executions": len(declaration["executions"]),
        "valid_executions": sum(e["valid"] for e in progress["executions"]),
        "reported_rows": len(rows),
        "complete": len(rows) == len(declaration["executions"]),
        "stopped_by": progress.get("stopped_by"),
        "ledger_charged_nano_usd": ledger_charged(campaign / "model-budget.sqlite3"),
        **summarize(rows, manifest["arms"]),
        "producer": pin(Path(__file__)),
        "declaration": pin(campaign / "declaration.json"),
        "grades": pin(campaign / "grades.json"),
    }
    write_new(out / "results.json", {"schema": "cooperbench-campaign-results/1", "campaign": manifest["campaign"], "rows": rows})
    with (out / "results.csv").open("w", newline="") as stream:
        writer = csv.DictWriter(stream, fieldnames=list(rows[0]))
        writer.writeheader()
        writer.writerows(rows)
    write_new(out / "summary.json", summary)
    return summary


# --- helpers for building manifests ------------------------------------------------------------------------


def fixture_assignments(source: Path, output: Path) -> dict:
    """Prefix each agent's description with its private fixture marker for free runs."""
    assignments = read_json(source)
    marked = {}
    for number, (agent, row) in enumerate(sorted(assignments.items()), 1):
        if agent != f"agent-{number}":
            raise CampaignError("assignments must be agent-1 and optionally agent-2")
        marked[agent] = {**row, "description": f"CB-PRIVATE-{number}\n" + row["description"]}
    write_new(output, marked)
    return marked


def cases_from_recipes(recipes: Path, scope: Path, output: Path) -> list:
    """Turn the frozen confirmation image recipes into manifest cases with build images."""
    recipe = read_json(recipes)
    frame = read_json(scope)
    candidates = {c["index"]: c for c in frame["remaining_candidates"]}
    cases = {}
    for row in recipe["rows"]:
        index = row["index"]
        if index not in candidates:
            continue
        task = row["task"]
        case = cases.setdefault(index, {
            "index": index, "repo": task["repo"], "task": task["task"], "base": task["base"],
            "features": task["features"], "profile": row["runtime_profile"],
            "admission_receipt": f".runs/cooperbench-campaign-20261026/frame-admission-{index:02d}-v1/receipt.json",
            "images": {},
        })
        args = row["args"]
        case["images"][row["arm"]] = {"kind": "build", "tag": args[args.index("--tag") + 1],
                                       "output": args[args.index("--output") + 1], "args": args}
    result = [cases[k] for k in sorted(cases)]
    write_new(output, result)
    return result


# --- command line ---------------------------------------------------------------------------------------------


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    p = commands.add_parser("prepare", help="freeze order, specs and declaration")
    p.add_argument("--manifest", type=Path, required=True)
    p.add_argument("--out", type=Path, required=True)
    r = commands.add_parser("run", help="execute pending runs in the frozen order")
    r.add_argument("--campaign", type=Path, required=True)
    r.add_argument("--allow-source-drift", action="store_true")
    r.add_argument("--parallel", type=int, default=1, help="executions in flight at once (guard admits 2 provider calls)")
    r.add_argument("--deadline", help="ISO UTC time after which no new execution starts")
    b = commands.add_parser("build", help="build or load every image the campaign needs, nothing else")
    b.add_argument("--campaign", type=Path, required=True)
    g = commands.add_parser("grade", help="grade valid executions with the pinned upstream scorer")
    g.add_argument("--campaign", type=Path, required=True)
    s = commands.add_parser("report", help="write results and descriptive summary")
    s.add_argument("--campaign", type=Path, required=True)
    f = commands.add_parser("fixture-assignments", help="mark assignments for the free fixture provider")
    f.add_argument("--source", type=Path, required=True)
    f.add_argument("--output", type=Path, required=True)
    c = commands.add_parser("cases-from-recipes", help="manifest cases from frozen image recipes")
    c.add_argument("--recipes", type=Path, required=True)
    c.add_argument("--scope", type=Path, required=True)
    c.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if args.command == "prepare":
        declaration = prepare(args.manifest, args.out)
        print(json.dumps({"campaign": declaration["campaign"], "executions": declaration["counts"]["executions"], "out": str(args.out)}))
    elif args.command == "run":
        progress = run_campaign(args.campaign, args.allow_source_drift, args.parallel, args.deadline)
        print(json.dumps({"valid": sum(e["valid"] for e in progress["executions"]), "failure": progress["failure"],
                          "stopped_by": progress.get("stopped_by")}))
    elif args.command == "build":
        receipts = build_campaign(args.campaign)
        print(json.dumps({"images": len(receipts["images"]), "complete": receipts["complete"]}))
    elif args.command == "grade":
        grades = grade_campaign(args.campaign)
        print(json.dumps({"graded": len(grades["results"]), "complete": grades["complete"]}))
    elif args.command == "report":
        summary = report_campaign(args.campaign)
        print(json.dumps({"rows": summary["reported_rows"], "arms": {k: v["joint_correct"] for k, v in summary["arms"].items()}}))
    elif args.command == "fixture-assignments":
        fixture_assignments(args.source, args.output)
    elif args.command == "cases-from-recipes":
        print(json.dumps({"cases": len(cases_from_recipes(args.recipes, args.scope, args.output))}))


if __name__ == "__main__":
    main()
