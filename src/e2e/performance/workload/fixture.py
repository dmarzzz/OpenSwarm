"""Controlled model upstream and process-only CLI journey for the finite Echo workload.

This fixture makes no paid calls and establishes neither isolation nor native performance.
The same guest command is launched by the existing command-client episode runner.
"""

from __future__ import annotations

import argparse
import contextlib
import json
import os
import subprocess
import threading
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

MODEL = "perf-controlled-provider"


class Provider(ThreadingHTTPServer):
    """A loopback-only model fixture; malformed decisions remain ordinary model responses."""

    daemon_threads = True
    # The supported cohort can connect together. The stdlib default backlog of
    # five caused refused/reset connections in the first ten-agent rehearsal.
    request_queue_size = 128

    def __init__(self, invalid_first: bool = False, always_invalid: bool = False):
        super().__init__(("127.0.0.1", 0), Handler)
        self.invalid_first = invalid_first
        self.always_invalid = always_invalid
        self.attempts: Counter[tuple[str, str, str]] = Counter()
        self.requests: list[dict] = []
        self.lock = threading.Lock()


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        if self.path != "/v1/responses":
            self.send_error(404)
            return
        size = int(self.headers.get("content-length", "0"))
        if not 0 < size <= 16_384:
            self.send_error(413)
            return
        body = json.loads(self.rfile.read(size))
        meta = body["metadata"]
        key = (meta["agent"], meta["episode"], meta["index"])
        with self.server.lock:
            self.server.requests.append(body)
            self.server.attempts[key] += 1
            attempt = self.server.attempts[key]
            serial = len(self.server.requests)
        # One invalid output per episode leaves nine ordinary decisions plus one retry.
        invalid = self.server.always_invalid or (
            self.server.invalid_first and key[2] == "1" and attempt == 1
        )
        order = [0] * 10 if invalid else list(range(10))
        if not invalid and int(key[2]) % 2:
            order.reverse()
        response = {
            "id": f"resp-fixture-{serial}",
            "object": "response",
            "model": body["model"],
            "status": "completed",
            "service_tier": "default",
            "output": [{"type": "message", "role": "assistant", "content": [
                {"type": "output_text", "text": json.dumps({"order": order})}
            ]}],
            "usage": {"input_tokens": 64, "output_tokens": 32, "total_tokens": 96,
                      "output_tokens_details": {"reasoning_tokens": 0}},
        }
        raw = json.dumps(response).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(raw)

    def log_message(self, *_args):
        pass


@contextlib.contextmanager
def provider(**kwargs):
    server = Provider(**kwargs)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield server
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
        if thread.is_alive():
            raise RuntimeError("controlled provider did not stop")


def spec(swarm: Path, upstream: str, agents: int = 2) -> str:
    if not 2 <= agents <= 100:
        raise ValueError("agents must be 2..100")
    command = [str(swarm), "benchmark", "{agent}", str(agents), "{episode}", "{model}"]
    return f'''name = "performance-fixture"
[world]
name = "echo"
seed = 1
duration_s = 90
budget = {{ actions = 300, perSecond = 1000, burst = 1000 }}
channels = {{ topology = "all", public = true, messageBudget = 12, maxChars = 128, inbox = 1024 }}
[agents]
count = {agents}
client = "command"
model = "{MODEL}"
episodes = 3
episode_timeout_s = 60
command = {json.dumps(command)}
[sandbox]
kind = "process"
reason = "controlled-provider performance fixture; no isolation or speed claim"
start_parallel = 8
[gateway]
mode = "upstream"
upstream = "{upstream}"
models = ["{MODEL}"]
rpm = 3600
tpm = 1000000
max_output_tokens = 128
record_bodies = true
[limits]
edge_rps = 3000
edge_burst = 3000
'''


def journey(binary: Path, evidence: Path, agents: int = 2, invalid_first: bool = True) -> Path:
    """Run the actual CLI and keep all first-attempt evidence in a new directory."""
    binary = binary.resolve(strict=True)
    swarm = binary.with_name("swarm").resolve(strict=True)
    evidence.mkdir(parents=True, exist_ok=False)
    with provider(invalid_first=invalid_first) as upstream:
        recipe = evidence / "spec.toml"
        recipe.write_text(spec(swarm, f"http://127.0.0.1:{upstream.server_port}", agents))
        command = [str(binary), "run", str(recipe), "--runs", str(evidence / "runs")]
        (evidence / "command.json").write_text(json.dumps(command, indent=2) + "\n")
        # The CLI owns its host-service/process groups and must finish its normal cleanup.
        # On timeout send TERM first; keep this attempt rather than replacing its records.
        with (evidence / "stdout.txt").open("w") as out, (evidence / "stderr.txt").open("w") as err:
            child = subprocess.Popen(command, stdout=out, stderr=err, env=os.environ.copy())
            try:
                code = child.wait(timeout=150)
            except BaseException:
                child.terminate()
                try:
                    child.wait(timeout=30)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait(timeout=5)
                raise
            finally:
                (evidence / "provider.json").write_text(json.dumps({
                    "kind": "controlled-provider", "paidCalls": False,
                    "requests": upstream.requests,
                }, indent=2) + "\n")
        if code:
            raise RuntimeError(f"CLI failed with {code}; retained {evidence}")
    lines = (evidence / "stdout.txt").read_text().splitlines()
    run = Path(lines[0]).resolve(strict=True)
    if run.parent != (evidence / "runs").resolve():
        raise RuntimeError("CLI returned an unexpected run directory")
    return run


if __name__ == "__main__":
    from verify import verify_run

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--openswarm", type=Path, required=True)
    parser.add_argument("--evidence", type=Path, required=True)
    parser.add_argument("--agents", type=int, default=2)
    args = parser.parse_args()
    run = journey(args.openswarm, args.evidence.resolve(), args.agents)
    report = verify_run(run, args.agents, expected_model=MODEL)
    (args.evidence / "workload-check.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report, indent=2))
