"""Exercise combined acceptance failures with synthetic evidence, never native proof."""

import hashlib
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SOURCE = Path(__file__).resolve().parents[4]
RUN = "metricstrace-p1-on"
EPOCH = 1000000


def write(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value))


def rows(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("".join(json.dumps(x) + "\n" for x in value))


def fixture(root, run=RUN):
    b = root / "pilot"
    o = b / "native-comparison" / run
    export = b / "native-host-runs" / run / "export"
    tree = export / "tree/var/lib/openswarm" / run
    p = root / "src/e2e/performance/data-pipeline/metrics_native_audit.py"
    p.parent.mkdir(parents=True)
    shutil.copyfile(SOURCE / "src/e2e/performance/data-pipeline/metrics_native_audit.py", p)
    plan = {
        "allocation": [{"run": run, "mode": "on"}],
        "kit_digest": "kit",
        "source": "source",
        "boot_id": "boot",
        "host": "host",
        "history_sha256": "history",
        "scripts": {"native-spec.toml": "spec"},
        "source_files": {},
        "remote_files": {},
    }
    b.mkdir(parents=True)
    (b / "native-spec.toml").write_text("spec")
    plan["scripts"]["native-spec.toml"] = hashlib.sha256(b"spec").hexdigest()
    write(b / "pilot-plan.json", plan)
    write(
        b / "native-host-runs" / run / "config.json",
        {
            "kit": {"digest": "kit"},
            "run_id": run,
            "rid": "rid",
            "host": "root@host",
            "spec": {"sha256": plan["scripts"]["native-spec.toml"]},
        },
    )
    write(
        o / "armed.json",
        {
            "armed": True,
            "mode": "on",
            "boot_id": "boot",
            "history_sha256": "history",
            "remote_files": {},
            "main_pids": {
                x: 123 for x in ["openswarm-exporter", "prometheus", "prometheus-node-exporter"]
            },
        },
    )
    write(o / "setup.intent.json", {"source": "source"})
    write(
        o / "viewer-connected.json",
        {"run": run, "rid": "rid", "connected": True, "browser_verified": True},
    )
    write(o / "close.receipt.json", {"code": 0})
    write(
        export / "manifest.json",
        {
            "run_id": run,
            "execution": {"ok": True},
            "verify_native": {"exit": 0},
            "host_cleanup_ok": True,
            "missing_paths": [],
            "files": {},
        },
    )
    for i in range(1, 11):
        write(
            tree / "evidence/receipts" / f"event-{i}.json",
            {
                "status": {"role": "agent", "handle": str(i)},
                "fact": {
                    "k": "episode",
                    "n": 1,
                    "launch": "command",
                    "state": "exited",
                    "exit_code": 0,
                    "cgroup_empty": True,
                    "truncated": False,
                    "oom_kills": 0,
                    "escaped": 0,
                    "agent_procs": 0,
                },
            },
        )
    events = []
    inputs = []
    access = []

    def append(agent, kind, data, body, t):
        n = len(events) + 1
        req = str(n)
        events.append({"n": n, "seq": n, "t": t, "actor": agent, "kind": kind, "data": data})
        inputs.append({"seq": n, "k": "act", "agent": agent, "req": req, "body": body})
        access.append(
            {
                "request": req,
                "path": "/world/act",
                "method": "POST",
                "status": 200,
                "agent": "local/" + agent,
                "at_ms": EPOCH + t,
                "ms": 1,
            }
        )

    for i in range(600):
        for a in range(1, 11):
            append(
                f"agent-{a}", "task.ping", {"x": i, "pings": i + 1}, {"a": "ping", "x": i}, i * 100
            )
    for a in range(1, 11):
        for part in range(11):
            text = (
                "metrics-probe-v1 data "
                + str(part)
                + " "
                + ",".join(["1000000"] * (64 if part < 9 else 24))
                if part < 10
                else "metrics-probe-v1 end 600 600 59901000000"
            )
            append(
                f"agent-{a}",
                "task.post",
                {"type": "msg", "channel": "public", "text": text},
                {"a": "say", "to": "public", "text": text},
                75000 + part * 2000,
            )
    rows(tree / "witness/events.jsonl", events)
    rows(tree / "witness/inputs.jsonl", inputs)
    rows(tree / "edge/access.jsonl", access)
    samples = []
    for t in range(-2000, 101000, 1000):
        samples.append(
            {
                "at_ns": (EPOCH + t) * 1000000,
                "mono_ns": (500000 + t) * 1000000,
                "clock_bracket_ns": 10,
                "services": {
                    x: {
                        "cgroup.procs": "123\n",
                        "rss_kib": 1000,
                        "memory.current": "1000000",
                        "cpu.stat": f"usage_usec {t + 2000}\n",
                    }
                    for x in ["openswarm-exporter", "prometheus", "prometheus-node-exporter"]
                },
            }
        )
    rows(o / "diagnostics/observer/samples.jsonl", samples)
    write(o / "diagnostics/observer/receipt.json", {"ok": True})
    write(
        o / "diagnostics/observer/scrapes.json",
        {
            "status": "success",
            "data": {
                "result": [
                    {
                        "metric": {"job": "openswarm", "instance": "127.0.0.1:9101"},
                        "values": [[t / 1000, "1"] for t in range(EPOCH, EPOCH + 100000, 5000)],
                    }
                ]
            },
        },
    )

    plan.update(campaign_sha256="campaign", exporter_sha256="a" * 64)
    viewer_path = root / "src/viewer/tap/osviz.py"
    viewer_path.parent.mkdir(parents=True)
    viewer_path.write_text("fixture")
    plan["source_files"] = {"src/viewer/tap/osviz.py": hashlib.sha256(b"fixture").hexdigest()}
    write(b / "pilot-plan.json", plan)
    armed = json.loads((o / "armed.json").read_text())
    armed.update(campaign_sha256="campaign", sender_config_sha256="b" * 64)
    write(o / "armed.json", armed)
    source = SOURCE / "src/e2e/performance/data-pipeline"
    for name in ("metrics_pilot_accept.py", "metrics_pilot_evidence.py", "metrics_campaign.py"):
        shutil.copyfile(source / name, p.parent / name)
    attempts = [
        {"start_ns": i * 10**9, "end_ns": i * 10**9 + 100, "exit_code": 0} for i in range(2)
    ]
    write(
        o / "viewer-attempts.json",
        {
            "schema": "openswarm.viewer-attempts.v1",
            "ok": True,
            "failure": None,
            "profile": True,
            "sender_config_sha256": "b" * 64,
            "viewer_sha256": plan["source_files"]["src/viewer/tap/osviz.py"],
            "mirrors": [
                {"complete": True, "failure": None, "storage_bytes": 24576, "records": attempts}
            ],
        },
    )
    sender_rows = [
        {
            "pid": i + 1,
            "started_ns": (500 + i) * 10**9,
            "ended_ns": (500 + i) * 10**9 + 100,
            "user_ns": 12,
            "system_ns": 13,
            "peak_rss": 1024,
            "input_blocks": 0,
            "output_blocks": 0,
            "exit_code": 0,
            "interrupted": 0,
        }
        for i in range(2)
    ]
    write(
        o / "diagnostics/sender/trace.json",
        {
            "schema": "openswarm.viewer-sender-intervals.v1",
            "ok": True,
            "failure": None,
            "admitted": 2,
            "completed": 2,
            "records": sender_rows,
            "storage_bytes": 81920,
            "started_ns": 498 * 10**9,
            "ended_ns": 601 * 10**9,
            "cpu_ns": 17,
            "peak_rss": 1024,
        },
    )
    renders = [
        {
            "thread": 1,
            "start_ns": (500 + i * 5) * 10**9,
            "acquired_ns": (500 + i * 5) * 10**9 + 10,
            "end_ns": (500 + i * 5) * 10**9 + 100,
            "cpu_start_ns": i * 100,
            "cpu_acquired_ns": i * 100 + 5,
            "cpu_end_ns": i * 100 + 50,
            "ok": 1,
            "lock_acquired": 1,
        }
        for i in range(20)
    ]
    write(
        o / "diagnostics/render/trace.json",
        {
            "schema": "openswarm.metrics-render-intervals.v1",
            "ok": True,
            "failure": None,
            "profile": True,
            "request_workers_joined": True,
            "source_sha256": "a" * 64,
            "started_ns": 498 * 10**9,
            "ended_ns": 601 * 10**9,
            "intervals": {
                "schema": "openswarm.metrics-render-intervals.v1",
                "complete": True,
                "capacity": 4096,
                "storage_bytes": 294912,
                "records": renders,
            },
        },
    )
    write(
        o / "diagnostics/finished.json",
        {"finished": True, "sender_processes": [], "source_drift": []},
    )
    write(
        o / "mirror-readback.json",
        {
            "matched": True,
            "run": run,
            "local_senders": [],
            "remote_senders": [],
            "local_files": [{"path": "fixture", "sha256": "fixture"}],
            "remote_files": [{"path": "fixture", "sha256": "fixture"}],
        },
    )
    bind_manifest(export, tree)
    return b, o, export, tree


def bind_manifest(export, tree):
    manifest = json.loads((export / "manifest.json").read_text())
    manifest["files"] = {
        str(p.relative_to(export)): hashlib.sha256(p.read_bytes()).hexdigest()
        for p in tree.rglob("*")
        if p.is_file()
    }
    write(export / "manifest.json", manifest)


def configure_confirmation(paths, mode):
    import importlib.util

    spec = importlib.util.spec_from_file_location(
        "campaign", SOURCE / "src/e2e/performance/data-pipeline/metrics_campaign.py"
    )
    campaign = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(campaign)
    b, o, *_ = paths
    plan = json.loads((b / "pilot-plan.json").read_text())
    plan["experiment"] = campaign.CONFIRMATION
    plan["allocation"] = campaign.allocation(plan)
    write(b / "pilot-plan.json", plan)
    armed = json.loads((o / "armed.json").read_text())
    armed.update(
        experiment=campaign.CONFIRMATION,
        mode=mode,
        metrics_enabled=mode == "on",
        host_diagnostics=False,
        sender_config_sha256=None,
    )
    if mode == "off":
        armed["main_pids"] = dict.fromkeys(armed["main_pids"], 0)
        sample_path = o / "diagnostics/observer/samples.jsonl"
        samples = [json.loads(line) for line in sample_path.read_text().splitlines()]
        for sample in samples:
            for value in sample["services"].values():
                value.update(
                    {"cgroup.procs": None, "rss_kib": 0, "memory.current": None, "cpu.stat": None}
                )
        rows(sample_path, samples)
        (o / "diagnostics/observer/scrapes.json").unlink()
    write(o / "armed.json", armed)
    write(o / "diagnostics/observer/receipt.json", {"ok": True, "enabled": mode == "on"})
    viewer = json.loads((o / "viewer-attempts.json").read_text())
    viewer.update(profile=False, sender_config_sha256=None)
    write(o / "viewer-attempts.json", viewer)
    (o / "diagnostics/render/trace.json").unlink()
    (o / "diagnostics/sender/trace.json").unlink()


class CombinedAcceptance(unittest.TestCase):
    def check(self, mutation=None, *, mode="on", expect_success=False, confirmation=False):
        with tempfile.TemporaryDirectory(prefix="metrics-accept-test-") as tmp:
            root = Path(tmp).resolve()
            run = "metricsconfirm-p1-" + mode if confirmation else RUN
            paths = fixture(root, run)
            if confirmation:
                configure_confirmation(paths, mode)
            if mutation:
                mutation(*paths)
            out = paths[1]
            write(
                out / "diagnostic-readback.json",
                {
                    "complete": True,
                    "errors": [],
                    "sha256": {
                        str(p.relative_to(out / "diagnostics")): hashlib.sha256(
                            p.read_bytes()
                        ).hexdigest()
                        for p in (out / "diagnostics").rglob("*")
                        if p.is_file()
                    },
                },
            )
            result = subprocess.run(
                [
                    sys.executable,
                    "-IB",
                    str(root / "src/e2e/performance/data-pipeline/metrics_pilot_accept.py"),
                    str(paths[0]),
                    run,
                    mode,
                ],
                cwd=root,
                capture_output=True,
                text=True,
            )
            if mutation and not expect_success:
                self.assertNotEqual(result.returncode, 0)
            else:
                self.assertEqual(result.returncode, 0, result.stderr)

    def test_complete_fixture(self):
        self.check()

    def test_conduct_requires_clean_reaped_viewer(self):
        for code, forced in ((0, False), (1, False), (0, True)):
            with self.subTest(code=code, forced=forced):

                def mutate(b, o, *_):
                    plan = json.loads((b / "pilot-plan.json").read_text())
                    write(b / "pilot-plan.json", plan | {"operator_action": "conduct"})
                    write(o / "execute-admission.json", {"conduct": True})
                    write(o / "viewer-child.json", {"code": code, "forced_stop": forced})

                self.check(mutate, expect_success=code == 0 and not forced)

    def test_conduct_rejects_missing_child_receipt(self):
        def mutate(b, o, *_):
            plan = json.loads((b / "pilot-plan.json").read_text())
            write(b / "pilot-plan.json", plan | {"operator_action": "conduct"})
            write(o / "execute-admission.json", {"conduct": True})

        self.check(mutate)

    def test_wrong_scrape_target(self):
        def mutate(b, o, *_):
            path = o / "diagnostics/observer/scrapes.json"
            data = json.loads(path.read_text())
            data["data"]["result"][0]["metric"]["instance"] = "127.0.0.1:9100"
            write(path, data)

        self.check(mutate)

    def test_complete_uninstrumented_fixture(self):
        def disable(b, o, *_):
            path = b / "pilot-plan.json"
            value = json.loads(path.read_text())
            value["allocation"][0]["mode"] = "off"
            write(path, value)
            path = o / "armed.json"
            value = json.loads(path.read_text())
            value.update(mode="off", sender_config_sha256=None)
            write(path, value)
            path = o / "viewer-attempts.json"
            value = json.loads(path.read_text())
            value.update(profile=False, sender_config_sha256=None)
            write(path, value)
            (o / "diagnostics/render/trace.json").unlink()
            (o / "diagnostics/sender/trace.json").unlink()

        self.check(disable, mode="off", expect_success=True)

    def test_complete_confirmation_both_conditions(self):
        for mode in ("on", "off"):
            with self.subTest(mode=mode):
                self.check(mode=mode, confirmation=True)

    def test_confirmation_rejects_metrics_process_in_off(self):
        def mutate(b, o, *_):
            path = o / "diagnostics/observer/samples.jsonl"
            value = [json.loads(line) for line in path.read_text().splitlines()]
            value[40]["services"]["prometheus"]["cgroup.procs"] = "456\n"
            rows(path, value)

        self.check(mutate, mode="off", confirmation=True)

    def test_confirmation_rejects_off_scrape(self):
        self.check(
            lambda b, o, *_: write(o / "diagnostics/observer/scrapes.json", {}),
            mode="off",
            confirmation=True,
        )

    def test_confirmation_rejects_wrong_observer_condition(self):
        self.check(
            lambda b, o, *_: write(
                o / "diagnostics/observer/receipt.json", {"ok": True, "enabled": False}
            ),
            confirmation=True,
        )

    def test_confirmation_rejects_host_trace(self):
        self.check(
            lambda b, o, *_: write(o / "diagnostics/render/trace.json", {}), confirmation=True
        )

    def test_confirmation_requires_every_declared_pair(self):
        def mutate(b, *_):
            p = b / "pilot-plan.json"
            value = json.loads(p.read_text())
            value["allocation"].pop()
            write(p, value)

        self.check(mutate, confirmation=True)

    def test_wrong_spec(self):
        def mutate(b, *_):
            p = b / "native-host-runs" / RUN / "config.json"
            x = json.loads(p.read_text())
            x["spec"]["sha256"] = "wrong"
            write(p, x)

        self.check(mutate)

    def test_clock_jump(self):
        def mutate(b, o, *_):
            p = o / "diagnostics/observer/samples.jsonl"
            x = [json.loads(s) for s in p.read_text().splitlines()]
            x[50]["at_ns"] += 11000000
            rows(p, x)

        self.check(mutate)

    def test_clock_ends_before_transport(self):
        def mutate(b, o, *_):
            p = o / "diagnostics/observer/samples.jsonl"
            x = [json.loads(s) for s in p.read_text().splitlines()]
            rows(p, x[:70])

        self.check(mutate)

    def test_failed_scrape(self):
        def mutate(b, o, *_):
            p = o / "diagnostics/observer/scrapes.json"
            x = json.loads(p.read_text())
            x["data"]["result"][0]["values"][4][1] = "0"
            write(p, x)

        self.check(mutate)

    def test_restarted_service(self):
        def mutate(b, o, *_):
            p = o / "diagnostics/observer/samples.jsonl"
            x = [json.loads(s) for s in p.read_text().splitlines()]
            x[50]["services"]["openswarm-exporter"]["cgroup.procs"] = "456\n"
            rows(p, x)

        self.check(mutate)

    def test_truncated_episode(self):
        def mutate(b, o, e, t):
            p = t / "evidence/receipts/event-1.json"
            x = json.loads(p.read_text())
            x["fact"]["truncated"] = True
            write(p, x)
            bind_manifest(e, t)

        self.check(mutate)

    def test_mismatched_history(self):
        def mutate(b, o, *_):
            p = o / "armed.json"
            x = json.loads(p.read_text())
            x["history_sha256"] = "changed"
            write(p, x)

        self.check(mutate)

    def test_changed_export_bytes(self):
        self.check(lambda b, o, e, t: (t / "witness/events.jsonl").write_text(""))

    def test_unlisted_export_file(self):
        self.check(lambda b, o, e, t: (t / "extra").write_text("unlisted"))

    def test_manifest_escape(self):
        def mutate(b, o, e, t):
            p = e / "manifest.json"
            v = json.loads(p.read_text())
            v["files"]["../escape"] = "x"
            write(p, v)

        self.check(mutate)

    def test_diagnostic_failure(self):
        def mutate(b, o, e, t):
            p = o / "diagnostics/sender/trace.json"
            v = json.loads(p.read_text())
            v["completed"] = 1
            write(p, v)

        self.check(mutate)

    def test_mirror_mismatch(self):
        def mutate(b, o, e, t):
            p = o / "mirror-readback.json"
            v = json.loads(p.read_text())
            v["remote_files"] = []
            write(p, v)

        self.check(mutate)

    def test_cleanup_failure(self):
        def mutate(b, o, e, t):
            p = o / "diagnostics/finished.json"
            v = json.loads(p.read_text())
            v["finished"] = False
            write(p, v)

        self.check(mutate)

    def test_source_drift(self):
        def mutate(b, o, e, t):
            p = o / "diagnostics/finished.json"
            v = json.loads(p.read_text())
            v["source_drift"] = ["changed"]
            write(p, v)

        self.check(mutate)

    def test_manifest_symlink(self):
        def mutate(b, o, e, t):
            p = t / "witness/events.jsonl"
            original = p.read_bytes()
            p.unlink()
            target = b / "events-copy"
            target.write_bytes(original)
            p.symlink_to(target)

        self.check(mutate)


if __name__ == "__main__":
    unittest.main()
