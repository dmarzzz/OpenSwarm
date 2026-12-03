"""Attribute warm exporter work on the fixed synthetic 32-run corpus.

cProfile perturbs execution; function timings select a hypothesis, never qualify
performance or native interference. This source is for trusted component inputs.
"""

import argparse
import cProfile
import hashlib
import importlib.util
import json
from pathlib import Path
import platform
import pstats
import shutil


def load(path):
    spec = importlib.util.spec_from_file_location("profile_input", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--exporter", type=Path, required=True)
    p.add_argument("--sha256", required=True)
    p.add_argument("--out", type=Path, required=True)
    args = p.parse_args()
    raw = args.exporter.read_bytes()
    if hashlib.sha256(raw).hexdigest() != args.sha256:
        raise ValueError("exporter pin mismatch")
    args.out.mkdir(mode=0o700)
    source = args.out / "exporter.py"
    source.write_bytes(raw)
    helper = load(Path(__file__).with_name("metrics_compare.py"))
    module = load(source)
    helper.fixture(args.out / "corpus", 24 << 20, 32)
    module.BASE = str(args.out / "corpus")
    module.render()
    profiler = cProfile.Profile()
    profiler.enable()
    for _ in range(20):
        module.render()
    profiler.disable()
    profiler.dump_stats(args.out / "profile.pstats")
    stats = pstats.Stats(profiler)
    result = {
        "source_sha256": args.sha256,
        "host": platform.uname()._asdict(),
        "scope": "twenty warm unchanged renders under cProfile; attribution only",
        "total_seconds": stats.total_tt,
        "functions": [
            {
                "file": key[0],
                "line": key[1],
                "function": key[2],
                "primitive_calls": value[0],
                "calls": value[1],
                "self_s": value[2],
                "cumulative_s": value[3],
            }
            for key, value in sorted(stats.stats.items(), key=lambda x: -x[1][3])
        ],
    }
    (args.out / "result.json").write_text(json.dumps(result, indent=2) + "\n")
    shutil.rmtree(args.out / "corpus")


if __name__ == "__main__":
    main()
