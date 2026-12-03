#!/usr/bin/env python3
"""Synthetic SSH viewer transfer profile; requires explicit owned-host inputs.

No installed service, live run directory or credential content is read. Remote
scratch is exclusive and retained. Sender CPU excludes SSH encryption and the
local receiver/UI. See RSYNC.md before running.
"""
import argparse
import ast
import base64
import fnmatch
import hashlib
import importlib.util
import ipaddress
import json
import os
from pathlib import Path
import random
import re
import shlex
import signal
import subprocess
import time

SCHEMA = "openswarm.viewer-sender-profile.v1"
PREFIX = "/opt/openswarm-observer-profile/"
PHASES = ("initial", "append", "unchanged")
ENV = {"PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", "PYTHONDONTWRITEBYTECODE": "1"}
TIME_FORMAT = ('{"wall_s":%e,"user_s":%U,"system_s":%S,"max_rss_kib":%M,'
               '"input_blocks":%I,"output_blocks":%O,"voluntary_switches":%w,'
               '"involuntary_switches":%c,"exit_code":%x}')
SETUP = r'''
import base64,hashlib,json,os,pathlib,sys
raw=sys.stdin.buffer.read((2<<20)+1)
assert len(raw)<=2<<20
c=json.loads(raw); p=pathlib.Path(c['root'])
assert os.geteuid()==0 and str(p.parent)=='/opt/openswarm-observer-profile'
assert p.name and all(x in 'abcdefghijklmnopqrstuvwxyz0123456789-' for x in p.name)
parent=p.parent
if not parent.exists(): parent.mkdir(mode=0o700)
assert not parent.is_symlink() and parent.stat().st_uid==0 and parent.stat().st_mode&0o077==0
p.mkdir(mode=0o700)
assert set(c['sources'])=={'rsync_profile.py','observer_profile.py'}
for name,item in c['sources'].items():
 data=base64.b64decode(item['data'],validate=True)
 assert len(data)<=1<<20 and hashlib.sha256(data).hexdigest()==item['sha256']
 with (p/name).open('xb') as f: f.write(data)
 os.chmod(p/name,0o400)
with (p/'inputs.json').open('x') as f: json.dump(c,f,sort_keys=True)
print(json.dumps({'installed':True,'root':str(p)}))
'''


def need(value, reason):
    if not value:
        raise RuntimeError(reason)


