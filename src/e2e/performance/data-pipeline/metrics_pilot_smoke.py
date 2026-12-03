"""Bounded sender, HTTP-render and observer lifecycle checks before native arms.

This is deliberately outside timing. It proves process/protocol integration on
the installed Linux host, not overhead or native security acceptance.
"""

import argparse
import hashlib
import importlib.util
import json
from pathlib import Path
import shlex
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[4]
SOURCE = Path(__file__).resolve().parent


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", type=Path)
    args = parser.parse_args()
    base = args.base.resolve(strict=True)
    plan = json.loads((base / "pilot-plan.json").read_text())
    assert (
        hashlib.sha256(Path("/usr/bin/rsync").read_bytes()).hexdigest()
        == plan["client_rsync_sha256"]
    )
    for name, sha in plan["source_files"].items():
        assert hashlib.sha256((ROOT / name).read_bytes()).hexdigest() == sha
    ops = load("smoke_ops", ROOT / "src/e2e/performance/image-verification-ab/ops.py")
    owned_args = SimpleNamespace(
        lease=plan["lease"], cloud_root=base / "cloud", devops=Path(plan["devops"])
    )
    owned = ops.owned(owned_args)
    ops.modules(owned_args)[3].require_live(owned, 900, "diagnostic contract smoke")
    review = json.loads((base / "pilot-review.json").read_text())
    assert (
        review["approved"]
        and review["plan_sha256"]
        == hashlib.sha256((base / "pilot-plan.json").read_bytes()).hexdigest()
    )
    if plan.get("experiment") == "exporter-confirmation":
        remote_call = load("smoke_install", SOURCE / "metrics_pilot_install.py").remote_call
        confirmation = load("confirmation_smoke", SOURCE / "metrics_confirmation_smoke.py")
        confirmation.run(base, plan, remote_call, ops, owned)
        print(json.dumps({"passed": True, "native_performance_evidence": False}))
        return
    out = base / "linux-smoke"
    out.mkdir(mode=0o700)
    remote_call = load("smoke_install", SOURCE / "metrics_pilot_install.py").remote_call

    def remote(name, script, timeout):
        return remote_call(ops, owned, script, out / name, timeout)

    script = (
        "EXPECTED="
        + repr(plan["campaign_sha256"])
        + "\n"
        + r"""
import hashlib,importlib.util,json,os,subprocess,time
from pathlib import Path
root=Path('/opt/openswarm-metrics-trace');raw=(root/'campaign.json').read_bytes();assert hashlib.sha256(raw).hexdigest()==EXPECTED
campaign=json.loads(raw);assert campaign['boot_id']==Path('/proc/sys/kernel/random/boot_id').read_text().strip()
for name,sha in campaign['files'].items():assert hashlib.sha256(Path(name).read_bytes()).hexdigest()==sha
assert time.time()<campaign['expires_at']-900
out=root/'smoke';out.mkdir(mode=0o700);(out/'sender').mkdir(mode=0o700)
run=Path('/var/lib/openswarm/metricstrace-smoke');run.mkdir();(run/'witness').mkdir();(run/'witness/events.jsonl').write_text('{}\n')
(out/'sender_trace.py').write_bytes((root/'stage/sender_trace.py').read_bytes());os.chmod(out/'sender_trace.py',0o400)
config={'schema':'openswarm.viewer-sender-intervals.v1','run_root':str(run),'argv':campaign['sender_prefix']+['.',str(run)+'/'],'socket':str(out/'sender/sender.sock'),'rsync_sha256':campaign['rsync_sha256'],'boot_id':campaign['boot_id']}
(out/'config.json').write_text(json.dumps(config));os.chmod(out/'config.json',0o600)
commands=[['systemd-run','--unit=osw-pilot-smoke-sender','--property=RuntimeMaxSec=120','--property=TimeoutStopSec=10','--property=MemoryMax=64M','--property=TasksMax=16','/usr/bin/python3','-IB',str(out/'sender_trace.py'),'collect','--directory',str(out/'sender'),'--max-seconds','90'],['systemd-run','--unit=osw-pilot-smoke-render','--property=RuntimeMaxSec=120','--property=TimeoutStopSec=10','--property=MemoryMax=192M','--property=TasksMax=64','/usr/bin/python3','-IB',str(root/'stage/metrics_trace.py'),'--source','/opt/openswarm-metrics/exporter.py','--source-sha256',campaign['files']['/opt/openswarm-metrics/exporter.py'],'--profile','on','--output',str(out/'render'),'--max-seconds','90','--port','0']]
for command in commands:subprocess.run(command,check=True,timeout=15,capture_output=True)
for _ in range(100):
 if (out/'sender/ready.json').exists() and (out/'render/ready.json').exists():break
 time.sleep(.1)
else:raise RuntimeError('smoke readiness')
print(json.dumps({'sender_config_sha256':hashlib.sha256((out/'config.json').read_bytes()).hexdigest(),'ready':True}))
"""
    )
    error, received, observer = None, None, None
    try:
        ready = json.loads(remote("start", script, 50))
        ops.retain(out / "ready.json", ready)
        destination = out / "mirror"
        destination.mkdir(mode=0o700)
        viewer = load("smoke_viewer", SOURCE / "viewer_trace.py")
        command = viewer.sender_command(
            "/opt/openswarm-metrics-trace/smoke", ready["sender_config_sha256"]
        )
        ssh = [
            "ssh",
            "-i",
            str(owned.keys / "bootstrap_ed25519"),
            "-o",
            "UserKnownHostsFile=" + str(owned.keys / "known_hosts"),
            "-o",
            "GlobalKnownHostsFile=/dev/null",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "IdentitiesOnly=yes",
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
        ]
        argv = ["/usr/bin/rsync", "-az", "--delete", "-e", shlex.join(ssh), "--rsync-path", command]
        for rule in plan["viewer_filters"]:
            argv += ["--filter", rule]
        argv += [
            "root@" + plan["host"] + ":/var/lib/openswarm/metricstrace-smoke/",
            str(destination),
        ]
        code = viewer.run_transfer(argv)
        ops.retain(out / "rsync.receipt.json", {"code": code})
        assert code == 0
        assert (destination / "witness/events.jsonl").read_bytes() == b"{}\n"
        received = json.loads(
            remote(
                "http",
                script="""
import json,urllib.request
from pathlib import Path
out=Path('/opt/openswarm-metrics-trace/smoke');ready=json.loads((out/'render/ready.json').read_text())
with urllib.request.urlopen('http://127.0.0.1:'+str(ready['port'])+'/metrics',timeout=20) as response:
 data=response.read();assert response.status==200 and b'openswarm_' in data
print(json.dumps({'status':200,'bytes':len(data)}))
""",
                timeout=30,
            )
        )
    except Exception as exc:
        error = type(exc).__name__
    finally:
        # Fixed owned units only; stopping/readback is attempted even after setup
        # or transfer failure. A failed smoke never permits the native pilot.
        try:
            result = json.loads(
                remote(
                    "stop",
                    script="""
import importlib.util,json,subprocess
from pathlib import Path
root=Path('/opt/openswarm-metrics-trace/smoke');units=['osw-pilot-smoke-sender','osw-pilot-smoke-render'];states={};errors=[]
for unit in units:
 try:
  r=subprocess.run(['systemctl','stop',unit],capture_output=True,timeout=15)
  if r.returncode:errors.append('stop_'+unit)
 except (OSError,subprocess.SubprocessError):errors.append('stop_'+unit)
 try:states[unit]=subprocess.check_output(['systemctl','show',unit,'--property=MainPID','--property=ActiveState','--property=Result'],text=True,timeout=10)
 except (OSError,subprocess.SubprocessError):errors.append('state_'+unit)
traces={}
for kind in ('sender','render'):
 p=root/kind/'trace.json'
 try:traces[kind]=json.loads(p.read_text())
 except (OSError,ValueError):errors.append('missing_or_invalid_'+kind)
senders=None
try:
 spec=importlib.util.spec_from_file_location('remote',root.parent/'stage/metrics_pilot_remote.py');module=importlib.util.module_from_spec(spec);spec.loader.exec_module(module);senders=module.sender_processes()
 if senders:errors.append('active_senders')
except (OSError,ValueError):errors.append('sender_census')
run=Path('/var/lib/openswarm/metricstrace-smoke')
if not errors and run.is_dir():
 try:(run/'witness/events.jsonl').unlink();(run/'witness').rmdir();run.rmdir()
 except OSError:errors.append('smoke_run_cleanup')
print(json.dumps({'states':states,'traces':traces,'errors':errors,'senders':senders,'smoke_run_absent':not run.exists()}))
""",
                    timeout=70,
                )
            )
            ops.retain(out / "stop-readback.json", result)
            assert not result["errors"] and result["smoke_run_absent"] and result["senders"] == []
            for state in result["states"].values():
                fields = dict(line.split("=", 1) for line in state.splitlines())
                assert (
                    fields["MainPID"] == "0"
                    and fields["ActiveState"] == "inactive"
                    and fields["Result"] == "success"
                )
            sender, render = result["traces"]["sender"], result["traces"]["render"]
            assert (
                sender["ok"]
                and sender["admitted"] == sender["completed"] == len(sender["records"]) == 1
            )
            assert (
                sender["records"][0]["exit_code"] == 0 and sender["records"][0]["interrupted"] == 0
            )
            assert (
                render["ok"]
                and render["request_workers_joined"]
                and len(render["intervals"]["records"]) == 1
            )
            assert render["intervals"]["records"][0]["ok"] == 1
        except Exception as exc:
            error = error or type(exc).__name__
    if error is None:
        try:
            observer = json.loads(
                remote(
                    "observer",
                    script="""
import importlib.util,json
from pathlib import Path
root=Path('/opt/openswarm-metrics-trace')
spec=importlib.util.spec_from_file_location('remote',root/'stage/metrics_pilot_remote.py');module=importlib.util.module_from_spec(spec);spec.loader.exec_module(module)
campaign=json.loads((root/'campaign.json').read_text());campaign['observed_source_drift']=[]
row={'run':'metricstrace-observer-smoke','mode':'off'}
run=Path('/var/lib/openswarm')/row['run'];run.mkdir()
out=root/'observer-smoke';before=None;finished=None
try:
 module.arm(campaign,row,out)
 (out/'observer/stop').touch()
 module.wait_for(lambda:(out/'observer/receipt.json').exists(),10)
 def exited():
  value=module.status('osw-observer-'+row['run'])
  return value if value['MainPID']=='0' else None
 before=module.wait_for(exited,10)
 assert before['ActiveState']=='active' and before['Result']=='success'
finally:
 if out.exists():finished=module.finish(campaign,row,out)
assert finished and finished['finished']
receipt=json.loads((out/'observer/receipt.json').read_text());assert receipt['ok']
run.rmdir()
print(json.dumps({'passed':True,'before_explicit_stop':before,'finish':finished,'observer':receipt,'smoke_run_absent':not run.exists()}))
""",
                    timeout=160,
                )
            )
            ops.retain(out / "observer-readback.json", observer)
            assert observer["passed"] and observer["smoke_run_absent"]
        except Exception as exc:
            error = type(exc).__name__
    ops.retain(
        base / "linux-smoke.json",
        {
            "passed": error is None and received is not None,
            "error": error,
            "http": received,
            "observer": observer,
            "campaign_sha256": plan["campaign_sha256"],
            "native_performance_evidence": False,
        },
    )
    if error:
        raise RuntimeError("Linux smoke failed; original evidence retained")
    print(json.dumps({"passed": True, "native_performance_evidence": False}))


if __name__ == "__main__":
    main()
