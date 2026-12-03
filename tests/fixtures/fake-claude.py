#!/usr/bin/env python3
import json
import os
import sys
import time
from pathlib import Path


def send(**event):
    print(json.dumps(event), flush=True)


args = sys.argv[1:]
assert args[0] == '-p' and '--verbose' in args and 'CLAUDECODE' not in os.environ
assert args[args.index('--input-format') + 1] == 'stream-json'
assert args[args.index('--output-format') + 1] == 'stream-json'
selector, session = args[1:3]
assert selector in ('--session-id', '--resume')
mode = os.environ['FAKE_CLAUDE_MODE']
first = json.loads(sys.stdin.readline())
assert first['type'] == 'user' and first['session_id'] == session
assert first['message']['role'] == 'user' and first['uuid']
with Path('transcript.jsonl').open('a') as out:
    print(json.dumps({'cwd': os.getcwd(), 'args': args, 'input': first}), file=out)

# Include the same event shapes as the CLI, but no provider or credentials.
send(type='system', subtype='init', session_id=session)
if mode in ('stop', 'reject', 'signal'):
    Path('active').touch()
    cmd = json.loads(sys.stdin.readline())
    assert cmd['type'] == 'control_request'
    assert cmd['request'] == {'subtype': 'interrupt', 'cancel_queued': True}
    with Path('interrupt.jsonl').open('a') as out:
        print(json.dumps(cmd), file=out)
    send(type='control_response', response={'request_id': 'unrelated', 'subtype': 'success'})
    if mode == 'reject':
        send(type='control_response', response={'request_id': cmd['request_id'], 'subtype': 'error'})
        for _ in range(500):
            if Path('release').exists():
                break
            time.sleep(0.01)
        else:
            raise RuntimeError('test did not release Claude')
    else:
        send(type='control_response', response={'request_id': cmd['request_id'], 'subtype': 'success'})
        send(type='result', is_error=True, session_id=session, subtype='error_during_execution')
        assert sys.stdin.read() == ''
        sys.exit(1)
if mode == 'no-result':
    sys.exit(0)
if mode == 'malformed':
    print('not JSON', flush=True)
    sys.exit(0)
send(type='result', is_error=mode == 'result-error', session_id='wrong-session' if mode == 'wrong-session' else session,
     subtype='success', result='done')
assert sys.stdin.read() == ''
