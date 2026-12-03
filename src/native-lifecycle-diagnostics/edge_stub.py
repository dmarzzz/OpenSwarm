#!/usr/bin/env python3
"""Bounded diagnostic edge stub. No world, model, replay or scoring authority."""
import argparse, asyncio, json, os, pathlib, re, signal, socket, stat, struct

async def main():
    parser=argparse.ArgumentParser()
    parser.add_argument('--run',required=True)
    parser.add_argument('--count',type=int,choices=(1,3,50),required=True)
    parser.add_argument('--hold',action='store_true')
    args=parser.parse_args()
    if os.geteuid()!=2002 or not re.fullmatch(r'diag(?:1|3|50)(?:-[A-Za-z0-9_-]{1,16})?',args.run):
        raise SystemExit('diagnostic UID/run refused')
    base=pathlib.Path('/run/openswarm')/args.run/'edges'
    counts=[0]*args.count;requests=0;written=0
    active=set();slots=asyncio.Semaphore(256 if args.count==50 else 32);done=asyncio.Event()
    released=args.count!=50 and not args.hold
    def gate_open():
        nonlocal released
        if released:return True
        path=pathlib.Path('/opt/openswarm-rust/diagnostics')/args.run/'barrier-release.json'
        try:fd=os.open(path,os.O_RDONLY|os.O_NOFOLLOW|os.O_NONBLOCK)
        except FileNotFoundError:return False
        with os.fdopen(fd,'rb') as f:
            m=os.fstat(f.fileno())
            if not stat.S_ISREG(m.st_mode) or m.st_uid!=0 or m.st_nlink!=1 or m.st_mode&0o777!=0o444 or m.st_size>1024:raise RuntimeError('barrier receipt refused')
            data=f.read(1025)
        if len(data)>1024:raise RuntimeError('barrier receipt grew')
        value=json.loads(data)
        if value.get('run')!=args.run or value.get('count')!=args.count or not re.fullmatch('[0-9a-f]{64}',value.get('snapshot_sha256','')):raise RuntimeError('barrier binding refused')
        released=True;emit({'kind':'cohort_released','count':args.count,'snapshot_sha256':value['snapshot_sha256']})
        return True
    def emit(value):
        nonlocal written
        raw=(json.dumps(value,separators=(',',':'))+'\n').encode()
        written+=len(raw)
        if written>1024*1024:raise RuntimeError('diagnostic edge log cap')
        os.write(1,raw)
    async def exchange(reader,writer,index):
        nonlocal requests
        task=asyncio.current_task();active.add(task)
        try:
            peer=writer.get_extra_info('socket').getsockopt(socket.SOL_SOCKET,socket.SO_PEERCRED,12)
            if struct.unpack('3i',peer)[1]!=0:return
            if slots.locked():return
            async with slots:
                requests+=1
                if requests>(8192 if args.count==50 else 512):raise RuntimeError('diagnostic request count cap')
                header=await asyncio.wait_for(reader.readuntil(b'\r\n\r\n'),5)
                if len(header)>8192:raise ValueError('header cap')
                lines=header[:-4].split(b'\r\n');method,target,version=lines[0].decode('ascii').split(' ')
                headers={}
                for line in lines[1:]:
                    key,value=line.split(b':',1);key=key.strip().lower()
                    if key in headers:raise ValueError('duplicate header')
                    headers[key]=value.strip()
                if b'transfer-encoding' in headers:raise ValueError('chunking refused')
                length=int(headers.get(b'content-length',b'0'))
                if not 0<=length<=4096:raise ValueError('body cap')
                body=await asyncio.wait_for(reader.readexactly(length),5)
                path=target.split('?',1)[0]
                status=200
                if method=='GET' and path=='/world/view':
                    # Identity comes only from the registered listener slot; guest headers are ignored.
                    value={'state':'open','you':f'agent-{index+1}','cursor':counts[index]}
                    if gate_open():value['stubMove']={'a':'diagnostic'}
                elif method=='GET' and path=='/world/rules':
                    value={'rules':'Diagnostic transport fixture; no world score or model.'}
                elif method=='GET' and path=='/world/wait':
                    deadline=asyncio.get_running_loop().time()+10
                    while not gate_open() and asyncio.get_running_loop().time()<deadline:
                        await asyncio.sleep(.2)
                    value={'state':'open','ready':['mine'] if gate_open() else [],'cursor':counts[index]}
                elif method=='POST' and path=='/world/act':
                    if not gate_open() or json.loads(body)!={'a':'diagnostic'} or counts[index]>=3:
                        raise ValueError('unexpected diagnostic action')
                    counts[index]+=1
                    value={'ok':True,'cursor':counts[index]}
                else:
                    status=404;value={'ok':False,'error':'diagnostic route absent'}
                emit({'kind':'request','slot':index+1,'method':method,'path':path,'acts':counts[index],'peer_uid':0})
                raw=json.dumps(value,separators=(',',':')).encode()
                writer.write(f'HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {len(raw)}\r\nConnection: close\r\n\r\n'.encode()+raw)
                await asyncio.wait_for(writer.drain(),5)
        except Exception as error:
            emit({'kind':'refused','slot':index+1,'error':type(error).__name__})
        finally:
            writer.close()
            try:await asyncio.wait_for(writer.wait_closed(),1)
            except Exception:pass
            active.discard(task)
    servers=[]
    for index in range(args.count):
        path=base/f'edge-{index+1}.sock'
        if path.exists():raise RuntimeError('diagnostic socket already occupied')
        server=await asyncio.start_unix_server(lambda r,w,i=index:exchange(r,w,i),path=path,limit=8193)
        path.chmod(0o600);servers.append(server)
    for sig in (signal.SIGTERM,signal.SIGINT):asyncio.get_running_loop().add_signal_handler(sig,done.set)
    emit({'kind':'ready','diagnostic_only':True,'run':args.run,'uid':os.geteuid(),'sockets':args.count})
    await done.wait()
    for server in servers:server.close()
    for server in servers:await server.wait_closed()
    for task in list(active):task.cancel()
    await asyncio.gather(*active,return_exceptions=True)
    for index in range(args.count):(base/f'edge-{index+1}.sock').unlink()
    emit({'kind':'final','diagnostic_only':True,'acts_by_slot':counts,'requests':requests,'active':len(active)})

if __name__=='__main__':asyncio.run(main())
