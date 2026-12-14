"""Run the kit's interactive chat recovery flow against two temporary saved chat fixtures."""
import hashlib
import json
import os
from pathlib import Path
import platform
import pty
import secrets
import select
import subprocess
import sys
import tempfile
import uuid

KIT = Path(__file__).resolve().parents[1]
HOST = {('Darwin','arm64'):'native', ('Linux','x86_64'):'linux'}.get((platform.system(),platform.machine()))
if not HOST:
    sys.exit("Use an Apple Silicon Mac or x86-64 Linux host.")
sys.dont_write_bytecode = True
sys.argv = [sys.argv[0], str(KIT/HOST)]
from rehearse import BASE, PROVIDER, command, service, unused_port

def interactive(profile, selection, before_confirm, confirm, expect):
    master, slave = pty.openpty()
    try:
        with subprocess.Popen([*BASE,'disown-chat',str(profile)], stdin=slave, stdout=slave,
                              stderr=slave, text=True) as child:
            try:
                os.write(master,(str(selection)+'\n').encode())
                transcript = b''
                while b'Type DISOWN' not in transcript:
                    if not select.select([master],[],[],45)[0]:
                        if child.poll() is not None:
                            raise RuntimeError(repr(transcript))
                        raise TimeoutError('No confirmation prompt. '+repr(transcript))
                    transcript += os.read(master,4096)
                assert b'Lost phone' in transcript
                before_confirm()
                os.write(master,(confirm+'\n').encode())
                child.wait(timeout=45)
                while select.select([master],[],[],0.1)[0]:
                    data = os.read(master,4096)
                    if not data:
                        break
                    transcript += data
                err = transcript.decode('utf8',errors='replace')
                if expect:
                    assert child.returncode and expect in err, err
                else:
                    assert child.returncode==0,err
            except BaseException:
                child.kill()
                child.wait()
                raise
    finally:
        os.close(master)
        os.close(slave)

def main(root):
    os.chdir(root)
    workspace, home, owner = root/'project',root/'.codex',root/'owner'
    os.environ.clear()
    os.environ.update(HOME=str(root), CODEX_HOME=str(home), CLAUDE_CONFIG_DIR=str(root/'.claude'),
                      PYTHONDONTWRITEBYTECODE='1',PATH=str(Path(sys.executable).parent)+':/usr/bin:/bin:/opt/homebrew/bin:/usr/local/bin')
    for name in (workspace,home,home/'sessions',root/'.claude'):
        name.mkdir(mode=0o700)
    records = {}
    threads = []
    histories = {}
    for label in ['Lost phone','Trusted Mac']:
        thread = str(uuid.uuid4())
        control = home/'.kraken-chat-control'/hashlib.sha256(thread.encode()).hexdigest()
        control.mkdir(mode=0o700,parents=True)
        entry = control/'assignment'
        entry.write_text(json.dumps({'frontend':{'id':secrets.token_hex(32),'name':label},
                                     'revision':str(uuid.uuid4())}))
        records[label] = (thread,entry)
        history = home/'sessions'/('rollout-2026-12-13T00-00-00-'+thread+'.jsonl')
        history.write_text(json.dumps({'timestamp':'2026-12-13T00:00:00Z','type':'session_meta',
                                      'payload':{'id':thread,'cwd':str(workspace),'model_provider':'openai'}})+'\n')
        histories[history] = history.read_bytes()
        threads.append({'id':thread,'name':'Existing conversation on '+label,'cwd':str(workspace),
                        'ephemeral':False,'status':{'type':'idle'},'modelProvider':'openai','path':str(history)})
    provider = root/'catalog-provider'
    provider.write_text(PROVIDER.replace('    print(json.dumps', '    if method=="thread/list": result={"data":'+
        repr(threads)+',"nextCursor":None}\n    print(json.dumps'))
    provider.chmod(0o700)
    port = unused_port()
    command('init',owner,'--workspace',workspace,'--port',port)
    with service(port,'serve',owner,'--codex',provider,'--claude','/usr/bin/false'):
        rows = json.loads(command('chats',owner))
        assert len(rows)==2 and all(row['local'] for row in rows),rows
        lost, lost_entry = records['Lost phone']
        other, other_entry = records['Trusted Mac']
        saved_other = other_entry.read_bytes()
        selection = next(i for i,row in enumerate(rows,1) if row['thread']==lost)
        current = json.loads(lost_entry.read_text())
        original = current['revision']
        interactive(owner,selection,lambda:None,'cancel','Cancelled')
        assert json.loads(lost_entry.read_text()) == current
        def race():
            current['revision'] = str(uuid.uuid4())
            lost_entry.write_text(json.dumps(current))
        interactive(owner,selection,race,'DISOWN','controller changed')
        assert json.loads(lost_entry.read_text()) == current
        command('disown-chat',owner,lost,original,deny='controller changed')
        print('PASS  Two assigned chats, cancel held and a controller change between selection and confirmation prevented stale removal')
        interactive(owner,selection,lambda:None,'DISOWN',None)
        assert not lost_entry.exists()
        assert other_entry.read_bytes()==saved_other
        assert all(f.read_bytes()==expected for f,expected in histories.items())
        assert [row['thread'] for row in json.loads(command('chats',owner))]==[other]
        print('PASS  Disown-chat removed only the selected controller. Both saved records and the other assignment stayed byte-identical')

if __name__=='__main__':
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix='k-chat-',dir='/tmp') as tmp:
        main(Path(tmp).resolve())
