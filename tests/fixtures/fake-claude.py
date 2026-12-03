#!/usr/bin/env python3
import json
import os
import sys
import time
from pathlib import Path


def send(**event):
    print(json.dumps(event), flush=True)


def wait_for(path):
    for _ in range(500):
        if Path(path).exists():
            return
        time.sleep(0.01)
    raise RuntimeError(f'test did not create {path}')


def lifecycle(state, command_uuid):
    send(type='command_lifecycle', state=state, command_uuid=command_uuid, session_id=session)


def read_steer():
    message = json.loads(sys.stdin.readline())
    assert message['type'] == 'user' and message['priority'] == 'now'
    assert message['session_id'] == session and message['message']['role'] == 'user'
    with Path('steering.jsonl').open('a') as out:
        print(json.dumps(message), file=out)
    return message['uuid']


def record_end_session(frame):
    assert frame['type'] == 'control_request' and frame['request_id']
    assert frame['request'] == {'subtype': 'end_session'}
    with Path('end_session.jsonl').open('a') as out:
        print(json.dumps(frame), file=out)


def end_session():
    # Record WAAP's end_session request, if any, then exit without acknowledging it.
    frames = [json.loads(line) for line in sys.stdin.read().splitlines()]
    assert len(frames) <= 1, frames
    for frame in frames:
        record_end_session(frame)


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
if mode.startswith('steer-'):
    lifecycle('started', first['uuid'])
    Path('active').touch()
    steer = read_steer()
    if mode == 'steer-eof':
        sys.exit(0)
    lifecycle('queued', 'unrelated')
    if mode == 'steer-replace':
        # Claude can finish the original turn before acknowledging the steering.
        send(type='result', is_error=False, session_id=session, user_message_uuid=first['uuid'], result='superseded')
        Path('waiting-for-ack').touch()
        wait_for('acknowledge-steer')
    lifecycle('queued', steer)
    if mode == 'steer-missing-result-id':
        send(type='result', is_error=False, session_id=session, result='uncorrelated')
    elif mode == 'steer-wrong-result-session':
        send(type='result', is_error=False, session_id='wrong-session', user_message_uuid=steer, result='wrong session')
    elif mode == 'steer-fold':
        send(type='result', is_error=False, session_id=session, user_message_uuids=[first['uuid'], steer], result='steered')
    elif mode == 'steer-replace':
        lifecycle('started', steer)
        next_steer = read_steer()
        lifecycle('queued', next_steer)
        send(type='result', is_error=False, session_id=session, user_message_uuid=steer, result='superseded')
        lifecycle('started', next_steer)
        send(type='result', is_error=False, session_id=session, user_message_uuid=next_steer, result='steered')
    else:
        assert mode == 'steer-stop'
        cmd = json.loads(sys.stdin.readline())
        assert cmd['type'] == 'control_request'
        assert cmd['request'] == {'subtype': 'interrupt', 'cancel_queued': True}
        lifecycle('cancelled', steer)
        send(type='control_response', response={'request_id': cmd['request_id'], 'subtype': 'success'})
        assert sys.stdin.read() == ''
        sys.exit(1)
    end_session()
    sys.exit(0)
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
        wait_for('release')
    else:
        send(type='control_response', response={'request_id': cmd['request_id'], 'subtype': 'success'})
        send(type='result', is_error=True, session_id=session, subtype='error_during_execution')
        assert sys.stdin.read() == ''
        sys.exit(1)
if mode in ('success-exit1', 'monitor-exit1', 'monitor-exit1-unacknowledged'):
    lifecycle('queued', first['uuid'])
    lifecycle('started', first['uuid'])
    send(type='result', is_error=False, session_id=session, subtype='success',
         user_message_uuid=first['uuid'], result='done')
    lifecycle('completed', first['uuid'])
    if mode == 'success-exit1':
        end_session()
    else:
        # Mirrors Claude with an active background monitor: end_session aborts
        # the idle notification turn, which reports an uncorrelated error.
        request = json.loads(sys.stdin.readline())
        record_end_session(request)
        if mode == 'monitor-exit1':
            send(type='control_response', response={'request_id': request['request_id'], 'subtype': 'success'})
        send(type='system', subtype='init', session_id=session)
        send(type='result', is_error=True, session_id=session, subtype='error_during_execution')
        assert sys.stdin.read() == ''
    sys.exit(1)
if mode == 'stale-notification':
    # A stopped background task's notification gets its own result before the prompt starts.
    lifecycle('queued', first['uuid'])
    send(type='result', is_error=False, session_id=session, subtype='success', result='')
    lifecycle('started', first['uuid'])
    send(type='result', is_error=False, session_id=session, subtype='success',
         user_message_uuid=first['uuid'], result='done')
    end_session()
    sys.exit(0)
if mode == 'no-result':
    sys.exit(0)
if mode == 'malformed':
    print('not JSON', flush=True)
    sys.exit(0)
if mode == 'linger':
    # Succeed, then ignore stdin EOF until WAAP terminates the process.
    Path('linger.pid').write_text(str(os.getpid()))
    send(type='result', is_error=False, session_id=session, subtype='success', result='done')
    time.sleep(3600)
if mode == 'closed-input':
    # Close input before the result so WAAP's end_session write finds no reader.
    os.close(0)
    send(type='result', is_error=False, session_id=session, subtype='success', result='done')
    time.sleep(0.2)
    os._exit(0)
send(type='result', is_error=mode == 'result-error', session_id='wrong-session' if mode == 'wrong-session' else session,
     subtype='success', result='done')
end_session()