def sha(path):
    h = hashlib.sha256()
    with Path(path).open("rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def load(path):
    spec = importlib.util.spec_from_file_location("pinned_observer_helpers", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


CONTROLLER_TEMP_HIDE = "H /controller/evidence/controller-run.rc.tmp"


def projection_rules(rules):
    """Accept the native allowlist and its one exact sender-only exception."""
    need(isinstance(rules, list) and 1 <= len(rules) <= 64 and rules[-1] == "- *", "native filter shape")
    hidden = {CONTROLLER_TEMP_HIDE[3:]} if rules[:1] == [CONTROLLER_TEMP_HIDE] else set()
    included = rules[1:-1] if hidden else rules[:-1]
    need(all(isinstance(x, str) and x.startswith("+ /") and ".." not in x and "?" not in x
             and "[" not in x and "***" not in x for x in included), "unsupported filter form")
    return hidden, included


def native_filters(path):
    tree = ast.parse(Path(path).read_text())
    classes = [x for x in tree.body if isinstance(x, ast.ClassDef) and x.name == "Remote"]
    need(len(classes) == 1, "unique Remote class required")
    nodes = [x.value for x in classes[0].body if isinstance(x, ast.Assign)
             and any(isinstance(t, ast.Name) and t.id == "NATIVE_FILTER" for t in x.targets)]
    need(len(nodes) == 1, "unique native filter required")
    rules = ast.literal_eval(nodes[0])
    projection_rules(rules)
    return rules


def projected(files, rules):
    hidden, included = projection_rules(rules)
    return [item for item in files if item["path"] not in hidden
            and any(fnmatch.fnmatchcase(item["path"], r[3:]) for r in included)]


def same_files(actual, expected):
    need(actual == expected, "source/destination file inventory mismatch")


def body_rows(seed, count):
    rng = random.Random(seed)
    for i in range(count):
        yield (json.dumps({"synthetic": True, "agent": f"agent-{i % 10:04d}",
                           "body": base64.b85encode(rng.randbytes(256)).decode()},
                          sort_keys=True, separators=(",", ":")) + "\n").encode()


def bodies(path, cap, *, append=False):
    # Every row has the same length. Base85 random payloads are less compressible
    # than the repeated event fixtures, while remaining deterministic and inert.
    example = next(body_rows(21, 1))
    count = 100 if append else cap // len(example)
    with path.open("ab" if append else "xb") as stream:
        for row in body_rows(22 if append else 21, count):
            stream.write(row)
    return count


def owned_root(value):
    need(re.fullmatch(re.escape(PREFIX) + r"[a-z0-9][a-z0-9-]{2,47}", value), "remote root outside owned namespace")
    return Path(value)


def remote_context(args):
    root = owned_root(args.root)
    need(os.geteuid() == 0 and root.is_dir() and not root.is_symlink(), "owned root required")
    config = json.loads((root / "inputs.json").read_text())
    for name, source in config["sources"].items():
        need(sha(root / name) == source["sha256"], "remote source changed")
    helper = load(root / "observer_profile.py")
    need(Path("/proc/sys/kernel/random/boot_id").read_text().strip() == config["boot_id"], "boot changed")
    helper.idle_census()
    if (root / "prepared.json").exists():
        for runtime in helper.read(root / "prepared.json")["runtime"].values():
            need(sha(runtime["path"]) == runtime["sha256"], "remote runtime changed")
    return root, config, helper


def remote_prepare(args):
    root, config, helper = remote_context(args)
    fixtures, evidence = root / "fixtures", root / "evidence"
    fixtures.mkdir(mode=0o700)
    evidence.mkdir(mode=0o700)
    inventories = {}
    for name, size in helper.SIZES.items():
        case = fixtures / name
        case.mkdir()
        count = helper.corpus(case / "runs", size, config["epoch"])
        run = case / "runs" / helper.RUN
        receipts = run / "evidence/receipts"
        receipts.mkdir(parents=True)
        for source in (run / "helper").iterdir():
            (receipts / source.name).write_bytes(source.read_bytes())
        body_count = bodies(run / "gateway/bodies.jsonl", size)
        inventories[name] = {"files": helper.inventory(run), "records": count, "body_records": body_count}
    runtime = {name: {"path": f"/usr/bin/{name}", "sha256": sha(f"/usr/bin/{name}")}
               for name in ("rsync", "time", "python3")}
    runtime["rsync"]["version"] = subprocess.check_output(["/usr/bin/rsync", "--version"], env=ENV, text=True)
    result = {"schema": SCHEMA, "ok": True, "host": helper.host_identity(),
              "runtime": runtime, "inventories": inventories}
    helper.save(root / "prepared.json", result)
    print(json.dumps(result))


def remote_append(args):
    root, config, helper = remote_context(args)
    need(args.size in helper.SIZES, "unknown size")
    helper.save(root / "evidence" / f"{args.size}-append-intent.json", {"append_started": True})
    runs = root / "fixtures" / args.size / "runs"
    helper.append(runs, config["epoch"])
    bodies(runs / helper.RUN / "gateway/bodies.jsonl", 0, append=True)
    result = {"files": helper.inventory(runs / helper.RUN)}
    helper.save(root / "evidence" / f"{args.size}-appended.json", result)
    print(json.dumps(result))


def remote_sender(args):
    root, config, helper = remote_context(args)
    need(args.size in helper.SIZES and args.phase in PHASES, "unknown transfer")
    source = str(root / "fixtures" / args.size / "runs" / helper.RUN) + "/"
    argv = args.sender_args[1:] if args.sender_args[:1] == ["--"] else args.sender_args
    need(argv[:2] == ["--server", "--sender"] and argv[-2:] == [".", source]
         and not any(x in argv for x in ("--daemon", "--remove-source-files")), "unexpected sender dispatch")
    output = root / "evidence" / f"{args.size}-{args.phase}"
    output.mkdir(mode=0o700)
    helper.save(output / "intent.json", {"schema": SCHEMA, "argv": argv, "source": source,
                "boot_id": config["boot_id"], "wrapper_pid": os.getpid(),
                "wrapper_proc_stat": Path("/proc/self/stat").read_text(),
                "wrapper_cgroup": Path("/proc/self/cgroup").read_text()})
    def interrupted(signum, _frame):
        raise SystemExit(128 + signum)
    for signum in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT):
        signal.signal(signum, interrupted)
    before = helper.usage()
    start = time.monotonic_ns()
    try:
        # Protocol stdout/stdin pass directly to rsync. Diagnostics are files only.
        code = helper.child_case(["/usr/bin/time", "-q", "-f", TIME_FORMAT, "-o", str(output / "time.json"),
                                  "/usr/bin/rsync", *argv], None, None, timeout=90)
        cost = json.loads((output / "time.json").read_text())
        after = helper.usage()
        helper.save(output / "result.json", {"schema": SCHEMA, "ok": code == 0, "returncode": code,
                    "time": cost, "wrapper_elapsed_ns": time.monotonic_ns() - start,
                    "wrapper_usage_delta": {k: after[k] - before[k] for k in before},
                    "time_sha256": sha(output / "time.json"), "sender_io_coverage": "complete block I/O only",
                    "ssh_encryption_included": False})
        raise SystemExit(code)
    except BaseException as error:
        if not isinstance(error, SystemExit) or error.code != 0:
            helper.save(output / "failure.json", {"error_type": type(error).__name__, "reason": str(error)[:300]})
        raise


def remote_readback(args):
    root, _, helper = remote_context(args)
    result = {}
    for size in helper.SIZES:
        for phase in PHASES:
            path = root / "evidence" / f"{size}-{phase}"
            record = helper.read(path / "result.json")
            need(record["ok"] and record["returncode"] == record["time"]["exit_code"] == 0, "sender failure")
            need(record["time_sha256"] == sha(path / "time.json"), "sender time changed")
            result[f"{size}-{phase}"] = {"result": record, "intent": helper.read(path / "intent.json")}
    print(json.dumps(result))


def transfer_stats(text):
    labels = {"Total bytes sent": "sent_bytes", "Total bytes received": "received_bytes",
              "Total sent": "sent_bytes", "Total received": "received_bytes",
              "Literal data": "literal_bytes", "Matched data": "matched_bytes",
              "Unmatched data": "literal_bytes",
              "Total file size": "file_bytes", "Total transferred file size": "transferred_file_bytes"}
    result = {}
    for row in text.splitlines():
        if ":" not in row:
            continue
        name, value = row.split(":", 1)
        if name in labels:
            match = re.fullmatch(r"\s*([0-9,]+)(?: bytes| B)?\s*", value)
            need(match and labels[name] not in result, "invalid rsync stats")
            result[labels[name]] = int(match[1].replace(",", ""))
    need(set(result) == set(labels.values()), "incomplete rsync stats")
    result["literal_bytes_per_received_byte"] = result["literal_bytes"] / max(1, result["received_bytes"])
    result["received_bytes_per_literal_byte"] = (result["received_bytes"] / result["literal_bytes"]
                                                 if result["literal_bytes"] else None)
    return result


def run(args):
    root = owned_root(args.root)
    need(args.host.startswith("root@"), "explicit root host required")
    ipaddress.ip_address(args.host.removeprefix("root@"))
    need(re.fullmatch(r"[a-f0-9-]{36}", args.boot_id), "explicit boot identity required")
    for path in (args.identity, args.known_hosts):
        need(path.is_file() and not path.is_symlink(), "SSH identity/known-hosts must be regular files")
    need(args.identity.stat().st_mode & 0o077 == 0, "SSH identity must be private")
    helper = load(args.observer_source) if sha(args.observer_source) == args.observer_sha256 else None
    need(helper is not None, "observer source mismatch")
    out = args.output.resolve()
    out.mkdir(mode=0o700)
    try:
        pins = {"observer": helper.pin_copy(args.observer_source, args.observer_sha256, out / "observer_profile.py"),
                "viewer": helper.pin_copy(args.viewer_source, args.viewer_sha256, out / "osviz.py"),
                "harness": helper.pin_copy(__file__, sha(__file__), out / "rsync_profile.py")}
        rules = native_filters(pins["viewer"]["copy"])
        ssh = ["/usr/bin/ssh", "-F", "/dev/null", "-i", str(args.identity.resolve()), "-o", "BatchMode=yes",
               "-o", "IdentitiesOnly=yes", "-o", "StrictHostKeyChecking=yes", "-o", "GlobalKnownHostsFile=/dev/null",
               "-o", f"UserKnownHostsFile={args.known_hosts.resolve()}", "-o", "ConnectTimeout=20"]
        setup = {"root": str(root), "boot_id": args.boot_id, "epoch": int(time.time() * 1000), "sources": {}}
        for name, key in (("rsync_profile.py", "harness"), ("observer_profile.py", "observer")):
            setup["sources"][name] = {"sha256": pins[key]["sha256"],
                                    "data": base64.b64encode(Path(pins[key]["copy"]).read_bytes()).decode()}
        helper.save(out / "intent.json", {"schema": SCHEMA, "sources": pins, "root": str(root),
                    "host": args.host, "boot_id": args.boot_id, "filters": rules,
                    "local_rsync": {"path": "/usr/bin/rsync", "sha256": sha("/usr/bin/rsync"),
                                    "version": subprocess.check_output(["/usr/bin/rsync", "--version"], text=True)},
                    "local_ssh_sha256": sha("/usr/bin/ssh"), "known_hosts_sha256": sha(args.known_hosts)})
        def command(label, remote, stdin=None, timeout=90):
            with (out / f"{label}.stdout").open("xb") as stdout, (out / f"{label}.stderr").open("xb") as stderr:
                result = subprocess.run([*ssh, args.host, remote], input=stdin, stdout=stdout, stderr=stderr,
                                        timeout=timeout, env=ENV, check=False)
            helper.save(out / f"{label}.json", {"returncode": result.returncode})
            need(result.returncode == 0, f"remote phase failed: {label}")
            return helper.read(out / f"{label}.stdout")
        command("install", "python3 -I -B -c " + shlex.quote(SETUP), json.dumps(setup).encode())
        base = ["/usr/bin/python3", "-I", "-B", str(root / "rsync_profile.py"), "--root", str(root)]
        prepared = command("prepare", shlex.join([*base, "--remote", "prepare"]))
        transfers = []
        for size in helper.SIZES:
            expected = projected(prepared["inventories"][size]["files"], rules)
            destination = out / size
            destination.mkdir()
            for phase in PHASES:
                if phase != "initial":
                    time.sleep(2)
                if phase == "append":
                    updated = command(f"{size}-append-source", shlex.join([*base, "--remote", "append", "--size", size]))
                    expected = projected(updated["files"], rules)
                sender = shlex.join([*base, "--remote", "sender", "--size", size, "--phase", phase, "--"])
                argv = ["/usr/bin/rsync", "-az", "--delete", "--stats", "-e", shlex.join(ssh), "--rsync-path", sender]
                for rule in rules:
                    argv.extend(["--filter", rule])
                argv.extend([f"{args.host}:{root}/fixtures/{size}/runs/{helper.RUN}/", str(destination)])
                label = f"{size}-{phase}"
                helper.save(out / f"{label}-intent.json", {"argv": argv, "expected": expected})
                with (out / f"{label}.stdout").open("xb") as stdout, (out / f"{label}.stderr").open("xb") as stderr:
                    rc = helper.child_case(argv, stdout, stderr, timeout=100)
                helper.save(out / f"{label}-exit.json", {"returncode": rc})
                need(rc == 0, "rsync transfer failed")
                need(not any(x.is_symlink() for x in destination.rglob("*")), "symlink in receiver")
                actual = helper.inventory(destination)
                same_files(actual, expected)
                stats = transfer_stats((out / f"{label}.stdout").read_text())
                transfers.append({"case": label, "expected": expected, "actual": actual, "stats": stats})
        senders = command("senders", shlex.join([*base, "--remote", "readback"]))
        need(set(senders) == {x["case"] for x in transfers}, "sender coverage mismatch")
        for value in pins.values():
            need(sha(value["copy"]) == value["sha256"], "local source copy changed")
        helper.save(out / "result.json", {"schema": SCHEMA, "ok": True, "installed": True, "measured": True,
                    "transfers": transfers, "senders": senders, "remote_scratch_retained": str(root),
                    "claim": "synthetic sender transfer cost; excludes SSH encryption and live-swarm slowdown"})
    except BaseException as error:
        helper.save(out / "failure.json", {"schema": SCHEMA, "ok": False,
                    "error_type": type(error).__name__, "reason": str(error)[:500]})
        raise


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("host", "boot-id", "root", "observer-sha256", "viewer-sha256"):
        parser.add_argument("--" + name)
    for name in ("identity", "known-hosts", "output", "observer-source", "viewer-source"):
        parser.add_argument("--" + name, type=Path)
    parser.add_argument("--remote", choices=("prepare", "append", "sender", "readback"), help=argparse.SUPPRESS)
    parser.add_argument("--size", choices=("small", "large"), help=argparse.SUPPRESS)
    parser.add_argument("--phase", choices=PHASES, help=argparse.SUPPRESS)
    parser.add_argument("sender_args", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if args.remote:
        {"prepare": remote_prepare, "append": remote_append,
         "sender": remote_sender, "readback": remote_readback}[args.remote](args)
    else:
        need(all(getattr(args, name.replace("-", "_")) for name in
                 ("host", "boot-id", "root", "observer-sha256", "viewer-sha256", "identity", "known-hosts",
                  "output", "observer-source", "viewer-source")), "all explicit ownership/source inputs required")
        run(args)


if __name__ == "__main__":
    main()
