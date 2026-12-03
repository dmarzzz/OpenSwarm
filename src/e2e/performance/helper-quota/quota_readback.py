"""Bounded helper service quota evidence. No sampling or startup CPU attribution."""
from __future__ import annotations

import hashlib
import json
import re
from fractions import Fraction

SCHEMA = "openswarm.helper-quota.live.v1"
QUOTAS = {"A": 50, "B": 100}


class Refused(Exception):
    """A fixed evidence refusal."""


def require(value, reason):
    if not value:
        raise Refused(reason)


# Invoked only by the owning driver over its pinned host SSH configuration. No
# commands, environments, provider keys, or private config bodies are emitted.
SCRIPT = r'''import hashlib,json,os,re,stat,subprocess,sys,time
from pathlib import Path
run=sys.argv[1]
assert re.fullmatch(r'imgab10211[2-5][ab]',run)
unit='openswarm-'+run+'-helper.service'
slice_unit='openswarm-'+run+'-helper.slice'
slice_path='/openswarm.slice/openswarm-'+run+'.slice/'+slice_unit
leaf=slice_path+'/'+unit
def read(path,limit=1048576):
    fd=os.open(path,os.O_RDONLY|os.O_NOFOLLOW)
    with os.fdopen(fd,'rb') as stream:
        assert stat.S_ISREG(os.fstat(stream.fileno()).st_mode)
        data=stream.read(limit+1)
    assert len(data)<=limit
    return data
def show(name):
    keys=('Id','LoadState','ActiveState','ControlGroup','FragmentPath','DropInPaths')
    if name.endswith('.service'): keys+=('SubState','MainPID','Slice','InvocationID')
    result=subprocess.run(['systemctl','show',name,'--no-pager',*['--property='+k for k in keys]],
                          stdout=subprocess.PIPE,stderr=subprocess.DEVNULL,timeout=10,check=True)
    assert len(result.stdout)<=16384
    value=dict(line.split('=',1) for line in result.stdout.decode().splitlines())
    assert set(value)==set(keys)
    return value
def process(pid):
    value=read('/proc/'+str(pid)+'/stat',8192).decode()
    fields=value[value.rfind(')')+2:].split()
    assert fields[0] not in ('Z','X')
    groups=read('/proc/'+str(pid)+'/cgroup',8192).decode().splitlines()
    assert groups==['0::'+leaf]
    return {'pid':pid,'start_ticks':int(fields[19]),'boot_id':read('/proc/sys/kernel/random/boot_id',128).decode().strip()}
started=time.monotonic_ns()
before=show(unit)
assert before['Id']==unit and before['LoadState']=='loaded' and before['ActiveState']=='active'
assert before['SubState']=='running' and before['Slice']==slice_unit and before['ControlGroup']==leaf
assert before['FragmentPath']=='/etc/systemd/system/'+unit
assert before['DropInPaths']=='/etc/systemd/system/'+unit+'.d/startup-profile.conf'
pid=int(before['MainPID']);assert pid>0
identity=process(pid)
slice_before=show(slice_unit)
assert slice_before['Id']==slice_unit and slice_before['LoadState']=='loaded'
assert slice_before['ActiveState']=='active' and slice_before['ControlGroup']==slice_path
assert slice_before['FragmentPath']=='/etc/systemd/system/'+slice_unit and not slice_before['DropInPaths']
limits=[]
for path in (leaf,slice_path,'/openswarm.slice/openswarm-'+run+'.slice','/openswarm.slice'):
    directory=Path('/sys/fs/cgroup'+path)
    assert directory.is_dir() and not directory.is_symlink()
    limits.append({'path':path,'cpu_max':read(directory/'cpu.max',128).decode().strip()})
files={}
for name,path in [('deployment','/etc/openswarm/deployments/'+run+'/deployment.json'),
                  ('helper','/etc/openswarm/deployments/'+run+'/helper.json'),
                  ('service_unit',before['FragmentPath']),('slice_unit',slice_before['FragmentPath']),
                  ('profile_dropin',before['DropInPaths'])]:
    files[name]=hashlib.sha256(read(path)).hexdigest()
assert before==show(unit) and slice_before==show(slice_unit) and identity==process(pid)
print(json.dumps({'schema':'openswarm.helper-quota.live.v1','run_id':run,'process':identity,
 'service':before,'slice':slice_before,'limits':limits,'file_sha256':files,
 'read_elapsed_ns':time.monotonic_ns()-started,'observed_at':time.time(),
 'meaning':'Point-in-time enforcement before service stop; no startup CPU or throttling measurement'}))
'''


