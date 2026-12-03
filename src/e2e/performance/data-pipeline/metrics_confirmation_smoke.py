"""Exercise both real metrics conditions before admitting native confirmation.

This runs only on the separately owned campaign host through the bounded remote
transport. Empty temporary run directories never count as native work evidence.
"""

SCRIPT = r"""
import importlib.util,json,time
from pathlib import Path
root=Path('/opt/openswarm-metrics-trace')
spec=importlib.util.spec_from_file_location('remote',root/'stage/metrics_pilot_remote.py')
module=importlib.util.module_from_spec(spec);spec.loader.exec_module(module)
campaign=json.loads((root/'campaign.json').read_text())
assert module.digest(root/'campaign.json')==EXPECTED
assert campaign['experiment']=='exporter-confirmation'
assert campaign['boot_id']==module.host_boot_id()
for path,sha in campaign['files'].items():assert module.digest(path)==sha
campaign['observed_source_drift']=[]
results=[]
for mode in ('off','on'):
 row={'run':'metricsconfirm-smoke-'+mode,'mode':mode}
 run=Path('/var/lib/openswarm')/row['run'];run.mkdir()
 out=root/row['run'];finished=None
 try:
  armed=module.arm(campaign,row,out)
  assert armed['metrics_enabled']==(mode=='on') and armed['host_diagnostics'] is False
  assert armed['sender_config_sha256'] is None and not (out/'sender').exists()
  assert not (out/'render').exists()
  assert 'metrics_trace.py' not in armed['services']['openswarm-exporter']['ExecStart']
  time.sleep(7)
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
 receipt=json.loads((out/'observer/receipt.json').read_text())
 assert receipt['ok'] and receipt['enabled']==(mode=='on')
 samples=[json.loads(line) for line in (out/'observer/samples.jsonl').read_text().splitlines()]
 assert len(samples)>=6
 if mode=='on':
  data=json.loads((out/'observer/scrapes.json').read_text())
  assert data['status']=='success'
  series=data['data']['result'];assert len(series)==1
  assert series[0]['metric']['instance']=='127.0.0.1:9101'
  recent=[v for t,v in series[0]['values'] if float(t)>=armed['at']]
  assert recent and all(float(v)==1 for v in recent)
 else:
  assert not (out/'observer/scrapes.json').exists()
  assert all(not (v['cgroup.procs'] or '').strip() and v['rss_kib']==0
             for sample in samples for v in sample['services'].values())
 readback=module.readback(campaign,row,out);assert readback['complete']
 run.rmdir()
 results.append({'mode':mode,'armed':armed,'before_explicit_stop':before,
                 'finish':finished,'readback':readback,'smoke_run_absent':not run.exists()})
print(json.dumps({'passed':True,'conditions':results,'native_performance_evidence':False}))
"""


def run(base, plan, remote_call, ops, owned):
    out = base / "linux-smoke"
    out.mkdir(mode=0o700)
    script = "EXPECTED=" + repr(plan["campaign_sha256"]) + "\n" + SCRIPT
    # remote_call preserves the first failure and output, even when parsing or
    # condition checks fail. A failed smoke cannot create an admission receipt.
    import json

    result = json.loads(remote_call(ops, owned, script, out / "conditions", 180))
    assert result["passed"] and [r["mode"] for r in result["conditions"]] == ["off", "on"]
    ops.retain(out / "conditions.json", result)
    ops.retain(
        base / "linux-smoke.json",
        {
            "passed": True,
            "experiment": plan["experiment"],
            "campaign_sha256": plan["campaign_sha256"],
            "native_performance_evidence": False,
        },
    )
