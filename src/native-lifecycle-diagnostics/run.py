#!/usr/bin/env python3
"""Root operator fixture for1+0/3+0 guest diagnostics, never production acceptance."""
import argparse,hashlib,json,os,pathlib,re,resource,select,shutil,signal,socket,stat,subprocess,sys,time
BASE=pathlib.Path('/opt/openswarm-rust/diagnostics')
CAPS={'coordinator':(50000,512<<20,64,1024),'edge':(100000,1024<<20,128,4096),'helper':(50000,512<<20,256,8192)}
# Reviewed base, bounded operator diagnostics, and the explicit endpoint-group fix.
REVIEWED_HELPERS={'1e7a73a0880ce1301bbf40a155d24730c85b7e8c','05bfc6307a2488fa4b034552e340a6e6ffceb140','d88e4ed1581c0c7f21360469fe0ec5de8970b677'}

def service_caps(config, fault_one=False):
    caps=dict(CAPS)
    if fault_one:
        if len(config['recipes'])!=3 or config['admission']['totals']['cpu']!={'num':9,'den':1} or config['limits']['concurrent_starts']!=1 or any(r['settings'].get('episode_timeout_s')!='120' for r in config['recipes']):raise RuntimeError('fault helper CPU/serial-start/time reservation differs')
        caps['helper']=(200000,512<<20,256,8192)
    if len(config['recipes'])==50:
        cpu=config['admission']['totals']['cpu']
        if cpu!={'num':65,'den':2} or config['limits']['concurrent_starts']!=1 or any(r['settings'].get('episode_timeout_s')!='600' for r in config['recipes']):raise RuntimeError('cohort helper CPU/serial-start/time reservation differs')
        caps['helper']=(200000,512<<20,256,8192)
    return caps

def digest(path):
    h=hashlib.sha256()
    with pathlib.Path(path).open('rb') as source:
        for data in iter(lambda:source.read(1<<20),b''):h.update(data)
    return h.hexdigest()

def sealed_json(path):
    path=pathlib.Path(path)
    for ancestor in [*reversed(path.parents),path]:
        m=ancestor.lstat()
        if m.st_uid!=0 or m.st_mode&0o022 or stat.S_ISLNK(m.st_mode):raise RuntimeError('unsealed input '+str(ancestor))
    fd=os.open(path,os.O_RDONLY|os.O_NOFOLLOW|os.O_NONBLOCK)
    with os.fdopen(fd,'rb') as source:
        m=os.fstat(source.fileno())
        if not stat.S_ISREG(m.st_mode) or m.st_nlink!=1 or m.st_size>1<<20:raise RuntimeError('bounded input refused')
        data=source.read((1<<20)+1)
    if len(data)>1<<20:raise RuntimeError('growing input refused')
    return json.loads(data)

def write_json(path,value,mode=0o400):
    with pathlib.Path(path).open('x') as f:
        json.dump(value,f,indent=2);f.write('\n');f.flush();os.fsync(f.fileno())
    pathlib.Path(path).chmod(mode)
    fd=os.open(pathlib.Path(path).parent,os.O_DIRECTORY);os.fsync(fd);os.close(fd)

def directory(path,mode=0o755,uid=0,gid=0):
    path=pathlib.Path(path);path.mkdir(mode=mode)
    os.chown(path,uid,gid);path.chmod(mode)

def ancestor(path):
    path=pathlib.Path(path)
    if not path.exists():directory(path)
    m=path.lstat()
    if not stat.S_ISDIR(m.st_mode) or m.st_uid!=0 or m.st_mode&0o022:raise RuntimeError('untrusted ancestor '+str(path))

def verify_root_identity(proc,jail,startup):
    # StartupReadback commits the immutable vm.json anchor, not the directory inode.
    anchor=(proc/'root/vm.json').stat();expected_anchor=(jail/'vm.json').stat()
    root=(proc/'root').stat();expected_root=jail.stat()
    if (anchor.st_dev,anchor.st_ino)!=(startup['root_device'],startup['root_inode']) or (anchor.st_dev,anchor.st_ino)!=(expected_anchor.st_dev,expected_anchor.st_ino) or (root.st_dev,root.st_ino)!=(expected_root.st_dev,expected_root.st_ino):raise RuntimeError('live VMM root/anchor identity differs')


