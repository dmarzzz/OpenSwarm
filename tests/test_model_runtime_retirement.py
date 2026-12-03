"""Retired launchers must fail before provisioning or issuing model calls."""

import json
import os
from pathlib import Path
import subprocess
import sys
import textwrap

import pytest


RUNTIME = Path(__file__).parents[1] / "src/runtime/litellm"


@pytest.mark.parametrize("script,args", [
    ("native.py", []),
    ("native_concurrency.py", []),
    ("native_concurrency.py", ["--child"]),
])
def test_retired_cli_refuses_before_host_access_or_side_effects(tmp_path, script, args):
    # Run the actual script entrypoint in a fresh process. An audit probe catches
    # attempted writes, subprocesses and network operations, even if a launcher
    # catches their exceptions. The exact refusal must also precede old root/OS
    # prerequisites: this test runs as the test runner's uid, including nonroot.
    (tmp_path / "sitecustomize.py").write_text(textwrap.dedent('''
        import json
        import os
        import sys

        def probe(event, args):
            forbidden = event.startswith(("subprocess.", "socket.", "os.exec", "os.spawn"))
            forbidden |= event in {"os.mkdir", "os.remove", "os.rename", "os.rmdir",
                                   "os.chmod", "os.chown", "os.link", "os.symlink", "os.fork"}
            if event == "open":
                path, mode, flags = args
                if isinstance(path, (str, bytes)):
                    path = os.fsdecode(path)
                    forbidden |= path == "/opt/openswarm" or path.startswith("/opt/openswarm/")
                forbidden |= bool(flags & (os.O_WRONLY | os.O_RDWR | os.O_CREAT
                                          | os.O_TRUNC | os.O_APPEND))
            if forbidden:
                print("UNEXPECTED_SIDE_EFFECT:" + event, file=sys.stderr)
                raise RuntimeError("retired launcher attempted a side effect")

        sys.addaudithook(probe)
        print(json.dumps({"audit_ready": True, "uid": os.geteuid()}), flush=True)
    '''))
    result = subprocess.run(
        [sys.executable, "-B", str(RUNTIME / script), *args],
        cwd=tmp_path,
        env={"PATH": os.defpath, "PYTHONPATH": str(tmp_path), "PYTHONDONTWRITEBYTECODE": "1"},
        capture_output=True, text=True, timeout=5, check=False,
    )
    assert result.returncode == 1
    assert json.loads(result.stdout) == {"audit_ready": True, "uid": os.geteuid()}
    assert result.stderr == (
        "legacy LiteLLM runtime retired: upstream calculates token costs; use Rust gateway\n"
    )
    assert sorted(path.name for path in tmp_path.iterdir()) == ["sitecustomize.py"]
