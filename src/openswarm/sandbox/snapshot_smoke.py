"""Actual two-clone warm runtime proof. No external model calls or credentials."""
from __future__ import annotations

import argparse
from dataclasses import asdict, replace
import hashlib
from http.server import ThreadingHTTPServer
import json
from pathlib import Path
import secrets
import subprocess
import sys
from threading import Thread
import time

from .firecracker import Artifact, FirecrackerProvider, SandboxSpec
from .network import EgressGrant, HostEgress, HostNetwork
from .metrics import sample_resources, resource_delta
from .snapshot import create_template, restore_template
from .rate_workload import rate_handler, measure_rates


def verify_cached_inputs(handle) -> dict:
    # Fixed trusted host probe under the VMM's actual host UID. It does not
    # execute guest code or rely on an agent's claim about file permissions.
    program = """import errno,json,os
assert os.getuid() >= 100000
result={}
for name in ('kernel','rootfs.ext4'):
    info=os.stat(name)
    assert info.st_uid==0 and info.st_mode & 0o777==0o444 and info.st_nlink>=2
    denied=[]
    for operation in ('chmod','write-open'):
        try:
            if operation=='chmod': os.chmod(name,0o644)
            else:
                fd=os.open(name,os.O_WRONLY);os.close(fd)
        except OSError as error:
            assert error.errno in (errno.EACCES,errno.EPERM)
            denied.append(operation)
        else: raise RuntimeError('shared input writable by VMM UID')
    result[name]={'owner':info.st_uid,'inode':info.st_ino,'device':info.st_dev,'denied':denied}
print(json.dumps({'uid':os.getuid(),'inputs':result}))
"""
    result = subprocess.run([sys.executable, "-c", program], cwd=handle.plan.jail, env={},
                            user=handle.spec.uid, group=handle.spec.gid, extra_groups=[],
                            capture_output=True, text=True, check=True, timeout=5)
    return json.loads(result.stdout)


