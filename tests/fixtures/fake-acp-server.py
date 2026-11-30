import json
import os
from pathlib import Path
import select
import sys
import time

root = Path(os.environ['FAKE_ACP_ROOT'])
record = Path(os.environ['FAKE_ACP_RECORD'])
mode = os.environ['FAKE_ACP_MODE']
session = 'fixture-session-雪'


def log(name, value):
    with (root / name).open('a') as out:
        print(json.dumps(value), file=out)


def receive():
    line = sys.stdin.readline()
    if not line:
        return None
    message = json.loads(line)
    log('received', message)
    return message


def send(**message):
    print(json.dumps(dict(jsonrpc='2.0', **message)), flush=True)


def expect(method):
    message = receive()
    assert message['jsonrpc'] == '2.0' and message['method'] == method, message
    if mode == f'error:{method}':
        send(id=message['id'], error={'code': -32001, 'message': 'private RPC error text'})
        finish()
        sys.exit(0)
    return message


def finish():
    assert receive() is None, 'unexpected additional ACP request'
    (root / 'closed').touch()


def hang():
    time.sleep(60)  # Ignore stdin EOF; WAAP must forcibly reap this child.


def update(target, kind, content):
    send(method='session/update', params={
        'sessionId': target, 'update': {'sessionUpdate': kind, 'content': content},
    })


def text(target, kind, chunk):
    update(target, kind, {'type': 'text', 'text': chunk})


def main():
    log('launches', {'pid': os.getpid(), 'cwd': os.getcwd(), 'args': sys.argv[1:],
                    'inherited': os.environ.get('FAKE_ACP_INHERITED')})
    print('fixture stderr marker', file=sys.stderr, flush=True)
    initialize = expect('initialize')
    assert initialize['params'] == {'protocolVersion': 1, 'clientCapabilities': {}}
    if mode == 'hold-initialize':
        hang()
    if mode == 'malformed':
        print('private non-JSON stdout', flush=True)
        finish()
        return
    send(id=initialize['id'], result={'protocolVersion': 2 if mode == 'bad-version' else 1,
                                    'agentCapabilities': {}, 'extra': 17})
    if mode == 'bad-version':
        finish()
        return
    new = expect('session/new')
    assert new['params'] == {'cwd': os.getcwd(), 'mcpServers': []}
    if mode == 'hold-new':
        hang()
    if mode == 'publication-failed':
        record.write_text(record.read_text().replace('\n+++\n', '\nsession_id = "existing"\n+++\n', 1))
    send(id=new['id'], result={} if mode == 'no-session' else {'sessionId': session})
    if mode in ('publication-failed', 'bind-failed', 'no-session'):
        finish()
        return
    if mode == 'blocked-prompt-write':
        if select.select([sys.stdin], [], [], 10)[0]:
            (root / 'prompt-pipe-readable').touch()
        hang()
    prompt = expect('session/prompt')
    assert prompt['params']['sessionId'] == session
    saved = record.read_text()
    assert 'status = "running"' in saved and f'session_id = "{session}"' in saved, saved
    if mode == 'early-eof':
        text(session, 'agent_message_chunk', 'text without settlement')
        return
    for request_id in [prompt['id'], 'permission-2']:
        send(id=request_id, method='session/request_permission', params={
            'sessionId': session, 'toolCall': {'toolCallId': 'tool'},
            'options': [{'optionId': 'allow', 'name': 'Allow', 'kind': 'allow_once'}],
        })
        assert receive() == {'jsonrpc': '2.0', 'id': request_id,
                             'result': {'outcome': {'outcome': 'cancelled'}}}
    send(id='unsupported', method='fs/read_text_file', params={'sessionId': session, 'path': '/unused'})
    unsupported = receive()
    assert unsupported['jsonrpc'] == '2.0' and unsupported['id'] == 'unsupported'
    assert unsupported['error']['code'] == -32601 and 'result' not in unsupported
    send(method='_fixture/notice', params={'irrelevant': True})
    text('wrong-session', 'agent_message_chunk', 'WRONG SESSION')
    text(session, 'agent_thought_chunk', 'THOUGHT')
    text(session, 'user_message_chunk', 'USER CHUNK')
    update(session, 'agent_message_chunk', {'type': 'image', 'data': 'AA==', 'mimeType': 'image/png'})
    text(session, 'agent_message_chunk', ' §first  ')
    text(session, 'agent_message_chunk', 'second雪 ')
    if mode == 'hold-prompt':
        hang()
    if mode in ('completed', 'cancelled'):
        deadline = time.monotonic() + 15
        while not (root / 'release').exists():
            assert time.monotonic() < deadline, 'test failed to release final response'
            time.sleep(0.01)
    send(id=prompt['id'], result={'stopReason': 'cancelled' if mode == 'cancelled' else 'end_turn'})
    if mode == 'cancelled':
        hang()
    finish()


if __name__ == '__main__':
    main()
