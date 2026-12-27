import json
import os
from pathlib import Path
import select
import sys
import time

root = Path(os.environ['FAKE_ACP_ROOT'])
record = Path(os.environ['FAKE_ACP_RECORD'])
mode = os.environ['FAKE_ACP_MODE']
turn = os.environ.get('FAKE_ACP_TURN', 'new')
config_mode = os.environ.get('FAKE_ACP_CONFIG', '')
session = 'fixture-session-雪'
config_state = None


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


def select_option(opt_id, category, current, choices, grouped=False):
    if grouped:
        options = [
            {'group': group, 'name': group.title(),
             'options': [{'value': value, 'name': value} for value in values]}
            for group, values in choices
        ]
    else:
        options = [{'value': value, 'name': value} for value in choices]
    return {
        'id': opt_id,
        'name': opt_id,
        'category': category,
        'type': 'select',
        'currentValue': current,
        'options': options,
    }


def initial_config_options():
    unrelated = [
        select_option('mode', 'mode', 'code', ['code', 'plan']),
        {'id': 'auto_approve', 'name': 'Auto', 'type': 'boolean', 'currentValue': False},
    ]
    if config_mode in ('grouped-reset', 'mismatch-model', 'effort-resets-model',
                       'malformed-set-response', 'set-eof', 'hold-set-config', 'error-set-config'):
        return unrelated + [
            select_option(
                'selected_model', 'model', 'gemini-4-flash',
                [('google', ['gemini-4-flash', 'gemini-4-neon']), ('private', ['private-model'])],
                grouped=True,
            ),
            select_option('thinking_level', 'thought_level', 'medium', ['low', 'medium', 'high']),
        ]
    if config_mode == 'already-matching':
        return unrelated + [
            select_option('selected_model', 'model', 'gemini-4-neon', ['gemini-4-flash', 'gemini-4-neon']),
            select_option(
                'thinking_level', 'thought_level', 'high',
                [('levels', ['low', 'medium', 'high'])],
                grouped=True,
            ),
        ]
    if config_mode == 'model-unlocks-effort':
        return unrelated + [
            select_option('selected_model', 'model', 'basic', ['basic', 'gemini-4-neon']),
        ]
    if config_mode == 'model-satisfies-effort':
        return unrelated + [
            select_option('selected_model', 'model', 'basic', ['basic', 'gemini-4-neon']),
            select_option('thinking_level', 'thought_level', 'low', ['low', 'medium', 'high']),
        ]
    if config_mode == 'model-removes-effort':
        return unrelated + [
            select_option('selected_model', 'model', 'basic', ['basic', 'no-effort-model']),
            select_option('thinking_level', 'thought_level', 'medium', ['low', 'medium', 'high']),
        ]
    if config_mode == 'no-thought-level':
        return unrelated + [
            select_option('selected_model', 'model', 'gemini-4-neon', ['gemini-4-neon']),
            {'id': 'thought_bool', 'name': 'Thought', 'category': 'thought_level', 'type': 'boolean', 'currentValue': True},
        ]
    if config_mode == 'unsupported-value':
        return [
            select_option('selected_model', 'model', 'private-only-model', ['private-only-model']),
        ]
    if config_mode == 'malformed-config':
        return 'private-malformed'
    return None


