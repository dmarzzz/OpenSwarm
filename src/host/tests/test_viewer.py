"""The carried viewer: which tap `view` runs, its staged copy, and a smoke test that the tap serves the page.

The smoke test starts the staged `osviz.py serve` on a free loopback port against a generated two-agent native
run directory and reads the page, its three.js build and the tap's JSON routes by 127.0.0.1 and localhost, then
checks the tap refuses a foreign Host (DNS rebinding) and a write another origin could send. It proves the carried
files serve; it does not render the page in a browser or exercise the SSH mirror.
Run: python3 -I -m unittest discover -s src/host/tests -p test_viewer.py -v
"""
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import unittest
import urllib.error
import urllib.request
from pathlib import Path

HOST = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HOST))

from oswhost import workflow  # noqa: E402
from oswhost.core import Refusal  # noqa: E402

CARRIED = workflow.VIEWER
MANIFEST = json.loads((CARRIED / "vendor.json").read_text())


class Scratch(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="osw-viewer-test-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.tmp.chmod(0o700)

    def refuses(self, code, fn, *args, **kwargs):
        with self.assertRaises(Refusal) as caught:
            fn(*args, **kwargs)
        self.assertEqual(caught.exception.code, code)
        return str(caught.exception)


class Source(Scratch):
    def test_the_carried_copy_matches_its_record(self):
        out = subprocess.run([sys.executable, "-I", "-B", str(CARRIED / "sync.py"), "check"],
                             capture_output=True, text=True, timeout=60)
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn(f"{len(MANIFEST['files'])} files match vendor.json", out.stdout)

    def test_the_default_is_the_carried_copy(self):
        source = workflow.viewer_source(env={})
        self.assertEqual(source["kind"], "carried")
        self.assertEqual(source["path"], CARRIED / "tap" / "osviz.py")
        self.assertEqual(source["commit"], MANIFEST["commit"])
        self.assertEqual(workflow.describe_viewer(source),
                         f"viewer: carried, openswarm-viewer {MANIFEST['commit'][:12]} (OPENSWARM_VIZ overrides)")
        # an empty variable is unset, as `openswarm doctor` reads it
        self.assertEqual(workflow.viewer_source(env={"OPENSWARM_VIZ": ""})["kind"], "carried")

    def test_openswarm_viz_overrides_and_is_run_in_place(self):
        tap = self.tmp / "osviz.py"
        tap.write_text("")
        source = workflow.viewer_source(env={"OPENSWARM_VIZ": str(tap)})
        self.assertEqual(source, {"kind": "OPENSWARM_VIZ", "path": tap})
        self.assertEqual(workflow.stage_viewer(source, root=self.tmp / "state"), tap)
        self.assertFalse((self.tmp / "state").exists(), "an override stages nothing")
        self.assertEqual(workflow.describe_viewer(source), f"viewer: OPENSWARM_VIZ={tap}")

    def test_a_missing_override_names_the_variable_and_the_repair(self):
        missing = self.tmp / "absent" / "osviz.py"
        msg = self.refuses("missing-prerequisite", workflow.viewer_source, env={"OPENSWARM_VIZ": str(missing)})
        self.assertIn(f"OPENSWARM_VIZ={missing} is not a file", msg)
        self.assertIn("unset it to use the viewer this openswarm carries", msg)

    def test_no_carried_copy_names_the_repair(self):
        msg = self.refuses("missing-prerequisite", workflow.viewer_source, env={}, carried=self.tmp)
        self.assertIn(f"no carried viewer at {self.tmp}", msg)
        self.assertIn("set OPENSWARM_VIZ", msg)


class Stage(Scratch):
    def stage(self, **kw):
        return workflow.stage_viewer(workflow.viewer_source(env={}, **kw), root=self.tmp / "state")

    def test_the_stage_holds_exactly_the_recorded_files_and_keeps_the_taps_state(self):
        tap = self.stage()
        stage = tap.parents[1]
        self.assertEqual(stage, self.tmp / "state" / "viewer" / MANIFEST["commit"][:12])
        self.assertEqual(oct((self.tmp / "state" / "viewer").stat().st_mode & 0o777), "0o700")
        for rel, want in MANIFEST["files"].items():
            self.assertEqual(workflow.sha256_file(stage / rel), want["sha256"], rel)
        self.assertTrue(os.access(tap, os.X_OK))
        # the tap's own state beside it survives a restart; an edit, a planted module and a bytecode cache do not
        (stage / ".remote-cache" / "osw-r1").mkdir(parents=True)
        (stage / ".remote-cache" / "osw-r1" / "kept").write_text("mirror")
        (stage / "web" / "index.html").write_text("edited")
        (stage / "tap" / "json.py").write_text("planted")
        (stage / "tap" / "__pycache__").mkdir()
        (stage / "tap" / "__pycache__" / "v1proxy.cpython-312.pyc").write_bytes(b"\0")
        self.assertEqual(self.stage(), tap)
        self.assertEqual(workflow.sha256_file(stage / "web" / "index.html"),
                         MANIFEST["files"]["web/index.html"]["sha256"])
        self.assertFalse((stage / "tap" / "json.py").exists())
        self.assertFalse((stage / "tap" / "__pycache__").exists())
        self.assertEqual((stage / ".remote-cache" / "osw-r1" / "kept").read_text(), "mirror")

    def outside(self):
        """A directory outside the stage holding files a followed link would overwrite or delete."""
        outside = self.tmp / "outside"
        (outside / "deep").mkdir(parents=True)
        for rel in ("osviz.py", "json.py", "index.html", "deep/keep.txt"):
            (outside / rel).write_text("outside")
        return outside

    def assert_outside_untouched(self, outside):
        found = {p.relative_to(outside).as_posix(): p.read_text() for p in outside.rglob("*") if p.is_file()}
        self.assertEqual(found, {"osviz.py": "outside", "json.py": "outside", "index.html": "outside",
                                 "deep/keep.txt": "outside"})

    def test_a_symlinked_tap_directory_is_unlinked_never_followed(self):
        tap = self.stage()
        stage = tap.parents[1]
        outside = self.outside()
        shutil.rmtree(stage / "tap")
        (stage / "tap").symlink_to(outside, target_is_directory=True)
        self.assertEqual(self.stage(), tap)
        self.assertFalse((stage / "tap").is_symlink())
        self.assertEqual(workflow.sha256_file(tap), MANIFEST["files"]["tap/osviz.py"]["sha256"])
        self.assert_outside_untouched(outside)

    def test_a_nested_symlink_under_web_is_unlinked_never_followed(self):
        tap = self.stage()
        stage = tap.parents[1]
        outside = self.outside()
        shutil.rmtree(stage / "web" / "vendor")
        (stage / "web" / "vendor").symlink_to(outside, target_is_directory=True)
        (stage / "web" / "extra").mkdir()
        (stage / "web" / "extra" / "link").symlink_to(outside / "deep", target_is_directory=True)
        (stage / "web" / "app.js").unlink()
        (stage / "web" / "app.js").symlink_to(outside / "index.html")
        self.stage()
        self.assertFalse((stage / "web" / "vendor").is_symlink())
        self.assertFalse((stage / "web" / "extra").exists())
        self.assertFalse((stage / "web" / "app.js").is_symlink())
        for rel, want in MANIFEST["files"].items():
            self.assertEqual(workflow.sha256_file(stage / rel), want["sha256"], rel)
        self.assert_outside_untouched(outside)

    def test_the_stage_and_its_directories_are_reset_to_0700(self):
        tap = self.stage()
        stage = tap.parents[1]
        stage.chmod(0o777)
        (stage / "web" / "vendor").chmod(0o777)
        self.stage()
        self.assertEqual(stage.stat().st_mode & 0o777, 0o700)
        self.assertEqual((stage / "web" / "vendor").stat().st_mode & 0o777, 0o700)

    def test_a_carried_file_that_differs_from_its_record_is_refused(self):
        carried = self.tmp / "carried"
        shutil.copytree(CARRIED, carried)
        (carried / "web" / "app.js").write_text("altered")
        msg = self.refuses("missing-prerequisite", self.stage, carried=carried)
        self.assertIn("web/app.js does not match its vendor.json", msg)

    def test_a_stage_others_can_write_is_refused(self):
        (self.tmp / "state" / "viewer").mkdir(parents=True)
        (self.tmp / "state" / "viewer").chmod(0o777)
        msg = self.refuses("missing-prerequisite", self.stage)
        self.assertIn("only this user can write", msg)


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def get(url: str, timeout: float = 5.0) -> tuple[int, bytes]:
    with urllib.request.urlopen(url, timeout=timeout) as r:
        return r.status, r.read()


def status_of(url: str, headers: dict, data=None) -> int:
    """The status of one request with these headers added (urllib sends Host from the URL unless one is given)."""
    try:
        with urllib.request.urlopen(urllib.request.Request(url, data=data, headers=headers), timeout=5) as r:
            return r.status
    except urllib.error.HTTPError as e:
        return e.code


class Serve(Scratch):
    def test_the_staged_tap_serves_the_page_and_a_recorded_run(self):
        tap = workflow.stage_viewer(workflow.viewer_source(env={}), root=self.tmp / "state")
        runs = self.tmp / "runs"
        witness = runs / "r-fixture" / "witness"
        witness.mkdir(parents=True)
        (witness / "config.json").write_text(json.dumps({"task": "chatter", "agents": [{"id": "a1"}, {"id": "a2"}]}))
        (witness / "final.json").write_text(json.dumps({"actionsUsed": {"a1": 2, "a2": 1}, "closeReason": "duration"}))
        port = free_port()
        log = (self.tmp / "osviz.log").open("wb")
        self.addCleanup(log.close)
        proc = subprocess.Popen([sys.executable, "-I", "-B", str(tap), "serve", "--root", str(runs),
                                 "--bind", "127.0.0.1", "--port", str(port)],
                                stdout=log, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL)

        def stop():
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
        self.addCleanup(stop)
        base = f"http://127.0.0.1:{port}"
        deadline, last = time.monotonic() + 20, None
        while True:
            try:
                status, page = get(base + "/")
                break
            except (urllib.error.URLError, ConnectionError) as e:
                last = e
            if proc.poll() is not None or time.monotonic() > deadline:
                self.fail(f"the tap never served / (exit {proc.poll()}, last error {last!r}): "
                          f"{(self.tmp / 'osviz.log').read_text(errors='replace')[-2000:]}")
            time.sleep(0.1)
        self.assertEqual(status, 200)
        self.assertIn(b"<title>openswarm</title>", page)
        self.assertIn(b'"three": "./vendor/three/three.module.js"', page)
        status, three = get(base + "/vendor/three/three.module.js")
        self.assertEqual(status, 200)
        self.assertEqual(len(three), MANIFEST["files"]["web/vendor/three/three.module.js"]["size"])
        status, where = get(base + "/api/where")
        self.assertEqual(json.loads(where)["kind"], "local")
        status, listed = get(base + "/api/runs")
        rows = {r["name"]: r for r in json.loads(listed)}
        self.assertEqual(rows["r-fixture"]["world"], "chatter")
        self.assertEqual((rows["r-fixture"]["agents"], rows["r-fixture"]["acts"]), (2, 3))
        status, source = get(base + "/api/source")
        self.assertEqual(json.loads(source)["source"], "local")
        # the page as a browser reaches it by name, and the tap's Host and Origin checks
        self.assertEqual(status_of(f"http://localhost:{port}/api/where", {}), 200)
        with urllib.request.urlopen(base + "/api/where", timeout=5) as r:
            self.assertEqual(r.headers.get("X-Content-Type-Options"), "nosniff")
            self.assertEqual(r.headers.get("Cross-Origin-Resource-Policy"), "same-origin")
        self.assertEqual(status_of(base + "/", {"Host": f"localhost:{port + 1}"}), 421)  # a forward needs --allow-host
        self.assertEqual(status_of(base + "/api/callbody?path=x&call=1", {"Host": f"evil.example:{port}"}), 421)
        self.assertEqual(status_of(base + "/", {"Host": f"127.0.0.1:{port + 1}"}), 421)
        note = json.dumps({"kind": "note", "line": "smoke"}).encode()
        self.assertEqual(status_of(base + "/api/emit", {"Content-Type": "text/plain"}, note), 415)
        self.assertEqual(status_of(base + "/api/emit", {"Content-Type": "application/json",
                                                        "Origin": "http://evil.example"}, note), 403)
        self.assertEqual(status_of(base + "/api/source", {"Content-Type": "application/json", "Origin": base},
                                   json.dumps({"source": "local"}).encode()), 200)
        self.assertIsNone(proc.poll(), "the tap is still serving")
        # its state lands in the stage, never in the carried tree
        self.assertTrue((tap.parents[1] / ".ghost-runs").is_dir())
        self.assertFalse((CARRIED / ".ghost-runs").exists())


if __name__ == "__main__":
    unittest.main()
