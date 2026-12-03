"""Install frozen pilot sources and bind the resulting owned Linux host.

Infrastructure and native build use the existing reviewed commands. This helper
requires their owned lease and successful build receipt. Intent precedes allocation;
the installed plan records identities that only exist after allocation/build.
"""

import argparse
import base64
import hashlib
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[4]
SOURCE = Path(__file__).resolve().parent


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    result = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(result)
    return result


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def viewer_preflight(base, intent, ops, carried=None):
    """Exercise the real carried-viewer integrity boundary before cloud allocation."""
    sys.path.insert(0, str(ROOT / "src/host"))
    from oswhost import workflow

    carried = carried or ROOT / "src/viewer"
    with tempfile.TemporaryDirectory(prefix="viewer-preflight-", dir=base) as temporary:
        source = workflow.viewer_source(env={}, carried=carried)
        staged = workflow.stage_viewer(source, root=Path(temporary) / "state")
        expected = intent["source_files"]["src/viewer/tap/osviz.py"]
        assert sha(staged) == expected, "staged viewer differs from frozen intent"
        result = {
            "passed": True,
            "intent_sha256": sha(base / "pilot-intent.json"),
            "vendor_sha256": sha(carried / "vendor.json"),
            "viewer_sha256": sha(staged),
            "donor_commit": source["commit"],
            "files": len(source["files"]),
        }
    assert not Path(temporary).exists()
    ops.retain(base / "viewer-preflight.json", result | {"temporary_stage_removed": True})


