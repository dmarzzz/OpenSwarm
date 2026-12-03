#!/usr/bin/env python3
"""Bounded Linux component profile of the actual progress and exporter readers.

No services, sockets, credentials or live run directories are used. The explicit
source files are pinned and copied before use. This measures reader cost, not
interference with an executing swarm. See DESIGN.md for measurement boundaries.
"""
import argparse
import ast
import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import resource
import signal
import subprocess
import sys
import time

SCHEMA = "openswarm.observer-component-profile.v1"
RUN = "synthetic-observer"
AGENTS = 10
MIB = 1 << 20
SIZES = {"small": MIB, "large": 24 * MIB}
APPEND = 100
CADENCE = {"progress": 10, "exporter": 5}
POLLS = {"progress": 3, "exporter": 5}
CHILD_ENV = {"PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", "PYTHONDONTWRITEBYTECODE": "1"}
IO_FIELDS = ("rchar", "wchar", "syscr", "syscw", "read_bytes", "write_bytes", "cancelled_write_bytes")


class Refused(RuntimeError):
    pass


def require(value, why):
    if not value:
        raise Refused(why)


def digest(path):
    h = hashlib.sha256()
    with Path(path).open("rb") as stream:
        for block in iter(lambda: stream.read(MIB), b""):
            h.update(block)
    return h.hexdigest()


def save(path, value):
    with Path(path).open("x", encoding="utf-8") as stream:
        os.chmod(path, 0o600)
        json.dump(value, stream, sort_keys=True, indent=2, allow_nan=False)
        stream.write("\n")


def read(path):
    require(Path(path).stat().st_size <= MIB, "oversize harness receipt")
    return json.loads(Path(path).read_text())


def pin_copy(source, expected, target):
    source = Path(source).resolve(strict=True)
    require(source.is_file() and source.stat().st_size <= 4 * MIB, "source type or bound")
    data = source.read_bytes()
    require(hashlib.sha256(data).hexdigest() == expected, "source hash mismatch")
    with Path(target).open("xb") as stream:
        stream.write(data)
    os.chmod(target, 0o400)
    return {"source": str(source), "copy": str(Path(target).resolve()), "sha256": expected}


def progress_literal(path):
    module = ast.parse(Path(path).read_text(), filename=str(path))
    found = [node.value for node in module.body if isinstance(node, ast.Assign)
             and any(isinstance(t, ast.Name) and t.id == "PROGRESS" for t in node.targets)]
    require(len(found) == 1, "unique PROGRESS literal required")
    script = ast.literal_eval(found[0])
    require(isinstance(script, str) and len(script.encode()) <= 64 << 10, "PROGRESS literal bound")
    return script