def apply_config_update(message):
    global config_state
    params = message['params']
    assert params['sessionId'] == session, params
    config_id = params['configId']
    value = params['value']
    if config_mode == 'hold-set-config':
        hang()
    if config_mode == 'set-eof':
        sys.exit(0)
    if config_mode == 'error-set-config':
        send(id=message['id'], error={'code': -32602, 'message': 'private config error text'})
        finish()
        sys.exit(0)
    if config_mode == 'malformed-set-response':
        send(id=message['id'], result={})
        finish()
        sys.exit(0)
    if config_mode == 'mismatch-model' and config_id == 'selected_model':
        for entry in config_state:
            if entry['id'] == 'selected_model':
                entry['currentValue'] = 'private-stuck-model'
        send(id=message['id'], result={'configOptions': config_state})
        return
    if config_mode == 'model-unlocks-effort' and config_id == 'selected_model' and value == 'gemini-4-neon':
        for entry in config_state:
            if entry['id'] == 'selected_model':
                entry['currentValue'] = value
        config_state.append(
            select_option('neon_thought', 'thought_level', 'medium', ['low', 'medium', 'high'])
        )
    elif config_mode == 'model-satisfies-effort' and config_id == 'selected_model' and value == 'gemini-4-neon':
        for entry in config_state:
            if entry['id'] == 'selected_model':
                entry['currentValue'] = value
            elif entry['id'] == 'thinking_level':
                entry['currentValue'] = 'high'
    elif config_mode == 'model-removes-effort' and config_id == 'selected_model' and value == 'no-effort-model':
        for entry in config_state:
            if entry['id'] == 'selected_model':
                entry['currentValue'] = value
        config_state = [
            select_option('thinking_level', 'thought_level', 'low', ['low'])
            if entry.get('id') == 'thinking_level' else entry
            for entry in config_state
        ]
    else:
        for entry in config_state:
            if entry['id'] == config_id:
                entry['currentValue'] = value
        if config_mode == 'effort-resets-model' and config_id == 'thinking_level':
            for entry in config_state:
                if entry['id'] == 'selected_model':
                    entry['currentValue'] = 'private-reverted-model'
    send(method='session/update', params={
        'sessionId': session,
        'update': {'sessionUpdate': 'config_option_update', 'configOptions': config_state},
    })
    text(session, 'agent_message_chunk', 'CONFIG UPDATE NOISE')
    send(id=message['id'], result={'configOptions': config_state})


def get_capabilities():
    overrides = {
        'cap:omitted': None,
        'cap:empty': {},
        'cap:load-only': {'loadSession': True, 'sessionCapabilities': {}},
        'cap:resume-null': {'sessionCapabilities': {'resume': None}},
        'cap:resume-false': {'sessionCapabilities': {'resume': False}},
        'cap:malformed': {'sessionCapabilities': {'resume': 'invalid'}},
    }
    return overrides.get(mode, {'sessionCapabilities': {'resume': {}}})


def resume_session():
    global config_state
    if mode.startswith('cap:'):
        finish()
        return False
    resume = expect('session/resume')
    assert resume['params'] == {'sessionId': session, 'cwd': os.getcwd(), 'mcpServers': []}
    saved = record.read_text()
    assert 'status = "running"' in saved and f'session_id = "{session}"' in saved, saved
    if mode == 'hold-resume':
        hang()
    if mode == 'resume-eof':
        return False
    if mode == 'resume-non-object':
        send(id=resume['id'], result=[])
        finish()
        return False
    if mode == 'resume-wrong-session':
        send(id=resume['id'], result={'sessionId': 'replacement-session'})
        finish()
        return False
    text(session, 'agent_message_chunk', 'HISTORY BEFORE PROMPT')
    if config_mode == 'missing-config':
        result = {}
    elif config_mode:
        config_state = initial_config_options()
        result = {'configOptions': config_state}
    else:
        result = {'configOptions': []}
    send(id=resume['id'], result=result)
    if mode == 'bind-failed':
        finish()
        return False
    return True


def create_session():
    global config_state
    new = expect('session/new')
    assert new['params'] == {'cwd': os.getcwd(), 'mcpServers': []}
    if mode == 'hold-new':
        hang()
    if mode == 'publication-failed':
        record.write_text(record.read_text().replace('\n+++\n', '\nsession_id = "existing"\n+++\n', 1))
    if mode == 'no-session':
        result = {}
    else:
        result = {'sessionId': session}
        if config_mode and config_mode != 'missing-config':
            config_state = initial_config_options()
            result['configOptions'] = config_state
    send(id=new['id'], result=result)
    if mode in ('publication-failed', 'bind-failed', 'no-session'):
        finish()
        return False
    return True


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
    init_result = {'protocolVersion': 2 if mode == 'bad-version' else 1, 'extra': 17}
    caps = get_capabilities()
    if caps is not None:
        init_result['agentCapabilities'] = caps
    send(id=initialize['id'], result=init_result)
    if mode == 'bad-version':
        finish()
        return
    establish_session = resume_session if turn == 'resume' else create_session
    if not establish_session():
        return
    if mode == 'blocked-prompt-write':
        if select.select([sys.stdin], [], [], 10)[0]:
            (root / 'prompt-pipe-readable').touch()
        hang()
    if config_mode:
        while True:
            message = receive()
            if message is None:
                (root / 'closed').touch()
                return
            assert message['jsonrpc'] == '2.0', message
            if message['method'] == 'session/set_config_option':
                apply_config_update(message)
                continue
            assert message['method'] == 'session/prompt', message
            prompt = message
            break
    else:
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
