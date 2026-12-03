"""Runs one area's controller in its own process: `host.py AREA CONTROLLER_PY PUBLIC_JSON PRIVATE_JSON CPU_SECONDS`.

Reads one observation per line on stdin, calls Controller.step, writes the answer as one JSON line on stdout.
print() inside a controller goes to stderr, so it cannot corrupt the answers.
"""
import importlib.util
import json
import resource
import sys


def main():
    area, path, pub, priv, cpu = sys.argv[1:6]
    try:
        resource.setrlimit(resource.RLIMIT_CPU, (int(cpu), int(cpu) + 5))
    except (ValueError, OSError):
        pass
    out = sys.stdout
    sys.stdout = sys.stderr
    sys.path.insert(0, str(__import__("pathlib").Path(path).parent))
    spec = importlib.util.spec_from_file_location("controller", path)
    mod = importlib.util.module_from_spec(spec)
    with open(pub) as f:
        public = json.load(f)
    with open(priv) as f:
        private = json.load(f)
    try:
        spec.loader.exec_module(mod)
        ctl = mod.Controller(area, public, private)
    except Exception as e:  # a controller that does not load does nothing
        print(f"controller failed to load: {type(e).__name__}: {e}", file=sys.stderr)
        ctl = None
    for line in sys.stdin:
        obs = {}
        try:
            obs = json.loads(line)
            act = ctl.step(obs) if ctl else {}
            text = json.dumps({"t": obs.get("t"), "a": act if isinstance(act, dict) else {}}, separators=(",", ":"))
        except Exception as e:
            print(f"m{obs.get('t') if isinstance(obs, dict) else '?'}: {type(e).__name__}: {e}", file=sys.stderr)
            text = json.dumps({"t": obs.get("t") if isinstance(obs, dict) else None, "a": {}})
        out.write(text + "\n")
        out.flush()


if __name__ == "__main__":
    main()
