"""Bounded Linux rsync mechanism comparison using synthetic viewer fixtures.

Both endpoints are local to an isolated VM; --no-whole-file forces the delta
algorithm, protocol 29 matches the viewer's Mac client protocol. This is not an
SSH, production sender, native latency, or client compatibility measurement.
"""

import argparse
import importlib.util
import json
from pathlib import Path
import platform
import shutil
import statistics
import subprocess
import tempfile
import time


def load(name):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    helper, transfer, cost = (
        load(name) for name in ("observer_profile", "rsync_profile", "process_cost")
    )
    args.out.mkdir(mode=0o700)
    sources = args.out / "sources"
    sources.mkdir()
    for name in (
        "local_transfer.py",
        "process_cost.py",
        "observer_profile.py",
        "rsync_profile.py",
        "osviz.py",
    ):
        shutil.copyfile(Path(__file__).with_name(name), sources / name)
    rules = transfer.native_filters(sources / "osviz.py")
    flags = ["--delete", "--no-whole-file", "--protocol=29", "--stats"]
    for rule in rules:
        flags.extend(["--filter", rule])
    plan = {
        "schema": "openswarm.viewer-local-transfer.v1",
        "scope": "GNU rsync local sender and receiver process family; excludes SSH and UI; synthetic mechanism only",
        "conditions": {"compressed": "-az", "plain": "-a"},
        "flags": flags,
        "pairs_per_size": 6,
        "sizes": helper.SIZES,
        "order": "odd compressed/plain, even plain/compressed",
        "sleep_after_transfer_s": 2,
        "epoch": 1792660000000,
        "per_transfer_deadline_s": 30,
        "campaign_deadline_s": 600,
        "primary": "paired append CPU plain/compressed, separately by history size",
        "hypothesis": "disabling compression reduces median append CPU at least 50%; may not reduce reads",
        "guards": "all phases exact projected byte/hash inventories; unchanged sends zero literal bytes",
        "decision": "mechanism evidence only; no publication or native goal qualification",
        "source_sha256": {p.name: transfer.sha(p) for p in sources.iterdir()},
        "runtime": {p: transfer.sha(p) for p in ("/usr/bin/rsync", "/usr/bin/python3")},
        "rsync_version": subprocess.check_output(["/usr/bin/rsync", "--version"], text=True),
        "host": platform.uname()._asdict(),
        "boot_id": Path("/proc/sys/kernel/random/boot_id").read_text().strip(),
    }
    helper.save(args.out / "plan.json", plan)
    rows = []
    started = time.monotonic()
    for size_name, size in helper.SIZES.items():
        for pair in range(1, 7):
            order = ("compressed", "plain") if pair % 2 else ("plain", "compressed")
            for condition in order:
                helper.require(time.monotonic() - started < 600, "campaign deadline")
                arm = args.out / f"{size_name}-{pair:02d}-{condition}"
                arm.mkdir()
                with tempfile.TemporaryDirectory(prefix="viewer-fixture-", dir=args.out) as scratch:
                    scratch = Path(scratch)
                    runs = scratch / "runs"
                    helper.corpus(runs, size, plan["epoch"])
                    source, dest = runs / helper.RUN, scratch / "receiver"
                    dest.mkdir()
                    receipts = source / "evidence/receipts"
                    receipts.mkdir(parents=True)
                    for item in (source / "helper").iterdir():
                        shutil.copyfile(item, receipts / item.name)
                    transfer.bodies(source / "gateway/bodies.jsonl", size)
                    for phase in ("initial", "append", "unchanged"):
                        if phase == "append":
                            helper.append(runs, plan["epoch"])
                            transfer.bodies(source / "gateway/bodies.jsonl", 0, append=True)
                        expected = transfer.projected(helper.inventory(source), rules)
                        helper.save(arm / f"{phase}-expected.json", expected)
                        argv = [
                            "/usr/bin/rsync",
                            plan["conditions"][condition],
                            *flags,
                            str(source) + "/",
                            str(dest) + "/",
                        ]
                        helper.save(arm / f"{phase}-intent.json", {"argv": argv})
                        with (
                            (arm / f"{phase}.stdout").open("xb") as out,
                            (arm / f"{phase}.stderr").open("xb") as err,
                        ):
                            result = cost.measure(argv, stdout=out, stderr=err, timeout=30)
                        helper.save(arm / f"{phase}-cost.json", result)
                        helper.require(
                            result["returncode"] == 0
                            and not result["timed_out"]
                            and not result["interrupted"],
                            "transfer failed",
                        )
                        actual = helper.inventory(dest)
                        helper.save(arm / f"{phase}-actual.json", actual)
                        transfer.same_files(actual, expected)
                        stats = {}
                        for line in (arm / f"{phase}.stdout").read_text().splitlines():
                            for key in (
                                "Literal data",
                                "Matched data",
                                "Total bytes sent",
                                "Total bytes received",
                            ):
                                if line.startswith(key + ":"):
                                    stats[key] = int(
                                        line.split(":", 1)[1].strip().split()[0].replace(",", "")
                                    )
                        helper.require(len(stats) == 4, "missing rsync stats")
                        helper.require(
                            phase != "unchanged" or stats["Literal data"] == 0,
                            "unchanged transfer sent literals",
                        )
                        row = {
                            "size": size_name,
                            "pair": pair,
                            "condition": condition,
                            "phase": phase,
                            "cpu_s": result["user_s"] + result["system_s"],
                            "rchar": result["io"]["rchar"],
                            "wall_ns": result["wall_ns"],
                            "peak_rss_kib": result["peak_rss_kib"],
                            "stats": stats,
                        }
                        rows.append(row)
                        helper.save(arm / f"{phase}-accepted.json", row)
                        print(json.dumps(row), flush=True)
                        time.sleep(2)
    ratios = {}
    for size_name in helper.SIZES:
        ratios[size_name] = {}
        for phase in ("initial", "append", "unchanged"):
            ratios[size_name][phase] = {}
            selected = [r for r in rows if r["size"] == size_name and r["phase"] == phase]
            for metric in ("cpu_s", "rchar", "wall_ns"):
                values = []
                for pair in range(1, 7):
                    matches = {r["condition"]: r[metric] for r in selected if r["pair"] == pair}
                    helper.require(matches["compressed"] > 0, "zero denominator")
                    values.append(matches["plain"] / matches["compressed"])
                ratios[size_name][phase][metric] = {
                    "paired_ratios": values,
                    "median": statistics.median(values),
                }
    helper.save(
        args.out / "result.json",
        {
            "plan_sha256": transfer.sha(args.out / "plan.json"),
            "accepted_transfers": len(rows),
            "exact_inventories": True,
            "ratios_plain_over_compressed": ratios,
            "native_qualified": False,
            "publication_qualified": False,
        },
    )


if __name__ == "__main__":
    main()