def remote_call(ops, owned, script, stem, timeout):
    """Retain source and bounded output on success and nonzero remote exit.

    Only these frozen setup/smoke scripts enter this path. They contain no provider
    keys. Transport failure remains explicitly unknown, never a successful command.
    """
    with stem.with_suffix(".remote.py").open("x") as stream:
        stream.write(script)
    wrapper = (
        "PAYLOAD="
        + repr(base64.b64encode(script.encode()).decode())
        + "\nTIMEOUT="
        + repr(timeout)
        + "\n"
        + r"""
import base64,json,os,signal,subprocess,threading
child=subprocess.Popen(['/usr/bin/python3','-IB','-'],stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE,start_new_session=True)
tails=[bytearray(),bytearray()];counts=[0,0];errors=[];limit=128*1024
def drain(index,stream):
 try:
  while True:
   block=stream.read(4096)
   if not block:break
   counts[index]+=len(block);tails[index].extend(block)
   if len(tails[index])>limit:del tails[index][:-limit]
 except OSError:errors.append('reader_'+str(index))
threads=[threading.Thread(target=drain,args=(i,stream),daemon=True) for i,stream in enumerate((child.stdout,child.stderr))]
for thread in threads:thread.start()
timed_out=False
try:
 child.stdin.write(base64.b64decode(PAYLOAD));child.stdin.close()
 child.wait(timeout=TIMEOUT)
except subprocess.TimeoutExpired:
 timed_out=True
 os.killpg(child.pid,signal.SIGKILL);child.wait(timeout=10)
finally:
 for thread in threads:thread.join(timeout=2)
print(json.dumps({'code':child.returncode,'timed_out':timed_out,'joined':all(not thread.is_alive() for thread in threads),'errors':errors,'counts':counts,'truncated':[count>limit for count in counts],'output':[base64.b64encode(value).decode() for value in tails]}))
"""
    )
    try:
        value = json.loads(ops.ssh(owned, "python3 -IB -", script=wrapper, timeout=timeout + 25))
    except Exception as error:
        ops.retain(
            stem.with_suffix(".remote.receipt.json"),
            {
                "transport_error": type(error).__name__,
                "outcome": "unknown",
                "source_sha256": hashlib.sha256(script.encode()).hexdigest(),
            },
        )
        raise
    output = [base64.b64decode(encoded) for encoded in value.pop("output")]
    for suffix, raw in zip((".remote.stdout", ".remote.stderr"), output):
        with stem.with_suffix(suffix).open("xb") as stream:
            stream.write(raw)
    value["source_sha256"] = hashlib.sha256(script.encode()).hexdigest()
    ops.retain(stem.with_suffix(".remote.receipt.json"), value)
    if value["code"] != 0 or value["timed_out"] or not value["joined"] or value["errors"]:
        raise RuntimeError("remote operation failed; bounded output retained")
    return output[0].decode()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", type=Path)
    parser.add_argument("action", choices=("preflight", "install", "freeze"))
    args = parser.parse_args()
    base = args.base.resolve(strict=True)
    intent = json.loads((base / "pilot-intent.json").read_text())
    dev = Path(intent["devops"])
    ops = load("pilot_install_ops", ROOT / "src/e2e/performance/image-verification-ab/ops.py")
    for name, expected in intent["source_files"].items():
        assert sha(ROOT / name) == expected
    for name, expected in intent["devops_files"].items():
        assert sha(dev / name) == expected
    for name, expected in intent["scripts"].items():
        assert sha(base / name) == expected
    assert (
        subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
        == intent["harness_source"]
    )
    assert not subprocess.check_output(["git", "status", "--porcelain"], cwd=ROOT)
    if args.action == "preflight":
        viewer_preflight(base, intent, ops)
        print(json.dumps({"viewer_preflight": True, "cloud_resources_used": False}))
        return
    preflight = json.loads((base / "viewer-preflight.json").read_text())
    assert preflight["passed"] and preflight["intent_sha256"] == sha(base / "pilot-intent.json")
    assert preflight["vendor_sha256"] == sha(ROOT / "src/viewer/vendor.json")
    assert preflight["viewer_sha256"] == intent["source_files"]["src/viewer/tap/osviz.py"]
    review = json.loads((base / "intent-review.json").read_text())
    assert review["approved"] and review["intent_sha256"] == sha(base / "pilot-intent.json")
    owned_args = SimpleNamespace(lease=intent["lease"], cloud_root=base / "cloud", devops=dev)
    owned = ops.owned(owned_args)
    lease = ops.modules(owned_args)[3]
    lease.require_live(owned, 1800, "pilot installation")
    kit = json.loads((base / "native-build/kit.json").read_text())
    assert (
        kit["commit"] == intent["source"]
        and sha(Path(kit["kit"]) / "kit.json") == kit["kit_digest"]
    )
    if args.action == "install":
        assert json.loads((base / "native-build/receipt.json").read_text())["code"] == 0
        files = {
            name: dev / "scripts/openswarm_cloud/metrics" / name
            for name in ("exporter.py", "snapshot", "install_metrics.sh")
        }
        files.update(
            {
                p.name: p
                for p in SOURCE.glob("*.py")
                if p.name.startswith(
                    ("metrics_", "sender_", "test_metrics_trace", "test_sender_trace")
                )
            }
        )
        files["native_observer.py"] = base / "native_observer.py"
        payload = {
            name: {"data": base64.b64encode(path.read_bytes()).decode(), "sha256": sha(path)}
            for name, path in files.items()
        }
        script = (
            "PAYLOAD="
            + repr(payload)
            + "\n"
            + """
import base64,hashlib,importlib.util,json,os,socket,subprocess
from pathlib import Path
for port in (9090,9100,9101):
 with socket.socket() as sock: assert sock.connect_ex(('127.0.0.1',port)) != 0
root=Path('/opt/openswarm-metrics-trace');root.mkdir(mode=0o700)
stage=root/'stage';stage.mkdir(mode=0o700)
metrics=Path('/opt/openswarm-metrics/stage');metrics.mkdir(parents=True)
for name,item in PAYLOAD.items():
 data=base64.b64decode(item['data']);assert hashlib.sha256(data).hexdigest()==item['sha256']
 with (stage/name).open('xb') as stream:stream.write(data)
 os.chmod(stage/name,0o400)
 if name in ('exporter.py','snapshot','install_metrics.sh'):
  with (metrics/name).open('xb') as stream:stream.write(data)
subprocess.run(['bash',str(metrics/'install_metrics.sh')],check=True,timeout=600)
subprocess.run(['systemctl','stop','openswarm-exporter','prometheus','prometheus-node-exporter'],check=True,timeout=30)
spec=importlib.util.spec_from_file_location('fixture',stage/'metrics_compare.py');module=importlib.util.module_from_spec(spec);spec.loader.exec_module(module)
runs=Path('/var/lib/openswarm');assert not runs.exists() or not list(runs.iterdir())
if runs.exists():runs.rmdir()
module.fixture(runs,24<<20,32)
history=[{'path':str(p.relative_to(runs)),'bytes':p.stat().st_size,'sha256':hashlib.sha256(p.read_bytes()).hexdigest()} for p in sorted(runs.rglob('*')) if p.is_file()]
with (root/'history.json').open('x') as stream:json.dump(history,stream)
print(json.dumps({'installed':True,'history_sha256':hashlib.sha256((root/'history.json').read_bytes()).hexdigest(),'history_files':len(history),'sources':{n:v['sha256'] for n,v in PAYLOAD.items()}}))
"""
        )
        ops.retain(
            base / "install.intent.json",
            {
                "intent_sha256": sha(base / "pilot-intent.json"),
                "payload": {n: v["sha256"] for n, v in payload.items()},
            },
        )
        result = remote_call(ops, owned, script, base / "install", 700)
        with (base / "install.stdout").open("x") as stream:
            stream.write(result)
        ops.retain(base / "install.receipt.json", json.loads(result.splitlines()[-1]))
        return
    installed = json.loads((base / "install.receipt.json").read_text())
    paths = [
        "/opt/openswarm-metrics/exporter.py",
        "/usr/bin/rsync",
        "/etc/prometheus/prometheus.yml",
        "/etc/systemd/system/openswarm-exporter.service",
        "/etc/default/prometheus",
        "/etc/default/prometheus-node-exporter",
    ]
    paths += ["/opt/openswarm-metrics-trace/stage/" + name for name in installed["sources"]]
    script = (
        "PATHS="
        + repr(paths)
        + "\n"
        + """
import hashlib,json
from pathlib import Path
print(json.dumps({'files':{name:hashlib.sha256(Path(name).read_bytes()).hexdigest() for name in PATHS},'boot_id':Path('/proc/sys/kernel/random/boot_id').read_text().strip(),'prometheus':Path('/etc/prometheus/prometheus.yml').read_text(),'history_sha256':hashlib.sha256(Path('/opt/openswarm-metrics-trace/history.json').read_bytes()).hexdigest()}))
"""
    )
    state = json.loads(remote_call(ops, owned, script, base / "installed-state", 60))
    assert state["files"]["/opt/openswarm-metrics/exporter.py"] == intent["exporter_sha256"]
    assert (
        state["history_sha256"] == installed["history_sha256"]
        and "scrape_interval: 5s" in state["prometheus"]
    )
    for name, expected in installed["sources"].items():
        assert state["files"]["/opt/openswarm-metrics-trace/stage/" + name] == expected
    expiration = json.loads((owned.root / "lease.json").read_text())["expires_at"]
    campaign = {
        "experiment": intent.get("experiment", "instrumentation"),
        "source": intent["source"],
        "boot_id": state["boot_id"],
        "files": state["files"],
        "history_sha256": state["history_sha256"],
        "expires_at": expiration,
        "allocation": intent["allocation"],
        "sender_prefix": intent["sender_prefix"],
        "viewer_filters": intent["viewer_filters"],
        "rsync_sha256": state["files"]["/usr/bin/rsync"],
    }
    campaign_bytes = json.dumps(campaign, sort_keys=True, indent=2) + "\n"
    script = (
        "DATA="
        + repr(campaign_bytes)
        + "\n"
        + """
import hashlib,json,os
from pathlib import Path
p=Path('/opt/openswarm-metrics-trace/campaign.json')
with p.open('x') as stream:stream.write(DATA)
os.chmod(p,0o600)
print(json.dumps({'sha256':hashlib.sha256(p.read_bytes()).hexdigest()}))
"""
    )
    expected = hashlib.sha256(campaign_bytes.encode()).hexdigest()
    assert (
        json.loads(remote_call(ops, owned, script, base / "freeze-campaign", 60))["sha256"]
        == expected
    )
    ops.retain(base / "campaign.json", campaign)
    plan = intent | {
        "intent_sha256": sha(base / "pilot-intent.json"),
        "campaign_sha256": expected,
        "kit_digest": kit["kit_digest"],
        "boot_id": state["boot_id"],
        "host": json.loads((owned.root / "resources.json").read_text())["ipv4"],
        "history_sha256": state["history_sha256"],
        "expires_at": expiration,
        "remote_files": state["files"],
        "frozen_at": time.time(),
    }
    ops.retain(base / "installed-readback.json", state)
    ops.retain(base / "pilot-plan.json", plan)
    print(
        json.dumps(
            {
                "frozen": True,
                "plan_sha256": sha(base / "pilot-plan.json"),
                "campaign_sha256": expected,
            }
        )
    )


if __name__ == "__main__":
    main()