class CohortBarrier:
    """Root-only diagnostic proof: do not release work until every registered VMM is live."""
    def __init__(self,stage,config,manifest):
        self.stage=stage;self.config=config;self.manifest=manifest
        self.sequence=0;self.startups={};self.last={};self.ready=set();self.count=manifest['count']

    def advance(self):
        while True:
            path=pathlib.Path(self.config['evidence_dir'])/'receipts'/f'event-{self.sequence:012}.json'
            if not path.exists():break
            receipt=sealed_json(path)
            if receipt['sequence']!=self.sequence or receipt['run']!=self.manifest['run'] or receipt['config']!=self.manifest['config_digest'] or receipt['protocol']!='openswarm.lifecycle.receipt.v1':raise RuntimeError('cohort root receipt binding differs')
            status=receipt['status'];handle=status['handle'];self.last[handle]=status
            if status['role']!='agent' or status['state'] not in ('registered','starting','running') or status['failure'] is not None:raise RuntimeError('cohort guest failed before release')
            if receipt.get('startup') is not None:
                if handle in self.startups:raise RuntimeError('duplicate cohort startup')
                self.startups[handle]=receipt['startup']
            fact=receipt.get('fact') or {}
            if fact.get('k')=='ready':self.ready.add(handle)
            if fact.get('k')=='probe' and not fact['ok']:raise RuntimeError('cohort probe failed before release')
            self.sequence+=1
            if self.sequence>300000:raise RuntimeError('cohort receipt count cap')
        if len(self.startups)!=self.count or len(self.ready)!=self.count:return None
        if set(self.startups)!=self.ready or any(s['state']!='running' for s in self.last.values()):raise RuntimeError('cohort readiness differs')
        typed=subprocess.run([str(self.stage/'bin/client'),'verify-live',str(self.stage/'envelope.json')],capture_output=True,text=True,timeout=30)
        if typed.returncode!=0:raise RuntimeError('typed live receipts refused: '+typed.stderr[:1024])
        pinned=[];poll=select.poll();observed=[];handles_by_fd={}
        try:
            for handle,startup in sorted(self.startups.items()):
                vmm=startup['admitted']['vmm'];pid=vmm['pid'];uid=startup['jailed_uid'];proc=pathlib.Path('/proc')/str(pid)
                fd=os.pidfd_open(pid,0);pinned.append(fd);handles_by_fd[fd]=handle;poll.register(fd,select.POLLIN|select.POLLHUP|select.POLLERR)
                expected=startup['admitted']['cgroup'];cg=pathlib.Path('/sys/fs/cgroup/firecracker')/('os-'+handle)
                if (proc/'cgroup').read_text().strip()!=expected['path']:raise RuntimeError('live VMM cgroup differs')
                for name,key in [('cpu.max','cpu_max'),('memory.max','memory_max'),('memory.swap.max','memory_swap_max'),('memory.oom.group','memory_oom_group'),('pids.max','pids_max')]:
                    if (cg/name).read_text().strip()!=expected[key]:raise RuntimeError('live VMM limit differs: '+name)
                pit=startup['pit'];pit_proc=pathlib.Path('/proc')/str(pit['pid']);pit_stat=(pit_proc/'stat').read_text();tail=pit_stat[pit_stat.rfind(')')+2:].split()
                if int(tail[19])!=pit['start_time'] or not int(tail[6])&0x200000 or (pit_proc/'cgroup').read_text().strip()!=expected['path'] or (pit_proc/'comm').read_text().strip()!=f'kvm-pit/{pid}':raise RuntimeError('owned PIT identity differs')
                if {int(p) for p in (cg/'cgroup.procs').read_text().split()}!={pid,pit['pid']}:raise RuntimeError('live cgroup members differ')
                tids=[]
                for task in (proc/'task').iterdir():
                    fields={line.split(':',1)[0]:line.split(':',1)[1].strip() for line in (task/'status').read_text().splitlines() if ':' in line}
                    if [int(x) for x in fields['Uid'].split()]!=[uid]*4 or [int(x) for x in fields['Gid'].split()]!=[uid]*4 or int(fields['CapEff'],16)!=0 or fields['Seccomp']!='2' or int(fields['Seccomp_filters'])<1:raise RuntimeError('live VMM privilege readback differs')
                    tids.append(int(task.name))
                if set(tids)!={t['tid'] for t in startup['threads']}:raise RuntimeError('live VMM thread set differs')
                verify_root_identity(proc,pathlib.Path(self.config['jail_base'])/'firecracker'/('os-'+handle)/'root',startup)
                net=(proc/'ns/net').stat();mount=(proc/'ns/mnt').stat()
                if (net.st_dev,net.st_ino)!=(startup['network_namespace_device'],startup['network_namespace_inode']) or mount.st_ino!=startup['mount_namespace_inode'] or not startup['no_network_device']:raise RuntimeError('live VMM isolation identity differs')
                observed.append({'handle':handle,'pid':pid,'pid_start_time':int((proc/'stat').read_text().split(') ',1)[1].split()[19]),'jailed_uid':uid,'pit':pit,'threads':sorted(tids),'network_namespace_inode':net.st_ino,'cgroup':expected,'startup_digest':self.last[handle]['startup']})
            if len({r['pid'] for r in observed})!=self.count or len({r['jailed_uid'] for r in observed})!=self.count or len({r['network_namespace_inode'] for r in observed})!=self.count or poll.poll(0):raise RuntimeError('cohort not simultaneously alive')
            snapshot={'diagnostic_only':True,'run':self.manifest['run'],'config_digest':self.manifest['config_digest'],'observed_live_count':self.count,'peak_live_count':self.count,'pidfds_live_together':True,'observed_at':time.time(),'typed_receipts':json.loads(typed.stdout),'guests':observed}
            path=self.stage/'cohort-live.json';write_json(path,snapshot,0o444)
            # Keep every pidfd pinned through the durable proof and release publication.
            if poll.poll(0):raise RuntimeError('cohort died before release publication')
            release={'run':self.manifest['run'],'count':self.count,'snapshot_sha256':digest(path)}
            if self.manifest.get('fault_one'):
                release['fault_sha256']=self.inject_fault(handles_by_fd,observed,poll,digest(path))
            write_json(self.stage/'barrier-release.json',release,0o444)
            return snapshot
        finally:
            for fd in pinned:os.close(fd)

    def inject_fault(self,handles_by_fd,observed,poll,snapshot_digest):
        """Kill only the registered first guest via its already pinned live pidfd."""
        public=sealed_json(self.stage/'envelope.json')['public_recipes']
        if self.count!=3 or len(public)!=3 or public[0]['participant']!='agent-1':raise RuntimeError('fault target recipe differs')
        target=[row for row in observed if self.last[row['handle']]['recipe']==public[0]['recipe']]
        if len(target)!=1:raise RuntimeError('fault target handle differs')
        target=target[0];fds=[fd for fd,handle in handles_by_fd.items() if handle==target['handle']]
        if len(fds)!=1 or poll.poll(0):raise RuntimeError('fault target pidfd is not live')
        intent={'diagnostic_only':True,'run':self.manifest['run'],'config_digest':self.manifest['config_digest'],'participant':'agent-1','recipe':public[0]['recipe'],'handle':target['handle'],'pid':target['pid'],'pid_start_time':target['pid_start_time'],'startup_digest':target['startup_digest'],'snapshot_sha256':snapshot_digest,'signal':'SIGKILL','pidfd_bound':True}
        write_json(self.stage/'fault-intent.json',intent,0o444)
        if poll.poll(0):raise RuntimeError('cohort died before owned fault')
        signal.pidfd_send_signal(fds[0],signal.SIGKILL,None,0)
        target_poll=select.poll();target_poll.register(fds[0],select.POLLIN|select.POLLHUP|select.POLLERR)
        if not target_poll.poll(5000):raise RuntimeError('fault target did not exit')
        poll.unregister(fds[0])
        if poll.poll(0):raise RuntimeError('healthy cohort guest exited before release')
        write_json(self.stage/'fault-receipt.json',{'intent_sha256':digest(self.stage/'fault-intent.json'),'target_pidfd_exited':True,'remaining_live_count':2,'recorded_at':time.time()},0o444)
        return digest(self.stage/'fault-receipt.json')

