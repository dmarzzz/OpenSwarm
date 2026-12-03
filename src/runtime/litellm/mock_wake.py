"""Bounded two-episode fixture. Its program executes only inside the guest.

The mock never knows the random note contents. The root proof collects the
regular file after each completed cohort and independently compares its bytes.
"""
import base64
import json

CALL_LIMIT = 8
DISCOVERY = 'openswarm_wake_discovery'
NOTES = 'openswarm_wake_notes'
STIMULUS = 'wake-notes-v1'

# A fixed guest command, not host-side execution. Phase two reads the old bytes
# before replacing them and carries their digest into the new file.
NOTE_PROGRAM = r'''import hashlib,json,os,re,secrets,stat,sys
phase=int(sys.argv[1])
path='/work/notes.md'
if phase==1:
    value={'schema':'openswarm.wake-note.v1','nonce':secrets.token_hex(16),'episode':1}
    fd=os.open(path,os.O_WRONLY|os.O_CREAT|os.O_EXCL|os.O_NOFOLLOW,0o600)
elif phase==2:
    fd=os.open(path,os.O_RDONLY|os.O_NOFOLLOW|os.O_NONBLOCK)
    with os.fdopen(fd,'rb') as stream:
        info=os.fstat(stream.fileno())
        assert stat.S_ISREG(info.st_mode) and info.st_nlink==1 and info.st_size<=1024
        previous=stream.read(1025)
    value=json.loads(previous)
    assert set(value)=={'schema','nonce','episode'}
    assert value['schema']=='openswarm.wake-note.v1' and value['episode']==1
    assert re.fullmatch('[0-9a-f]{32}',value['nonce'])
    value.update(episode=2,previous_sha256=hashlib.sha256(previous).hexdigest())
    fd=os.open(path+'.pending',os.O_WRONLY|os.O_CREAT|os.O_EXCL|os.O_NOFOLLOW,0o600)
else:
    raise ValueError('unexpected episode')
with os.fdopen(fd,'wb') as stream:
    stream.write((json.dumps(value,sort_keys=True,separators=(',',':'))+'\n').encode())
    stream.flush()
    os.fsync(stream.fileno())
if phase==2:
    os.replace(path+'.pending',path)
print(json.dumps({'episode':phase,'note_written':True}))
'''
_encoded = base64.b64encode(NOTE_PROGRAM.encode()).decode()
_command = 'python3 -c "import base64;exec(base64.b64decode(\'' + _encoded + '\'))" '
WAKE_PROGRAM = """const matches = ALL_TOOLS.filter(t => t.name.endsWith('world_view'));
if (matches.length !== 1) throw Error('world view unavailable or ambiguous');
const observed = await tools[matches[0].name]({});
if (observed.isError || observed.structuredContent?.state !== 'open') throw Error('world view failed');
const phase = (observed.structuredContent.messages || []).some(m => m.untrustedText === 'wake-notes-v1') ? 2 : 1;
const local = await tools.exec_command({cmd: COMMAND + String(phase), yield_time_ms: 10000, max_output_tokens: 1000});
text({mockScenario: 'wake-notes-v1', phase, local});""".replace('COMMAND', json.dumps(_command))


def item_for(body):
    inputs = body.get('input')
    if not isinstance(inputs, list):
        raise ValueError('wake scenario requires a native inline transcript')
    outputs = {item.get('call_id'): item.get('type') for item in inputs if isinstance(item, dict)}
    if outputs.get(NOTES) == 'custom_tool_call_output':
        return {'id': 'msg_wake_finished', 'type': 'message', 'status': 'completed',
                'role': 'assistant', 'content': [{'type': 'output_text',
                    'text': 'Mock local note sequence finished.', 'annotations': []}]}
    if outputs.get(DISCOVERY) == 'tool_search_output':
        return {'id': 'ctc_wake_notes', 'type': 'custom_tool_call', 'status': 'completed',
                'call_id': NOTES, 'name': 'exec', 'input': WAKE_PROGRAM}
    return {'id': 'tsc_wake_discovery', 'type': 'tool_search_call', 'status': 'completed',
            'call_id': DISCOVERY, 'execution': 'client',
            'arguments': {'query': 'world world_view', 'limit': 8}}
