"""Real executable guest fixture checks; zero model calls, admission stays closed."""
from __future__ import annotations

import argparse
import hashlib
import json
import platform
import secrets
import time
from pathlib import Path
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Thread

from .firecracker import Artifact, FirecrackerProvider, SandboxSpec


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path)
    parser.add_argument("--network", action="store_true")
    args = parser.parse_args()
    manifest = json.loads(args.manifest.read_text())
    artifacts = {key: Artifact(Path(value["path"]), value["sha256"]) for key, value in manifest["artifacts"].items()}
    provider = FirecrackerProvider(artifacts["firecracker"], artifacts["jailer"])
    receipt = {"schema": "openswarm.runtime-receipt.v1", "scope": "pinned executable compatibility and cohort controls",
               "model_calls": 0, "agent_admission": "closed pending network evidence", "manifest": manifest,
               "host": platform.platform(), "sources": {}, "episodes": [], "errors": []}
    for name in ("firecracker.py", "runtime.py", "runtime_smoke.py"):
        receipt["sources"][name] = hashlib.sha256(Path(__file__).with_name(name).read_bytes()).hexdigest()
    handle = None
    network = lease = egress = server = None
    try:
        spec = SandboxSpec("runtime-" + secrets.token_hex(5), artifacts["kernel"], artifacts["rootfs"],
                           uid=210000, gid=210000, guest_cid=200, memory_mib=512, host_memory_mib=768)
        if args.network:
            from .network import HostNetwork, HostEgress
            network = HostNetwork()
            lease = network.provision(spec.vm_id, spec.uid, 211, 18781)
            class Health(BaseHTTPRequestHandler):
                def do_GET(self):
                    self.send_response(200 if self.path == "/health" else 404)
                    self.end_headers()
                    self.wfile.write(b"ready")
                def log_message(self, *args):
                    pass
            server = ThreadingHTTPServer((lease.host_ip, lease.edge_port), Health)
            Thread(target=server.serve_forever, daemon=True).start()
            egress = HostEgress(())
        handle = provider.bootstrap(spec, network_owner=network, network_lease=lease, host_egress=egress)
        runtime = provider.runtime_control(handle)
        receipt["confinement"] = runtime.prepare()
        if args.network:
            receipt["network"] = runtime.configure_network()
        for name in ("nanocodex-version", "nanocodex-global-help", "nanocodex-help", "python-compat", "adversarial", "deadline", "output-limit"):
            episode = runtime.run_trusted_recipe(name, deadline_s=2 if name == "deadline" else 15,
                                                output_limit_bytes=8192 if name == "output-limit" else 65536)
            end = time.monotonic() + 20
            while True:
                outcome = runtime.poll_episode(episode)
                if outcome["state"] != "running" or time.monotonic() >= end:
                    break
                time.sleep(.1)
            result = runtime.finish_episode(episode)
            raw_out, raw_err = result.pop("stdout"), result.pop("stderr")
            result.update(recipe=name, stdout_hex=raw_out.hex(), stderr_hex=raw_err.hex(),
                          stdout_preview=raw_out.decode("utf-8", errors="replace"),
                          stderr_preview=raw_err.decode("utf-8", errors="replace"))
            receipt["episodes"].append(result)
            if name == "python-compat":
                receipt["collected_note"] = runtime.collect_file("notes.txt").decode()
            if name == "adversarial":
                receipt["hostile_collections"] = {}
                for hostile in ("evil-link", "evil-fifo", "evil-hardlink", "notes.txt"):
                    try:
                        runtime.collect_file(hostile)
                    except Exception as error:
                        receipt["hostile_collections"][hostile] = str(error)
                    else:
                        raise RuntimeError("hostile file type accepted: " + hostile)
            expected = "deadline" if name == "deadline" else "output-limit" if name == "output-limit" else "exited"
            if result["outcome"]["state"] != expected or (expected == "exited" and result["outcome"]["exit_code"] != 0):
                raise RuntimeError("pinned fixture failed: " + name)
        receipt["wipe"] = runtime.wipe_scratch()
        try:
            runtime.collect_file("notes.txt")
        except Exception:
            receipt["previous_note_absent"] = True
        else:
            raise RuntimeError("scratch note survived fresh backing")
        if args.network:
            receipt["host_egress"] = egress.seal()
            episode = runtime.start_episode(("/usr/bin/python3", "-c", "print('admitted')"), {}, deadline_s=5, output_limit_bytes=1024)
            for _ in range(60):
                if runtime.poll_episode(episode)["state"] != "running":
                    break
                time.sleep(.1)
            admitted = runtime.finish_episode(episode)
            receipt["admitted_episode"] = {**admitted, "stdout": admitted["stdout"].decode(), "stderr": admitted["stderr"].decode()}
            if admitted["outcome"]["exit_code"] != 0 or admitted["stdout"] != b"admitted\n":
                raise RuntimeError("admitted no-network Python episode failed")
    except Exception as error:
        receipt["errors"].append(f"{type(error).__name__}: {error}")
    finally:
        if handle is not None:
            try:
                receipt["teardown"] = provider.stop(handle)
            except Exception as error:
                receipt["errors"].append("teardown: " + str(error))
        if egress is not None:
            try:
                receipt["host_egress_release"] = egress.release()
            except Exception as error:
                receipt["errors"].append("host egress release: " + str(error))
        if server is not None:
            server.shutdown()
            server.server_close()
        if handle is None and network is not None and lease is not None:
            try:
                network.release(lease)
            except Exception as error:
                receipt["errors"].append("unbooted network release: " + str(error))
    receipt["ok"] = not receipt["errors"] and len(receipt["episodes"]) == 7
    print(json.dumps(receipt, indent=2, sort_keys=True))
    return 0 if receipt["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