def expected_actions(manifest):
    return [0,3,3] if manifest.get('fault_one') else [3]*manifest['count']

def verify_fault_journal(stage):
    path=stage/'client/journey.jsonl'
    if path.stat().st_size>64<<20:raise RuntimeError('fault journal cap')
    outcomes=[];finals=[]
    with path.open() as source:
        for line in iter(lambda:source.readline((1<<20)+1),''):
            if len(line)>1<<20:raise RuntimeError('fault journal row cap')
            row=json.loads(line)
            if row.get('kind')=='guest_outcome':outcomes.append(row)
            if row.get('kind')=='final':finals.append(row)
    if len(outcomes)!=3 or {row['participant']:row['ok'] for row in outcomes}!={'agent-1':False,'agent-2':True,'agent-3':True} or len(finals)!=1 or finals[0]['complete'] or len(finals[0]['failures'])!=1:raise RuntimeError('fault journal has unexpected failure set')
    return {'expected_failed_participant':'agent-1','healthy_completed':2,'victim_survivors_claimed':False}

def prepare(args):
    envelope=sealed_json(args.envelope);config=envelope['config'];run=config['run']
    match=re.fullmatch(r'diag(1|3|50)(?:-[A-Za-z0-9_-]{1,16})?',run)
    if not envelope.get('diagnostic_only') or not match:raise RuntimeError('diagnostic run refused')
    count=len(config['recipes'])
    if count not in (1,3,50) or int(match.group(1))!=count:raise RuntimeError('diagnostic count refused')
    caps=service_caps(config,args.fault_one)
    expected={'socket_dir':f'/run/openswarm/{run}/lifecycle','state_dir':f'/var/lib/openswarm/{run}/helper','evidence_dir':f'/var/lib/openswarm/{run}/evidence','artifact_dir':'/opt/openswarm-rust/artifacts','jail_base':f'/srv/{run}'}
    if any(config[key]!=value for key,value in expected.items()):raise RuntimeError('fixture path mapping differs')
    if config['coordinator_uid']!=2001 or config['witness_uid']!=2005 or config['witness_gid']!=2005:raise RuntimeError('fixture identities differ')
    if 'endpoint_gid' in config and config['endpoint_gid']!=2001:raise RuntimeError('fixture endpoint group differs')
    for i,recipe in enumerate(config['recipes'],1):
        if recipe['role']!='agent' or recipe['bundle'] is not None or recipe['upstream_port']!=4000 or recipe['single_connection'] or recipe['upstream']!={'path':f'/run/openswarm/{run}/edges/edge-{i}.sock','uid':2002}:raise RuntimeError('fixture role/edge mapping differs')
        if recipe['settings'].get('client')!='scripted' or recipe['settings'].get('episodes')!='1':raise RuntimeError('only one scripted diagnostic episode is allowed')
    ancestor(BASE);stage=BASE/run;directory(stage);directory(stage/'bin')
    for name,source in [('helper',args.helper),('client',args.client),('edge_stub.py',args.stub)]:
        target=stage/'bin'/name
        with pathlib.Path(source).open('rb') as src,target.open('xb') as out:shutil.copyfileobj(src,out)
        target.chmod(0o555)
    write_json(stage/'envelope.json',envelope,0o444);write_json(stage/'config.json',config)
    subprocess.run([str(stage/'bin/client'),'validate',str(stage/'envelope.json')],check=True)
    manifest={'run':run,'config_digest':envelope['config_digest'],'image_sha256':config['recipes'][0]['rootfs']['sha256'],'count':count,'fault_one':args.fault_one,'service_caps':caps,'binaries':{name:digest(stage/'bin'/name) for name in ('helper','client','edge_stub.py')},'diagnostic_only':True}
    write_json(stage/'manifest.json',manifest)
    print(json.dumps({'prepared':str(stage),'executed':False,'manifest':manifest}))

