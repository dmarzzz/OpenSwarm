"""Operate the fixed diagnostic pilot on its separately provisioned owned lease.

The frozen plan is operator-owned input. Admission checks are separate from
cleanup: failed experiments and expired leases still permit owned shutdown and
evidence collection. This helper never provisions infrastructure or publishes code.
"""

import argparse
from contextlib import contextmanager
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shlex
import signal
import socket
import stat
import subprocess
import sys
import time
from types import SimpleNamespace
import urllib.request

ROOT = Path(__file__).resolve().parents[4]
SOURCE = Path(__file__).resolve().parent
REMOTE = "/opt/openswarm-metrics-trace"


def need(value, message):
    if not value:
        raise RuntimeError(message)


def read(path):
    return json.loads(Path(path).read_text())


def digest(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def save(path, value):
    with Path(path).open("x") as stream:
        os.chmod(path, 0o600)
        json.dump(value, stream, indent=2, sort_keys=True)
        stream.write("\n")


@contextmanager
def cleanup_signals():
    """The first termination request enters bounded cleanup; later ones cannot skip it."""
    previous = {number: signal.getsignal(number) for number in (signal.SIGINT, signal.SIGTERM)}

    def interrupted(number, _frame):
        for current in previous:
            signal.signal(current, signal.SIG_IGN)
        raise InterruptedError("operator interrupted by " + signal.Signals(number).name)

    try:
        for number in previous:
            signal.signal(number, interrupted)
        yield
    finally:
        for number, handler in previous.items():
            signal.signal(number, handler)


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


campaign = load("metrics_campaign", SOURCE / "metrics_campaign.py")


def allocation(config=None):
    return campaign.allocation(config)


def identity(pid):
    result = subprocess.run(
        ["ps", "-p", str(pid), "-o", "lstart=", "-o", "stat="],
        capture_output=True,
        text=True,
        check=False,
    )
    if result.returncode or not result.stdout.strip():
        return None
    fields = result.stdout.split()
    if fields[-1].startswith("Z"):
        return None
    return " ".join(fields[:-1])


def local_senders(run, ssh_config):
    """Inspect only SSH/rsync commands; never retain command lines or kill a census."""
    listing = subprocess.check_output(["ps", "-axo", "pid=", "-o", "comm="], text=True)
    result = []
    for line in listing.splitlines():
        fields = line.strip().split(None, 1)
        if len(fields) != 2 or Path(fields[1]).name not in ("ssh", "rsync", "openrsync"):
            continue
        pid = int(fields[0])
        command = subprocess.run(
            ["ps", "-p", str(pid), "-o", "args="], capture_output=True, text=True, check=False
        ).stdout
        try:
            args = shlex.split(command)
        except ValueError:
            raise RuntimeError("unparseable transfer process census") from None
        if (
            str(ssh_config) in args
            or "osw-" + run in args
            or any(a.startswith("osw-" + run + ":") for a in args)
        ):
            started = identity(pid)
            if started:
                result.append({"pid": pid, "started": started, "kind": Path(fields[1]).name})
    return result


def inventory(root):
    need(root.is_dir() and not root.is_symlink(), "missing mirror root")
    rows = []
    for path in sorted(root.rglob("*")):
        info = path.lstat()
        if stat.S_ISDIR(info.st_mode):
            continue
        need(stat.S_ISREG(info.st_mode) and info.st_size <= 256 << 20, "mirror type or bound")
        rows.append(
            {"path": str(path.relative_to(root)), "bytes": info.st_size, "sha256": digest(path)}
        )
        need(len(rows) <= 10000, "mirror count bound")
    return rows


class Pilot:
    def __init__(self, base, index):
        self.base = base.resolve(strict=True)
        self.plan = read(self.base / "pilot-plan.json")
        need(self.plan["allocation"] == allocation(self.plan), "fixed allocation changed")
        need(index in range(len(self.plan["allocation"])), "arm index")
        self.index = index
        self.row = self.plan["allocation"][index]
        self.run, self.mode = self.row["run"], self.row["mode"]
        self.out = self.base / "native-comparison" / self.run
        self.out.mkdir(parents=True, exist_ok=True, mode=0o700)
        need(self.out.stat().st_mode & 0o077 == 0, "private evidence directory")
        self.ops = load("pilot_ops", ROOT / "src/e2e/performance/image-verification-ab/ops.py")
        args = SimpleNamespace(
            lease=self.plan["lease"],
            cloud_root=self.base / "cloud",
            devops=Path(self.plan["devops"]),
        )
        self.owned = self.ops.owned(args)
        self.lease = self.ops.modules(args)[3]
        need(
            read(self.owned.root / "resources.json")["ipv4"] == self.plan["host"],
            "owned host mismatch",
        )
        self.host = "root@" + self.plan["host"]
        self.entry = [
            sys.executable,
            "-IB",
            str(ROOT / "src/host/openswarm-host"),
            "--runs-root",
            str(self.base / "native-host-runs"),
        ]
        self.env = os.environ | {
            "PYTHONDONTWRITEBYTECODE": "1",
            "OPENSWARM_STATE_DIR": str(self.base / "native-state"),
        }

    def gates(self):
        need(digest("/usr/bin/rsync") == self.plan["client_rsync_sha256"], "local rsync changed")
        self.lease.require_live(self.owned, 900, "metrics instrumentation pilot admission")
        need(time.time() <= self.plan["expires_at"] - 900, "final fifteen minutes")
        need(
            subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
            == self.plan["harness_source"],
            "harness revision changed",
        )
        need(
            not subprocess.check_output(["git", "status", "--porcelain"], cwd=ROOT), "dirty harness"
        )
        for name, sha in self.plan["scripts"].items():
            need(digest(self.base / name) == sha, "script changed")
        for name, sha in self.plan["source_files"].items():
            need(digest(ROOT / name) == sha, "source changed")
        need(
            self.ops.ssh(self.owned, "cat /proc/sys/kernel/random/boot_id").strip()
            == self.plan["boot_id"],
            "host reboot",
        )
        review = read(self.base / "pilot-review.json")
        need(
            review["approved"] and review["plan_sha256"] == digest(self.base / "pilot-plan.json"),
            "frozen plan review required",
        )
        smoke = read(self.base / "linux-smoke.json")
        need(
            smoke["passed"] and smoke["campaign_sha256"] == self.plan["campaign_sha256"],
            "Linux diagnostic smoke required",
        )
        need(self.remote("quiescence")["quiet"], "competing work on test host")
        if self.index:
            prior = self.base / "native-comparison" / self.plan["allocation"][self.index - 1]["run"]
            need(
                read(prior / "accepted.json")["accepted"]
                and read(prior / "archived.json")["archived"],
                "previous arm incomplete",
            )

    def remote(self, action, timeout=90):
        argv = [
            "/usr/bin/python3",
            "-IB",
            REMOTE + "/stage/metrics_pilot_remote.py",
            action,
            "--campaign",
            REMOTE + "/campaign.json",
            "--campaign-sha256",
            self.plan["campaign_sha256"],
            "--run",
            self.run,
        ]
        return json.loads(self.ops.ssh(self.owned, shlex.join(argv), timeout=timeout))

    def command(self, action, argv, timeout):
        save(
            self.out / (action + ".intent.json"),
            {
                "argv": argv,
                "source": self.plan["source"],
                "started_at": time.time(),
                "timeout": timeout,
            },
        )
        start = time.monotonic()
        code, error = None, None
        process = None
        try:
            with (
                (self.out / (action + ".stdout")).open("xb") as out,
                (self.out / (action + ".stderr")).open("xb") as err,
            ):
                process = subprocess.Popen(
                    argv, cwd=ROOT, env=self.env, stdout=out, stderr=err, start_new_session=True
                )
                code = process.wait(timeout=timeout)
        except BaseException as exc:
            error = type(exc).__name__
            if process is not None:
                try:
                    os.killpg(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                process.wait(timeout=10)
        save(
            self.out / (action + ".receipt.json"),
            {"code": code, "error": error, "elapsed": time.monotonic() - start},
        )
        need(code == 0 and error is None, action + " failed; original logs retained")

    def setup(self):
        self.gates()
        kit = read(self.base / "native-build/kit.json")
        need(
            kit["commit"] == self.plan["source"]
            and kit["kit_digest"] == self.plan["kit_digest"]
            and digest(Path(kit["kit"]) / "kit.json") == kit["kit_digest"],
            "kit identity",
        )
        self.command(
            "setup",
            self.entry
            + [
                "setup",
                self.run,
                "--host",
                self.host,
                "--identity",
                str(self.owned.keys / "bootstrap_ed25519"),
                "--known-hosts",
                str(self.owned.keys / "known_hosts"),
                "--spec",
                str(self.base / "native-spec.toml"),
                "--kit",
                kit["kit"],
                "--kit-digest",
                kit["kit_digest"],
                "--kit-on-host",
                kit["kit_on_host"],
                "--resolver",
                "host",
            ],
            900,
        )
        self.command(
            "prepare",
            [
                sys.executable,
                "-IB",
                str(SOURCE / "metrics_pilot_operator.py"),
                str(self.base),
                "prepare",
                str(self.index),
            ],
            900,
        )

    def prepare(self):
        self.gates()
        sys.path.insert(0, str(ROOT / "src/host"))
        from oswhost import cli, workflow

        os.environ.update(self.env)
        run = cli.open_run(self.base / "native-host-runs", self.run)

        class Ready(Exception):
            pass

        def before(name):
            if name == "execute":
                raise Ready()

        try:
            workflow.phase(run, "run", before=before)
        except Ready:
            pass
        else:
            raise RuntimeError("missing execute boundary")
        need(
            all(run.ok(x) for x in ("prepare", "register", "egress"))
            and run.receipt("execute") is None,
            "incomplete preparation",
        )

    def arm(self):
        self.gates()
        need(read(self.out / "prepare.receipt.json")["code"] == 0, "prepare first")
        save(self.out / "armed.json", self.remote("arm"))

    def view(self):
        self.gates()
        armed = read(self.out / "armed.json")
        need(armed["armed"], "arm first")
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", self.plan["port"]))
        sys.path.insert(0, str(ROOT / "src/host"))
        from oswhost import cli, workflow

        run = cli.open_run(self.base / "native-host-runs", self.run)
        viz = workflow.stage_viewer(
            workflow.viewer_source(env={}, carried=ROOT / "src/viewer"),
            root=self.base / "viewer-state",
        )
        need(
            digest(viz) == self.plan["source_files"]["src/viewer/tap/osviz.py"],
            "staged viewer hash",
        )
        native = workflow.viewer_command(run, viz, port=self.plan["port"])
        argv = [
            sys.executable,
            "-IB",
            str(SOURCE / "viewer_trace.py"),
            "--viewer-source",
            str(viz),
            "--viewer-sha256",
            digest(viz),
            "--output",
            str(self.out / "viewer-attempts.json"),
        ]
        if campaign.conditions(self.plan, self.mode)[1]:
            argv += [
                "--sender-directory",
                REMOTE + "/" + self.run,
                "--sender-config-sha256",
                armed["sender_config_sha256"],
            ]
        argv += ["--", *native["argv"][4:]]
        save(
            self.out / "viewer-launch.json",
            {
                "pid": os.getpid(),
                "started": identity(os.getpid()),
                "argv": argv,
                "cache": str(viz.parent.parent / ".remote-cache" / ("osw-" + self.run) / self.run),
                "ssh_config": str(run.root / "ssh_config"),
                "at": time.time(),
            },
        )
        os.environ.update(self.env | native["env"])
        os.execv(sys.executable, argv)

    def browser(self, observation, tab):
        self.gates()
        need(observation and tab, "actual browser observation and tab required")
        text = observation.read_text()
        need(
            self.run in text and self.plan["host"] in text and "STARTING" in text,
            "browser did not show the prepared host/run",
        )
        need(0 <= time.time() - observation.stat().st_mtime <= 60, "stale browser observation")
        config = read(self.base / "native-host-runs" / self.run / "config.json")

        def api(name):
            with urllib.request.urlopen(
                f"http://127.0.0.1:{self.plan['port']}/api/" + name, timeout=5
            ) as response:
                return json.load(response)

        where, runs = api("where"), api("runs")
        found = [r for r in runs if r["name"] == self.run]
        need(
            where["kind"] == "ssh"
            and where["name"] == self.run
            and where["ip"] == self.plan["host"]
            and len(found) == 1
            and found[0]["agents"] == 10
            and found[0]["sandbox"] == "firecracker",
            "live viewer binding",
        )
        need(
            not list(
                (self.base / "native-host-runs" / self.run / "receipts").glob("*-execute.json")
            ),
            "viewer connected after execution",
        )
        save(self.out / "browser-fresh.json", {"observed": text, "tab": tab, "at": time.time()})
        # The waiting executor must never observe a partially written receipt.
        # Link after close publishes atomically without replacing prior evidence.
        pending = self.out / "viewer-connected.pending.json"
        save(
            pending,
            {
                "connected": True,
                "browser_verified": True,
                "run": self.run,
                "rid": config["rid"],
                "host": self.host,
                "at": time.time(),
                "where": where,
                "run_readback": found[0],
                "browser_sha256": digest(self.out / "browser-fresh.json"),
            },
        )
        os.link(pending, self.out / "viewer-connected.json")
        pending.unlink()

    def stop_viewer(self):
        launch = read(self.out / "viewer-launch.json")
        pid = launch["pid"]
        current = identity(pid)
        if current is not None:
            need(current == launch["started"], "viewer PID reused; refusing signal")
            args = subprocess.check_output(["ps", "-p", str(pid), "-o", "args="], text=True)
            need(
                str(SOURCE / "viewer_trace.py") in shlex.split(args)
                and str(self.out / "viewer-attempts.json") in shlex.split(args),
                "viewer identity mismatch",
            )
            os.kill(pid, signal.SIGTERM)
            deadline = time.monotonic() + 110
            while identity(pid) == current:
                need(time.monotonic() < deadline, "viewer stop deadline")
                time.sleep(0.2)
        receipt = read(self.out / "viewer-attempts.json")
        need(receipt["ok"], "viewer attempt failure")
        need(not local_senders(self.run, launch["ssh_config"]), "local transfer remains")

    def settle_mirror(self):
        launch = read(self.out / "viewer-launch.json")
        remote = self.remote("inventory")["files"]
        need(remote, "empty remote mirror inventory")
        deadline = time.monotonic() + 40
        while inventory(Path(launch["cache"])) != remote:
            need(time.monotonic() < deadline, "mirror convergence deadline")
            time.sleep(0.2)
        self.stop_viewer()
        local = inventory(Path(launch["cache"]))
        remote = self.remote("inventory")["files"]
        local_census = local_senders(self.run, launch["ssh_config"])
        remote_census = self.remote("census")["sender_processes"]
        need(
            local == remote and not local_census and not remote_census,
            "final mirror or sender mismatch",
        )
        save(
            self.out / "mirror-readback.json",
            {
                "matched": True,
                "run": self.run,
                "local_files": local,
                "remote_files": remote,
                "local_senders": local_census,
                "remote_senders": remote_census,
                "at": time.time(),
            },
        )

    def finish(self):
        errors = []
        try:
            self.settle_mirror()
        except Exception as error:
            errors.append({"operation": "mirror", "error": str(error)})
            try:
                self.stop_viewer()
            except Exception as stopping:
                errors.append({"operation": "stop_viewer", "error": str(stopping)})
        try:
            result = self.remote("finish", timeout=120)
            save(self.out / "finish-remote.json", result)
            need(result["finished"], "remote diagnostics failed")
        except Exception as error:
            errors.append({"operation": "finish", "error": str(error)})
        # Always attempt bounded readback, even after earlier failures. Remote
        # evidence errors are retained; they never permit advancing the allocation.
        try:
            data = self.remote("readback")
            for name, value in data["files"].items():
                relative = Path(name)
                need(not relative.is_absolute() and ".." not in relative.parts, "readback path")
                need(
                    hashlib.sha256(value.encode()).hexdigest() == data["sha256"][name],
                    "readback digest",
                )
                path = self.out / "diagnostics" / relative
                path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
                with path.open("x") as stream:
                    stream.write(value)
            save(
                self.out / "diagnostic-readback.json",
                {"sha256": data["sha256"], "complete": data["complete"], "errors": data["errors"]},
            )
            need(data["complete"], "incomplete diagnostic readback")
        except Exception as error:
            errors.append({"operation": "readback", "error": str(error)})
        save(self.out / "finish.receipt.json", {"ok": not errors, "errors": errors})
        need(not errors, "finish failed; retained errors")

    def wait_for_browser(self, viewer=None):
        """Bound the UI handoff by the existing preparation window, even on clock rollback."""
        prepared = read(self.base / "native-host-runs" / self.run / "receipts/08-egress.json")
        remaining = prepared["finished_at"] + 120 - time.time()
        need(0 < remaining <= 120, "prepared run aged past execution guard")
        deadline = time.monotonic() + remaining
        print(
            json.dumps({"waiting_for_browser": self.run, "remaining_seconds": remaining}),
            flush=True,
        )
        while True:
            remaining = deadline - time.monotonic()
            need(remaining > 0, "browser connection deadline")
            need(viewer is None or viewer.poll() is None, "viewer exited before browser connection")
            if (self.out / "viewer-connected.json").is_file():
                return deadline
            time.sleep(min(0.2, remaining))

    def launch_viewer(self):
        """Retain a direct child handle; no agent handoff occurs after preparation."""
        argv = [
            sys.executable,
            "-IB",
            str(SOURCE / "metrics_pilot_operator.py"),
            str(self.base),
            "view",
            str(self.index),
        ]
        with (
            (self.out / "viewer.stdout").open("xb") as out,
            (self.out / "viewer.stderr").open("xb") as err,
        ):
            return subprocess.Popen(
                argv, cwd=ROOT, env=self.env, stdout=out, stderr=err, start_new_session=True
            )

    def reap_viewer(self, viewer):
        """Reap only this operation's direct child and its owned process group."""
        forced = viewer.poll() is None
        if forced:
            # A live, unreaped direct child pins its PID. Never derive this signal
            # target from a persisted PID or a process-name census.
            try:
                os.killpg(viewer.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                viewer.wait(timeout=10)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(viewer.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
        code = viewer.wait(timeout=10)
        save(self.out / "viewer-child.json", {"code": code, "forced_stop": forced})
        need(code == 0 and not forced, "viewer child did not finish cleanly")

    def execute(self, wait_for_browser=False, prepare_and_view=False):
        # Claim once before entering the cleanup-owning region. A second caller
        # must never recover/close the first caller's still-active run.
        need(
            not any(
                (self.out / name).exists()
                for name in ("run.intent.json", "failure.json", "accepted.json")
            ),
            "execution already attempted",
        )
        save(
            self.out / "execute-admission.json",
            {"pid": os.getpid(), "conduct": prepare_and_view},
        )
        failure, errors = None, []
        deadline, viewer = None, None
        try:
            if prepare_and_view:
                need(wait_for_browser, "conduct requires actual browser verification")
                self.setup()
                self.arm()
                viewer = self.launch_viewer()
            self.gates()
            if wait_for_browser:
                deadline = self.wait_for_browser(viewer)
                # Recheck lease, source, host and prior-arm state after the wait.
                self.gates()
            prepared = read(self.base / "native-host-runs" / self.run / "receipts/08-egress.json")
            need(
                0 <= time.time() - prepared["finished_at"] <= 120,
                "prepared run aged past execution guard",
            )
            view = read(self.out / "viewer-connected.json")
            config = read(self.base / "native-host-runs" / self.run / "config.json")
            need(
                view["connected"]
                and view["browser_verified"]
                and view["run"] == self.run
                and view["rid"] == config["rid"]
                and view["host"] == self.host
                and 0 <= time.time() - view["at"] <= 300,
                "fresh connected viewer required",
            )
            if deadline is not None:
                need(time.monotonic() < deadline, "browser connection deadline")
            self.command("run", self.entry + ["run", self.run], 480)
        except BaseException as error:
            failure = str(error) or type(error).__name__
            try:
                self.command("recover", self.entry + ["recover", self.run], 180)
            except Exception as recovery:
                errors.append({"operation": "recover", "error": str(recovery)})
        for operation, timeout in [("export", 180), ("close", 120)]:
            try:
                self.command(operation, self.entry + [operation, self.run], timeout)
            except Exception as error:
                errors.append({"operation": operation, "error": str(error)})
        try:
            self.finish()
        except Exception as error:
            errors.append({"operation": "finish", "error": str(error)})
        if viewer is not None:
            try:
                self.reap_viewer(viewer)
            except Exception as error:
                errors.append({"operation": "reap_viewer", "error": str(error)})
        if failure or errors:
            save(self.out / "failure.json", {"original": failure, "cleanup_errors": errors})
            raise RuntimeError("experiment failed; original failure and cleanup retained")
        self.command(
            "audit",
            [
                sys.executable,
                "-IB",
                str(SOURCE / "metrics_pilot_accept.py"),
                str(self.base),
                self.run,
                self.mode,
            ],
            60,
        )

    def archive(self):
        # No admission gate here: owned preservation/cleanup remains available
        # after expiry. Only successful runs may count toward a completed pair.
        need(read(self.out / "accepted.json")["accepted"], "acceptance required")
        script = (
            "RUN="
            + repr(self.run)
            + "\n"
            + """
import json,subprocess
from pathlib import Path
clean=json.loads(subprocess.check_output(['python3','-I','/root/openswarm-host/cleanup_check.py','--run-id',RUN],text=True))
assert clean['ok'] and clean['services_stopped']
assert not any(clean[k] for k in ['guest_cgroups','guest_netns','jail_dirs','jail_mounts','vmm_processes'])
source=Path('/var/lib/openswarm')/RUN
destination=Path('/opt/openswarm-metrics-trace/retained')/RUN
destination.parent.mkdir(exist_ok=True)
assert source.is_dir() and not source.is_symlink() and not destination.exists()
source.rename(destination)
assert not source.exists() and destination.is_dir()
print(json.dumps({'archived':True,'source':str(source),'retained':str(destination),'cleanup':clean}))
"""
        )
        save(
            self.out / "archived.json",
            json.loads(self.ops.ssh(self.owned, "python3 -IB -", script=script)),
        )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", type=Path)
    parser.add_argument(
        "action",
        choices=(
            "setup",
            "prepare",
            "arm",
            "view",
            "browser",
            "execute",
            "conduct",
            "finish",
            "archive",
        ),
    )
    parser.add_argument("index", type=int)
    parser.add_argument("--observation", type=Path)
    parser.add_argument("--tab")
    parser.add_argument(
        "--wait-for-browser",
        action="store_true",
        help="execute only: wait within the preparation window for the verified browser receipt",
    )
    args = parser.parse_args()
    if args.wait_for_browser and args.action != "execute":
        parser.error("--wait-for-browser requires execute")
    pilot = Pilot(args.base, args.index)
    if args.action == "browser":
        pilot.browser(args.observation, args.tab)
    elif args.action == "conduct":
        with cleanup_signals():
            pilot.execute(wait_for_browser=True, prepare_and_view=True)
    elif args.action == "execute":
        with cleanup_signals():
            pilot.execute(wait_for_browser=args.wait_for_browser)
    else:
        getattr(pilot, args.action)()
    print(json.dumps({"action": args.action, "run": pilot.run, "ok": True}))


if __name__ == "__main__":
    main()