def run(manifest_path: Path, *, rate_proof: bool = False) -> dict:
    manifest = json.loads(manifest_path.read_text())
    artifacts = {k: Artifact(Path(v["path"]), v["sha256"]) for k, v in manifest["artifacts"].items()}
    provider = FirecrackerProvider(artifacts["firecracker"], artifacts["jailer"])
    network = HostNetwork()
    egress = HostEgress(tuple(EgressGrant(uid, "127.0.0.1", port) for uid, port in
        ((65011, 4000), (65011, 5432), (65012, 8000), (65012, 5432))))
    receipt = {"schema": "openswarm.snapshot-receipt.v1", "manifest": manifest, "clones": [], "errors": [],
               "external_model_calls": 0, "scope": "pristine executable runtime, two restored guests with fresh admission"}
    receipt["sources_sha256"] = {p.name: hashlib.sha256(p.read_bytes()).hexdigest() for p in Path(__file__).parent.glob("*.py")}
    handles, leases, servers, rate_records = [], [], [], []
    token = secrets.token_hex(5)
    try:
        spec = SandboxSpec("template-" + token, artifacts["kernel"], artifacts["rootfs"], uid=230000, gid=230000,
                           guest_cid=400, memory_mib=512, host_memory_mib=768, snapshot_capable=True,
                           io_bytes_per_second=4*1024**2 if rate_proof else 64*1024**2)
        lease = network.provision(spec.vm_id, spec.uid, 250, 18784)
        leases.append(lease)
        started = time.monotonic()
        template = provider.bootstrap(spec, network_owner=network, network_lease=lease, host_egress=egress)
        handles.append(template)
        receipt["template_cached_inputs"] = verify_cached_inputs(template)
        runtime = provider.runtime_control(template)
        receipt["template_ready"] = runtime.wait_ready()
        receipt["template_confinement"] = runtime.prepare()
        receipt["cold_rss_kib"] = next(line for line in Path(f"/proc/{template.pid}/status").read_text().splitlines() if line.startswith("VmRSS:"))
        receipt["cold_boot_and_probe_seconds"] = time.monotonic() - started
        receipt["cold_phase_seconds"] = dict(template.timings)
        before = sample_resources(provider, template)
        time.sleep(1)
        after = sample_resources(provider, template)
        receipt["cold_idle"] = {"before": before.as_dict(), "after": after.as_dict(), "delta": resource_delta(before, after)}
        snapshot = create_template(provider, template)
        handles.remove(template)
        leases.remove(lease)
        receipt["template"] = asdict(snapshot)
        # Two clones coexist. The in-guest CID remains400; Unix socket/jail,
        # root-init identity, UID, TAP/MAC/IP and boot_id must be different.
        for index in range(2):
            clone_spec = replace(spec, vm_id=f"clone-{index}-{token}", uid=230001 + index,
                                 gid=230001 + index, snapshot_capable=False)
            lease = network.provision(clone_spec.vm_id, clone_spec.uid, 251 + index, 18784)
            leases.append(lease)
            records = []
            rate_records.append(records)
            server = ThreadingHTTPServer((lease.host_ip, lease.edge_port), rate_handler(records))
            servers.append(server)
            Thread(target=server.serve_forever, daemon=True).start()
            restored_started = time.monotonic()
            handle, proof = restore_template(provider, snapshot, clone_spec, network_owner=network,
                                              network_lease=lease, host_egress=egress)
            handles.append(handle)
            runtime = provider.runtime_control(handle)
            record = {"vm_id": clone_spec.vm_id, "uid": clone_spec.uid, "control_socket": str(handle.plan.jail / "control.vsock"),
                      "lease": asdict(lease), "restore": proof, "episodes": []}
            receipt["clones"].append(record)
            record["cached_inputs"] = verify_cached_inputs(handle)
            record["device_limits"] = handle.device_limits
            for name in ("kernel", "rootfs.ext4"):
                if record["cached_inputs"]["inputs"][name] != receipt["template_cached_inputs"]["inputs"][name]:
                    raise RuntimeError("VM shared input inode changed")
            record["confinement"] = runtime.prepare()
            record["phase_seconds"] = dict(handle.timings)
            record["restore_and_probe_seconds"] = time.monotonic() - restored_started
            record["rss_kib_after_probe"] = next(line for line in Path(f"/proc/{handle.pid}/status").read_text().splitlines() if line.startswith("VmRSS:"))
            record["network"] = runtime.configure_network()
            for name in ("nanocodex-version", "nanocodex-help", "python-compat", "adversarial", "deadline", "output-limit"):
                episode = runtime.run_trusted_recipe(name, deadline_s=2 if name == "deadline" else 15,
                                                    output_limit_bytes=8192 if name == "output-limit" else 65536)
                while runtime.poll_episode(episode)["state"] == "running":
                    time.sleep(.05)
                result = runtime.finish_episode(episode)
                record["episodes"].append({**result, "recipe": name, "stdout": result["stdout"].hex(), "stderr": result["stderr"].hex()})
            runtime.wipe_scratch()
        for key in ("random_sample", "boot_id", "vm_id", "nonce"):
            values = [r["restore"]["identity"][key] for r in receipt["clones"]]
            if len(set(values)) != 2:
                raise RuntimeError("restored identity collision: " + key)
        receipt["host_egress"] = egress.seal()
        for handle, record, records in zip(handles, receipt["clones"], rate_records, strict=True):
            runtime = provider.runtime_control(handle)
            before = sample_resources(provider, handle)
            time.sleep(1)
            after = sample_resources(provider, handle)
            record["idle_resources"] = {"before": before.as_dict(), "after": after.as_dict(), "delta": resource_delta(before, after)}
            before = sample_resources(provider, handle)
            program = "import time; data=bytearray(16*1024*1024); until=time.monotonic()+1.5\nwhile time.monotonic()<until: sum(data[:65536])\nprint('restored and admitted')"
            episode = runtime.start_episode(("/usr/bin/python3", "-c", program), {}, deadline_s=5, output_limit_bytes=1024)
            time.sleep(.3)
            record["working_sample"] = sample_resources(provider, handle).as_dict()
            while runtime.poll_episode(episode)["state"] == "running":
                time.sleep(.05)
            result = runtime.finish_episode(episode)
            if result["outcome"]["state"] != "exited" or result["outcome"]["exit_code"] != 0 or result["stdout"] != b"restored and admitted\n":
                raise RuntimeError("restored admission workload failed")
            after = sample_resources(provider, handle)
            record["working_resources"] = {"before": before.as_dict(), "after": after.as_dict(), "delta": resource_delta(before, after)}
            record["admitted"] = {**result, "stdout": result["stdout"].hex(), "stderr": result["stderr"].hex()}
            if rate_proof:
                record["rate_workloads"] = measure_rates(runtime, records, artifacts["native_agent"].path)
    except Exception as error:
        receipt["errors"].append(f"{type(error).__name__}: {error}")
        receipt["error_notes"] = getattr(error, "__notes__", [])
        receipt["failed_bootstrap_cleanup"] = getattr(error, "sandbox_cleanup", None)
    finally:
        receipt["teardown"] = []
        for handle in handles:
            if provider._active.get(handle.spec.vm_id) is handle:
                try:
                    receipt["teardown"].append(provider.stop(handle))
                except Exception as error:
                    receipt["errors"].append("stop: " + str(error))
        for lease in leases:
            try:
                # Successful provider.stop already consumes its owned lease.
                if network._leases.get(lease.tap_name) is lease:
                    network.release(lease)
            except Exception as error:
                receipt["errors"].append("network release: " + str(error))
        if egress._active:
            try:
                receipt["egress_release"] = egress.release()
            except Exception as error:
                receipt["errors"].append("egress release: " + str(error))
        for server in servers:
            server.shutdown()
            server.server_close()
    receipt["ok"] = not receipt["errors"] and len(receipt["clones"]) == 2
    return receipt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path)
    parser.add_argument("--rate-proof", action="store_true")
    args = parser.parse_args()
    receipt = run(args.manifest, rate_proof=args.rate_proof)
    print(json.dumps(receipt, indent=2, default=str))
    return 0 if receipt["ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