def child(stage,role):
    manifest=sealed_json(stage/'manifest.json');run=manifest['run']
    cgroup=pathlib.Path('/sys/fs/cgroup')/('openswarm-diagnostic-'+run)/role
    cgroup.joinpath('cgroup.procs').write_text(str(os.getpid()))
    nofile=manifest['service_caps'][role][3];resource.setrlimit(resource.RLIMIT_NOFILE,(nofile,nofile))
    if role=='helper':command=[str(stage/'bin/helper'),str(stage/'config.json')]
    elif role=='edge':
        resource.setrlimit(resource.RLIMIT_FSIZE,(1<<20,1<<20))
        command=['/usr/bin/setpriv','--reuid','2002','--regid','2002','--clear-groups','/usr/bin/python3','-I',str(stage/'bin/edge_stub.py'),'--run',run,'--count',str(manifest['count'])]
        if manifest.get('fault_one'):command.append('--hold')
    else:
        resource.setrlimit(resource.RLIMIT_FSIZE,(64<<20,64<<20))
        command=['/usr/bin/setpriv','--reuid','2001','--regid','2001','--clear-groups',str(stage/'bin/client'),'run',str(stage/'envelope.json'),str(stage/'client/journey.jsonl')]
    os.execve(command[0],command,{'PATH':'/usr/sbin:/usr/bin:/sbin:/bin'})