def cpu_rate(value):
    require(isinstance(value, str) and re.fullmatch(r"(?:max|[1-9][0-9]{0,11}) [1-9][0-9]{0,11}", value),
            "invalid_cpu_max")
    quota, period = value.split()
    return None if quota == "max" else Fraction(int(quota), int(period))


def validate(live, factory, deployment, helper, plans, admission, policy, run_id, arm, expected_hashes):
    """Bind actual enforcement to the same exported helper incarnation and plan."""
    require(arm in QUOTAS, "unknown_quota_arm")
    percent = QUOTAS[arm]
    require(live.get("schema") == SCHEMA and live.get("run_id") == run_id
            and live.get("process") == factory["process"] and factory["run_id"] == run_id,
            "live_factory_identity_mismatch")
    process = live["process"]
    require(type(process["pid"]) is int and process["pid"] > 0
            and type(process["start_ticks"]) is int and process["start_ticks"] > 0,
            "live_process_invalid")
    require(live["file_sha256"]["deployment"] == expected_hashes["deployment"]
            and live["file_sha256"]["helper"] == expected_hashes["helper"], "live_export_bytes_changed")
    require(set(live["file_sha256"]) == {"deployment", "helper", "service_unit", "slice_unit", "profile_dropin"}
            and all(re.fullmatch(r"[a-f0-9]{64}", value) for value in live["file_sha256"].values()),
            "live_file_pins_invalid")
    require(deployment["run_id"] == helper["run"] == run_id
            and deployment["caps"]["helper"]["cpu_quota_percent"] == percent,
            "registered_helper_quota_mismatch")
    expected_cpu = {"quota_us": percent * 1000, "period_us": 100000}
    slice_unit = f"openswarm-{run_id}-helper.slice"
    service = f"openswarm-{run_id}-helper.service"
    parent = f"/openswarm.slice/openswarm-{run_id}.slice"
    slice_path = parent + "/" + slice_unit
    leaf = slice_path + "/" + service
    require(policy["services"]["helper"]["cpu"] == expected_cpu
            and plans["service_policy"] == policy["services"], "admission_policy_mismatch")
    choices = [p for p in plans["plans"] if p["admission"] == admission]
    require(len(choices) == 1 and helper["admission"] == admission
            and admission["counts"] == {"agents": 10, "live_world_guests": 1, "replay_world_guests": 1},
            "helper_admission_mismatch")
    reservation = choices[0]["services"]["helper"]
    require(reservation["cpu"] == expected_cpu and reservation["cgroup"] == slice_path,
            "helper_reservation_mismatch")
    unit = live["service"]
    require(unit["Id"] == service and unit["LoadState"] == "loaded"
            and unit["ActiveState"] == "active" and unit["SubState"] == "running"
            and unit["MainPID"] == str(process["pid"]) and unit["ControlGroup"] == leaf
            and unit["Slice"] == slice_unit and re.fullmatch(r"[a-f0-9]{32}", unit["InvocationID"])
            and unit["FragmentPath"] == "/etc/systemd/system/" + service
            and unit["DropInPaths"] == "/etc/systemd/system/" + service + ".d/startup-profile.conf",
            "helper_service_mismatch")
    scope = live["slice"]
    require(scope["Id"] == slice_unit and scope["LoadState"] == "loaded"
            and scope["ActiveState"] == "active" and scope["ControlGroup"] == slice_path
            and scope["FragmentPath"] == "/etc/systemd/system/" + slice_unit and scope["DropInPaths"] == "",
            "helper_slice_mismatch")
    require([row["path"] for row in live["limits"]] == [leaf, slice_path, parent, "/openswarm.slice"],
            "quota_ancestor_coverage")
    require(live["limits"][1]["cpu_max"] == f"{percent * 1000} 100000", "effective_helper_quota_mismatch")
    for row in live["limits"]:
        rate = cpu_rate(row["cpu_max"])
        require(rate is None or rate >= Fraction(percent, 100), "tighter_cpu_ancestor")
    require(type(live["read_elapsed_ns"]) is int and 0 <= live["read_elapsed_ns"] <= 60_000_000_000,
            "quota_readback_time_bound")
    return {"schema": "openswarm.helper-quota.audit.v1", "ok": True, "run_id": run_id,
            "quota_percent": percent, "process": process, "limits": live["limits"],
            "meaning": "Registered, admitted and point-in-time effective helper quota agree. No CPU-use or throttling claim."}


def raw_hash(value):
    """Tests and callers hash retained bytes, never reconstructed JSON values."""
    return hashlib.sha256(value).hexdigest()


def decode(raw):
    require(len(raw) <= 64 * 1024, "quota_readback_size_bound")
    def unique(pairs):
        result = {}
        for key, value in pairs:
            require(key not in result, "duplicate_quota_key")
            result[key] = value
        return result
    return json.loads(raw, object_pairs_hook=unique)