def load_exporter(path):
    spec = importlib.util.spec_from_file_location("pinned_observer_exporter", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def line(value):
    return (json.dumps(value, sort_keys=True, separators=(",", ":")) + "\n").encode()


def records(epoch):
    events, spend = [], []
    for i in range(AGENTS):
        agent = f"agent-{i:04d}"
        events.append(line({"actor": agent, "kind": "message", "t": epoch,
                            "data": {"message": "synthetic-observer-fixture"}}))
        spend.append(line({"agent": agent, "at_ms": epoch, "input_tokens": 2,
                           "output_tokens": 3, "status": 200}))
    return b"".join(events), b"".join(spend)


def repeat_file(path, batch, batches):
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("xb") as stream:
        for _ in range(batches):
            stream.write(batch)


def corpus(root, target_bytes, epoch):
    require(0 < target_bytes <= 24 * MIB, "fixture size bound")
    root.mkdir(mode=0o700)
    base = root / RUN
    base.mkdir()
    event, spend = records(epoch)
    batches = max(1, target_bytes // max(len(event), len(spend)))
    repeat_file(base / "witness/events.jsonl", event, batches)
    repeat_file(base / "gateway/spend.jsonl", spend, batches)
    for directory in ("public", "helper"):
        (base / directory).mkdir()
    life, inputs, calls = [], [line({"k": "open", "t": epoch})], []
    for i in range(AGENTS):
        agent = f"agent-{i:04d}"
        life.append(line({"role": "agent", "participant": agent, "state": "running", "atMs": epoch}))
        inputs.append(line({"k": "act", "t": epoch, "agent": agent}))
        calls.append(line({"agent": agent, "at_ms": epoch}))
        save(base / "helper" / f"event-{i:04d}.json",
             {"status": {"role": "agent", "handle": agent, "state": "running"}})
    for name, values in (("public/lifecycle.jsonl", life), ("witness/inputs.jsonl", inputs),
                         ("public/calls.jsonl", calls), ("public/access.jsonl", calls)):
        (base / name).write_bytes(b"".join(values))
    return batches * AGENTS


def append(root, epoch):
    event, spend = records(epoch)
    for name, data in (("witness/events.jsonl", event), ("gateway/spend.jsonl", spend)):
        with (root / RUN / name).open("ab") as stream:
            for _ in range(APPEND // AGENTS):
                stream.write(data)


def inventory(root):
    return [{"path": str(p.relative_to(root)), "bytes": p.stat().st_size, "sha256": digest(p)}
            for p in sorted(root.rglob("*")) if p.is_file()]


def usage():
    own, children = resource.getrusage(resource.RUSAGE_SELF), resource.getrusage(resource.RUSAGE_CHILDREN)
    values = {"cpu_self_user_s": own.ru_utime, "cpu_self_system_s": own.ru_stime,
              "cpu_children_user_s": children.ru_utime, "cpu_children_system_s": children.ru_stime,
              "minor_faults": own.ru_minflt, "major_faults": own.ru_majflt,
              "voluntary_switches": own.ru_nvcsw, "involuntary_switches": own.ru_nivcsw}
    counters = dict(row.split(":", 1) for row in Path("/proc/self/io").read_text().splitlines())
    values.update({"proc_self_io_" + key: int(counters[key]) for key in IO_FIELDS})
    return values


def measured(call):
    before = usage()
    start = time.monotonic_ns()
    value = call()
    elapsed = time.monotonic_ns() - start
    after = usage()
    return value, {"wall_ns": elapsed, **{k: after[k] - before[k] for k in before}}


def child_case(argv, stdout, stderr, timeout=90):
    """Own the worker's process group, including an in-flight progress child."""
    process = subprocess.Popen(argv, stdout=stdout, stderr=stderr, env=CHILD_ENV, start_new_session=True)
    try:
        return process.wait(timeout=timeout)
    finally:
        # A failed worker may have left a descendant. The group belongs to this
        # invocation even if its leader exited; no shared process is signalled.
        try:
            os.killpg(process.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        try:
            process.wait(timeout=2)
        except subprocess.TimeoutExpired:
            pass
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        process.wait()


def idle_census():
    process = subprocess.run(["/usr/bin/pgrep", "-c", "-x", "firecracker"], capture_output=True,
                             text=True, timeout=5, env=CHILD_ENV, check=False)
    require(process.returncode == 1 and process.stdout.strip() == "0", "Firecracker census is not empty")
    return {"firecracker_processes": 0}


def progress(script, root, state, epoch):
    output = io.StringIO()
    previous = sys.argv
    sys.argv = ["pinned-progress", RUN, "120", str(root), str(epoch), str(state)]
    try:
        with contextlib.redirect_stdout(output):
            exec(compile(script, "pinned-progress", "exec"), {"__name__": "__main__"})
    finally:
        sys.argv = previous
    raw = output.getvalue()
    require(len(raw.encode()) <= 64 << 10, "progress output bound")
    return json.loads(raw)


def validate_progress(value, count):
    expected = {"ready": AGENTS, "agents_seen": AGENTS, "acting": AGENTS, "actions": count,
                "calls": count, "input_tokens": count * 2, "output_tokens": count * 3,
                "world": "open", "stall_check": True, "catching_up": False,
                "stalled_count": 0, "failed_count": 0, "finished_count": 0}
    require(all(value.get(k) == v for k, v in expected.items()), "progress derived summary mismatch")
    require(value.get("classes") == {"starting": 0, "waiting": 0, "acting": AGENTS, "finished": 0,
                                   "stalled": 0, "stopped": 0, "failed": 0}, "progress classes mismatch")
    return expected


def validate_exporter(raw, count):
    require(len(raw.encode()) <= 64 << 10, "exporter output bound")
    values = {}
    for row in raw.splitlines():
        if row and not row.startswith("#"):
            key, value = row.rsplit(" ", 1)
            require(key not in values, "duplicate exporter metric")
            values[key] = float(value)
    label = '{run="' + RUN + '"}'
    expected = {"openswarm_runs": 1, "openswarm_agents_seen" + label: AGENTS,
                "openswarm_agents_ready" + label: AGENTS, "openswarm_agents_acting" + label: AGENTS,
                "openswarm_actions_total" + label: count, "openswarm_witness_events_total" + label: count,
                "openswarm_model_calls_total" + label: count, "openswarm_model_calls_refused_total" + label: 0,
                "openswarm_tokens_in_total" + label: count * 2, "openswarm_tokens_out_total" + label: count * 3,
                'openswarm_agents_by_state{run="' + RUN + '",state="running"}': AGENTS}
    require(all(values.get(k) == v for k, v in expected.items()), "exporter derived summary mismatch")
    require(values.get("openswarm_firecracker_processes") == 0, "host has Firecracker processes or census failed")
    require(values.get("openswarm_exporter_scrape_seconds", -1) >= 0, "missing exporter elapsed metric")
    return expected


def progress_worker(config):
    require(digest(config["script"]) == config["script_sha256"], "progress source changed")
    script = Path(config["script"]).read_text()
    _, overhead = measured(lambda: None)
    value, cost = measured(lambda: progress(script, config["root"], config["state"], config["epoch"]))
    expected = validate_progress(value, config["count"])
    save(config["output"], {"ok": True, "summary": value, "expected": expected,
                            "observer_span": cost, "empty_span": overhead})


def one_case(config):
    case = Path(config["case"])
    root, state = case / "runs", case / "progress-state"
    state.mkdir(mode=0o700)
    count = corpus(root, config["size"], config["epoch"])
    initial = inventory(root)
    require(all(p["bytes"] < 32 * MIB for p in initial), "fixture exceeds progress chunk")
    save(case / "fixture-before.json", {"files": initial, "records": count})
    component = config["component"]
    exporter = None
    if component == "exporter":
        require(digest(config["exporter"]) == config["exporter_sha256"], "exporter copy changed")
        exporter = load_exporter(config["exporter"])
        exporter.BASE = str(root)
    _, overhead = measured(lambda: None)
    samples = []
    started = time.monotonic()
    previous_end = started
    for index in range(POLLS[component]):
        due = (previous_end + CADENCE[component] if component == "progress" and index else
               started + index * CADENCE[component])
        time.sleep(max(0, due - time.monotonic()))
        at = time.monotonic()
        wanted = count if index == 0 else count + APPEND
        stage = "initial-history" if index == 0 else "append" if index == 1 else "unchanged"
        if component == "progress":
            request = {"script": config["progress"], "script_sha256": config["progress_sha256"],
                       "root": str(root), "state": str(state), "epoch": config["epoch"],
                       "count": wanted, "output": str(case / f"poll-{index}.json")}
            request_path = case / f"poll-{index}-input.json"
            save(request_path, request)
            def invoke():
                with (case / f"poll-{index}.stdout").open("xb") as stdout, \
                        (case / f"poll-{index}.stderr").open("xb") as stderr:
                    return subprocess.run([sys.executable, "-I", "-B", __file__, "--progress-worker", str(request_path)],
                                          stdout=stdout, stderr=stderr, timeout=30, env=CHILD_ENV, check=False)
            result, process_cost = measured(invoke)
            require(result.returncode == 0, f"progress child failed at poll {index}")
            sample = read(request["output"])
            sample["whole_probe_subprocess"] = process_cost
        else:
            raw, cost = measured(exporter.render)
            expected = validate_exporter(raw, wanted)
            sample = {"ok": True, "metrics_text": raw, "expected": expected, "observer_span": cost}
            save(case / f"poll-{index}.json", sample)
        previous_end = time.monotonic()
        sample.update(index=index, stage=stage, started_offset_s=at - started,
                      schedule_lateness_s=max(0, at - due), expected_records=wanted)
        samples.append(sample)
        if index == 0:
            append(root, config["epoch"])
    final = inventory(root)
    save(case / "fixture-after.json", {"files": final, "records": count + APPEND})
    save(case / "result.json", {"schema": SCHEMA, "ok": True, "component": component,
         "target_history_bytes": config["size"], "samples": samples, "empty_span": overhead,
         "fixture_before": initial, "fixture_after": final, "cadence_s": CADENCE[component],
         "initial_delay_omitted": True, "elapsed_s": time.monotonic() - started})


def host_identity():
    return {"kernel": os.uname().release, "machine": os.uname().machine, "cpus": os.cpu_count(),
            "boot_id": Path("/proc/sys/kernel/random/boot_id").read_text().strip(),
            "process_cgroup": Path("/proc/self/cgroup").read_text(),
            "python": {"path": sys.executable, "version": sys.version, "sha256": digest(sys.executable)},
            "pgrep": {"path": "/usr/bin/pgrep", "sha256": digest("/usr/bin/pgrep")}}


def run(args):
    require(sys.platform == "linux", "timing runs require Linux /proc")
    target = Path(args.output).resolve()
    target.mkdir(mode=0o700, parents=False)
    try:
        idle = idle_census()
        space = os.statvfs(target)
        require(space.f_bavail * space.f_frsize >= 256 * MIB, "insufficient owned scratch space")
        sources = target / "sources"
        sources.mkdir(mode=0o700)
        pins = {"deploy": pin_copy(args.deploy_source, args.deploy_sha256, sources / "deploy.py"),
                "exporter": pin_copy(args.exporter_source, args.exporter_sha256, sources / "exporter.py"),
                "harness": pin_copy(__file__, digest(__file__), sources / "observer_profile.py")}
        script = progress_literal(pins["deploy"]["copy"])
        progress_path = sources / "progress.py"
        with progress_path.open("x") as stream:
            stream.write(script)
        os.chmod(progress_path, 0o400)
        epoch = int(time.time() * 1000)
        host = host_identity()
        save(target / "inputs.json", {"schema": SCHEMA, "sources": pins, "host": host, "idle_census": idle,
             "progress_literal_sha256": digest(progress_path), "epoch_ms": epoch,
             "redirects": {"progress": "run root, state root, fixed fixture wall timestamp",
                           "exporter": "BASE only; no HTTP server or Prometheus"},
             "sizes": SIZES, "cadence_s": CADENCE, "polls": POLLS,
             "child_environment": CHILD_ENV,
             "scope": "warm page-cache reader scaling; no live-swarm slowdown claim"})
        results = []
        for size_name, size in SIZES.items():
            for component in ("progress", "exporter"):
                case = target / f"{size_name}-{component}"
                case.mkdir(mode=0o700)
                config = {"case": str(case), "size": size, "epoch": epoch, "component": component,
                          "exporter": pins["exporter"]["copy"], "exporter_sha256": pins["exporter"]["sha256"],
                          "progress": str(progress_path), "progress_sha256": digest(progress_path)}
                path = case / "inputs.json"
                save(path, config)
                idle_census()
                with (case / "worker.stdout").open("xb") as stdout, (case / "worker.stderr").open("xb") as stderr:
                    returncode = child_case([sys.executable, "-I", "-B", pins["harness"]["copy"],
                                             "--case-worker", str(path)], stdout=stdout, stderr=stderr)
                save(case / "exit.json", {"returncode": returncode})
                require(returncode == 0, f"case failed: {case.name}")
                outcome = read(case / "result.json")
                require(outcome["ok"] is True, "case did not accept")
                results.append({"case": case.name, "path": str(case / "result.json"),
                                "sha256": digest(case / "result.json")})
        for value in pins.values():
            require(digest(value["copy"]) == value["sha256"], "source copy changed during run")
        require(host_identity() == host, "host or runtime identity changed")
        idle_census()
        save(target / "result.json", {"schema": SCHEMA, "ok": True, "cases": results,
             "inputs_sha256": digest(target / "inputs.json"), "sources": pins})
    except BaseException as error:
        save(target / "failure.json", {"schema": SCHEMA, "ok": False, "error_type": type(error).__name__,
                                       "reason": str(error)[:500]})
        raise


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--deploy-source", type=Path)
    parser.add_argument("--deploy-sha256", dest="deploy_sha256")
    parser.add_argument("--exporter-source", type=Path)
    parser.add_argument("--exporter-sha256")
    parser.add_argument("--output", type=Path)
    parser.add_argument("--progress-worker", type=Path, help=argparse.SUPPRESS)
    parser.add_argument("--case-worker", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.progress_worker:
        progress_worker(read(args.progress_worker))
    elif args.case_worker:
        one_case(read(args.case_worker))
    else:
        require(all((args.deploy_source, args.deploy_sha256, args.exporter_source,
                     args.exporter_sha256, args.output)), "explicit source paths, hashes and output required")
        run(args)


if __name__ == "__main__":
    main()