def execute(args):
    stage=pathlib.Path(args.stage);manifest=sealed_json(stage/'manifest.json');approval=sealed_json(args.approval);run=manifest['run']
    if stage!=BASE/run:raise RuntimeError('stage identity differs')
    for field in ('config_digest','image_sha256'):
        if approval.get(field)!=manifest[field]:raise RuntimeError('approval does not bind '+field)
    if approval.get('helper_commit') not in REVIEWED_HELPERS or not approval.get('helper_review_approved') or not approval.get('guest_review_approved') or not approval.get('guest_commit') or not approval.get('docker_stopped'):raise RuntimeError('review/image/runtime gates are unresolved')
    if manifest.get('fault_one') and approval.get('fixed_fault_participant')!='agent-1':raise RuntimeError('fixed fault approval is missing')
    if subprocess.run(['/usr/bin/pgrep','-x','dockerd'],capture_output=True).returncode==0:raise RuntimeError('Docker daemon is still active')
    for name,sha in manifest['binaries'].items():
        if digest(stage/'bin'/name)!=sha:raise RuntimeError('frozen binary changed')
    config=sealed_json(stage/'config.json')
    caps=service_caps(config,manifest.get('fault_one',False))
    if {role:list(values) for role,values in caps.items()}!=manifest['service_caps']:raise RuntimeError('manifest service limits differ')
    for artifact in [config[key] for key in ('firecracker','jailer','kernel','ip')]+[recipe['rootfs'] for recipe in config['recipes']]:
        path=pathlib.Path(config['artifact_dir'])/artifact['file'];m=path.lstat()
        if not stat.S_ISREG(m.st_mode) or m.st_uid!=0 or m.st_nlink!=1 or m.st_mode&0o022 or m.st_size>artifact['max_bytes'] or digest(path)!=artifact['sha256']:raise RuntimeError('registered artifact differs: '+str(path))
    for path in ('/run/openswarm','/var/lib/openswarm','/srv'):ancestor(path)
    directory(f'/run/openswarm/{run}');directory(f'/var/lib/openswarm/{run}')
    directory(config['socket_dir'],0o750,gid=2001);directory(config['state_dir'],0o700)
    directory(config['evidence_dir'],0o750,gid=2005);directory(config['jail_base'],0o700)
    directory(f'/run/openswarm/{run}/edges',0o700,2002,2002)
    directory(stage/'client',0o700,2001,2001)
    cg=pathlib.Path('/sys/fs/cgroup')/('openswarm-diagnostic-'+run);cg.mkdir()
    cg.joinpath('cgroup.subtree_control').write_text('+cpu +memory +pids')
    cgroups={};processes={};logs={};result={'diagnostic_only':True,'run':run,'manifest':manifest,'started_at':time.time(),'services':{},'complete':False}
    try:
        for role,(cpu,memory,pids,nofile) in caps.items():
            leaf=cg/role;leaf.mkdir();cgroups[role]=leaf
            for name,value in {'cpu.max':f'{cpu} 100000','memory.max':str(memory),'memory.swap.max':'0','memory.oom.group':'1','pids.max':str(pids)}.items():
                leaf.joinpath(name).write_text(value)
                if leaf.joinpath(name).read_text().strip()!=value:raise RuntimeError('service controller readback differs')
        def start(role):
            logs[role]=(stage/(role+'.log')).open('xb')
            process=subprocess.Popen(['/usr/bin/python3','-I',str(pathlib.Path(__file__).resolve()),'__child',str(stage),role],stdout=logs[role],stderr=subprocess.STDOUT,start_new_session=True)
            processes[role]=process
        def wait_ready(path,role,seconds):
            deadline=time.monotonic()+seconds
            while not pathlib.Path(path).exists():
                if processes[role].poll() is not None:raise RuntimeError(role+' exited before ready')
                if time.monotonic()>deadline:raise RuntimeError(role+' startup timeout')
                time.sleep(.1)
        start('edge');wait_ready(config['recipes'][-1]['upstream']['path'],'edge',10)
        start('helper');wait_ready(pathlib.Path(config['socket_dir'])/'control.sock','helper',60)
        barrier=CohortBarrier(stage,config,manifest) if manifest['count']==50 or manifest.get('fault_one') else None
        start('coordinator');deadline=time.monotonic()+(600 if manifest['count']==50 else 300)
        while processes['coordinator'].poll() is None:
            if time.monotonic()>deadline:raise RuntimeError('diagnostic client deadline')
            if processes['helper'].poll() is not None or processes['edge'].poll() is not None:raise RuntimeError('diagnostic service exited early')
            if any((stage/(role+'.log')).stat().st_size>1<<20 for role in ('helper','edge')):raise RuntimeError('service log exceeded cap')
            if barrier is not None and not result.get('cohort_live'):
                snapshot=barrier.advance()
                if snapshot is not None:result['cohort_live']={'count':manifest['count'],'snapshot_sha256':digest(stage/'cohort-live.json')}
            time.sleep(.2)
        result['client_exit']=processes['coordinator'].returncode
        expected_exit=1 if manifest.get('fault_one') else 0
        if result['client_exit']!=expected_exit:raise RuntimeError('diagnostic client exit differs; inspect journal')
        if manifest.get('fault_one'):
            if not (stage/'fault-receipt.json').exists():raise RuntimeError('owned fault receipt missing')
            result['fault_journey']=verify_fault_journal(stage)
        result['journey_passed']=True
    except Exception as error:
        result['error']=str(error)
    finally:
        for role in ('coordinator','helper','edge'):
            if role not in processes:continue
            process=processes[role]
            if process.poll() is None:process.send_signal(signal.SIGTERM)
            try:process.wait(timeout=120 if role=='helper' else 10)
            except subprocess.TimeoutExpired:
                result.setdefault('shutdown_timeouts',[]).append(role)
                os.killpg(process.pid,signal.SIGKILL);process.wait()
            result['services'][role]={'pid':process.pid,'exit_code':process.returncode}
            logs[role].close()
        try:
            result['service_readbacks']={}
            for role,leaf in cgroups.items():
                result['service_readbacks'][role]={name:leaf.joinpath(name).read_text().strip() for name in ('cpu.max','memory.max','memory.swap.max','memory.oom.group','pids.max','cgroup.events','cgroup.procs')}
                if 'populated 0' in result['service_readbacks'][role]['cgroup.events'] and not result['service_readbacks'][role]['cgroup.procs']:
                    leaf.rmdir()
            try:cg.rmdir()
            except OSError:result['service_cgroup_removal_failed']=True
            result['helper_sockets_absent']=all(not pathlib.Path(config['socket_dir']).joinpath(name).exists() for name in ('control.sock','stop.sock'))
            result['edge_sockets_absent']=all(not pathlib.Path(recipe['upstream']['path']).exists() for recipe in config['recipes'])
            result['receipt_count']=len(list(pathlib.Path(config['evidence_dir']).glob('receipts/event-*.json')))
            try:
                verified=subprocess.run([str(stage/'bin/client'),'verify-fault' if manifest.get('fault_one') else 'verify',str(stage/'envelope.json')],capture_output=True,text=True,timeout=30)
                result['typed_receipts']={'exit_code':verified.returncode,'stdout':verified.stdout[:8192],'stderr':verified.stderr[:8192]}
                handles=set();uids=set();remaining=[]
                for path in sorted(pathlib.Path(config['evidence_dir']).glob('receipts/event-*.json')):
                    receipt=sealed_json(path)
                    mirror=pathlib.Path(config['state_dir'])/path.name
                    if path.read_bytes()!=mirror.read_bytes():raise RuntimeError('immutable receipt mirrors differ')
                    handle=receipt['status']['handle'];handles.add(handle)
                    if receipt.get('startup') is not None:
                        startup=receipt['startup'];uids.add(startup['jailed_uid'])
                        if pathlib.Path('/proc',str(startup['admitted']['vmm']['pid'])).exists():remaining.append('VMM pid still present')
                        pit=pathlib.Path('/proc',str(startup['pit']['pid']),'stat')
                        if pit.exists():
                            line=pit.read_text();start=int(line[line.rfind(')')+2:].split()[19])
                            if start==startup['pit']['start_time']:remaining.append('owned PIT still present')
                for handle in handles:
                    for path in [pathlib.Path(config['jail_base'])/'firecracker'/('os-'+handle),pathlib.Path('/sys/fs/cgroup/firecracker')/('os-'+handle),pathlib.Path('/var/run/netns')/('os-'+handle)]:
                        if path.exists():remaining.append(str(path))
                for uid in uids:
                    path=pathlib.Path('/var/lib/openswarm-lifecycle/uids')/str(uid)
                    if path.exists():remaining.append(str(path))
                for proc in pathlib.Path('/proc').iterdir():
                    if not proc.name.isdigit():continue
                    try:
                        values={int(v) for line in (proc/'status').read_text().splitlines() if line.startswith('Uid:') for v in line.split()[1:]}
                        if values&(uids|{2001,2002}):remaining.append('owned UID process '+proc.name)
                    except FileNotFoundError:pass
                result['remaining_owned_resources']=remaining
                edge_events=[json.loads(line) for line in (stage/'edge.log').read_text().splitlines() if line.startswith('{')]
                result['edge_final']=edge_events[-1] if edge_events else None
                result['independent_diagnostic_readback']=verified.returncode==0 and not remaining and result['edge_final']=={'kind':'final','diagnostic_only':True,'acts_by_slot':expected_actions(manifest),'requests':result['edge_final'].get('requests'),'active':0}
            except Exception as error:result['readback_error']=str(error)
        except Exception as error:
            result['cleanup_readback_error']=str(error)
        result['complete']=bool(result.get('independent_diagnostic_readback') and result.get('journey_passed') and ((manifest['count']!=50 and not manifest.get('fault_one')) or result.get('cohort_live')) and not result.get('shutdown_timeouts') and not result.get('service_cgroup_removal_failed') and not result.get('cleanup_readback_error') and result.get('helper_sockets_absent',False) and result.get('edge_sockets_absent',False) and result['services'].get('helper',{}).get('exit_code')==0)
        result['finished_at']=time.time();write_json(stage/'diagnostic-receipt.json',result,0o444)
        print(json.dumps(result,indent=2))
    if not result['complete']:raise SystemExit(1)

def main():
    if os.geteuid()!=0 or socket.gethostname()!='openswarm-rust-validation':raise SystemExit('dedicated root worker only')
    if len(sys.argv)==4 and sys.argv[1]=='__child':return child(pathlib.Path(sys.argv[2]),sys.argv[3])
    parser=argparse.ArgumentParser();sub=parser.add_subparsers(dest='mode',required=True)
    prep=sub.add_parser('prepare')
    for field in ('envelope','helper','client','stub'):prep.add_argument('--'+field,required=True)
    prep.add_argument('--fault-one',action='store_true',help='fixed three-guest owned-pidfd failure diagnostic')
    run=sub.add_parser('execute');run.add_argument('--stage',required=True);run.add_argument('--approval',required=True)
    args=parser.parse_args()
    if args.mode=='prepare':prepare(args)
    else:execute(args)
if __name__=='__main__':main()
