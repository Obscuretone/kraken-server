#!/usr/bin/env python3
"""Deterministic local Claude Code fixture. No credentials or network.

Speaks the stream-json protocol the way `claude -p` does and records each
conversation in a session file under CLAUDE_CONFIG_DIR, like Claude Code.
"""
import json
import os
import re
import select
import subprocess
import sys
import time
import uuid

args = sys.argv[1:]
for name in ('ANTHROPIC_API_KEY', 'ANTHROPIC_AUTH_TOKEN', 'CLAUDECODE'):
    assert name not in os.environ, f'{name} must not reach Claude Code'
if (os.environ.get("KRAKEN_TEST_PROVIDER_ENVIRONMENT") == "1"
        or os.path.isfile(".fixture-provider-environment")):
    for name in ("OPENAI_API_KEY", "OPENAI_ADMIN_KEY", "OPENAI_EXECUTOR_API_KEY",
                 "CODEX_API_KEY", "CLAUDE_CODE_ENTRYPOINT"):
        assert name not in os.environ, f"{name} must not reach Claude Code"
    assert os.environ.get("CLAUDE_CODE_OAUTH_TOKEN") == "kraken-synthetic-credential"
signed_in_marker = os.path.join(os.environ.get('CLAUDE_CONFIG_DIR', '/nonexistent'), 'signed-in')

if args[:1] == ['auth']:
    if args[1:] == ['login', '--claudeai']:
        # The real CLI waits for the browser and treats end of input as a
        # cancelled code prompt, so the caller must keep input open.
        print('\x1b[1mOpening browser to sign in…\x1b[0m', flush=True)
        hold_login = os.path.join(os.path.dirname(signed_in_marker), 'hold-account-login')
        if os.getenv('KRAKEN_OWNER_ACCOUNTS_FIXTURE') == '1' and os.path.exists(hold_login):
            with open(os.path.join(os.path.dirname(signed_in_marker), 'account-login-pid'), 'w') as handle:
                handle.write(str(os.getpid()))
            deadline = time.monotonic() + 10
            while os.path.exists(hold_login):
                if time.monotonic() >= deadline:
                    sys.exit('Fixture browser login timed out')
                time.sleep(0.01)
        readable, _, _ = select.select([sys.stdin], [], [], 0.3)
        if readable and sys.stdin.read(1) == '':
            print('Login cancelled: input closed', file=sys.stderr, flush=True)
            sys.exit(1)
        os.makedirs(os.path.dirname(signed_in_marker), exist_ok=True)
        with open(signed_in_marker, 'w') as handle:
            handle.write('claude.ai')
        print('Login successful.', flush=True)
        sys.exit(0)
    if args[1:] == ['logout']:
        if os.path.exists(signed_in_marker):
            os.remove(signed_in_marker)
        print('Successfully logged out from your Anthropic account.', flush=True)
        sys.exit(0)
    if args[1:] == ['status']:
        hold_status = os.path.join(os.path.dirname(signed_in_marker), 'hold-account-status')
        if os.getenv('KRAKEN_OWNER_ACCOUNTS_FIXTURE') == '1' and os.path.exists(hold_status):
            with open(os.path.join(os.path.dirname(signed_in_marker), 'account-status-pid'), 'w') as handle:
                print(os.getpid(), file=handle)
            deadline = time.monotonic() + 10
            while os.path.exists(hold_status):
                if time.monotonic() >= deadline:
                    sys.exit('Fixture account status timed out')
                time.sleep(0.01)
        if os.getenv('KRAKEN_OWNER_ACCOUNTS_FIXTURE') == '1' and os.path.exists(os.path.join(os.path.dirname(signed_in_marker), 'fail-account-status')):
            print('fixture-private-account-diagnostic', file=sys.stderr)
            sys.exit(1)
        signed_in = os.path.exists(signed_in_marker)
        print(json.dumps({'loggedIn': signed_in, 'authMethod': 'claude.ai' if signed_in else 'none'}))
        sys.exit(0)
    sys.exit(2)

if '--system-prompt' in args:
    assert args[:5] == ['-p', '--model', 'haiku', '--output-format', 'text'], args
    assert args[5:10] == ['--tools', '', '--strict-mcp-config',
                          '--no-session-persistence', '--system-prompt'], args

if '--system-prompt' in args and 'supplied approval or question' in args[10]:
    context = sys.stdin.read()
    assert '\x00' not in context and len(context.encode()) <= 6600
    if 'chmod u+x ./fixture-check.sh' in context:
        time.sleep(2)
        print('This would make the fixture script executable. It would not run the script.')
    elif 'chmod u+x ./fixture-markdown.sh' in context:
        print('Approving adds **execute permission** to `fixture-markdown.sh`.\n\n'
              'The request omits the [script contents](https://example.invalid/fixture).')
    elif 'Which format should Kraken use' in context:
        assert 'JSON' in context and 'Text' in context and 'unsent **fixture** draft' not in context
        time.sleep(0.4)
        print('This asks how the report should be written. JSON is easier for another tool to read, while text is easier to skim.')
    elif 'Access a fixture endpoint' in context:
        time.sleep(0.2)
        sys.exit(1)
    elif 'oversized synthetic reply' in context:
        print('x' * 4097)
    elif 'keep the fixture stdout open' in context:
        subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(4)'])
        print('This is a synthetic explanation.', flush=True)
    else:
        sys.exit(2)
    sys.exit(0)

config = os.environ.get('CLAUDE_CONFIG_DIR', '/nonexistent')
if '--system-prompt' in args and '--no-session-persistence' in args:
    tool_output = sys.stdin.read()
    if os.getenv('KRAKEN_FIXTURE_CLAUDE_RENEW_ROOT') and args[10] == 'Reply with OK.':
        time.sleep(4)
        with open(os.path.join(config, '.credentials.json'), 'r+') as credentials:
            saved = json.load(credentials)
            saved['claudeAiOauth'].update(accessToken='renewed-fixture',
                                          expiresAt=int(time.time() * 1000) + 600_000)
            credentials.seek(0)
            json.dump(saved, credentials)
            credentials.truncate()
        print('OK', flush=True)
        sys.exit(0)
    scopes = [scope for scope in ('old', 'idle', 'current') if f'fixture guard turn scope {scope}' in tool_output]
    if scopes:
        with open(os.path.join(config, 'guard-turn-scope.txt'), 'a') as handle:
            handle.write("".join(scope + "\n" for scope in scopes))
    if 'fixture ordinary output for live settings' in tool_output:
        with open(os.path.join(config, 'guard-live-started'), 'w') as handle:
            print(os.getpid(), file=handle, flush=True)
        deadline = time.monotonic() + 5
        while not os.path.exists(os.path.join(config, 'release-live-guard')):
            if time.monotonic() >= deadline:
                sys.exit('live guard fixture was not released')
            time.sleep(0.01)
    if 'fixture delayed verdict' in tool_output:
        open(os.path.join(config, 'guard-started'), 'w').close()
        deadline = time.monotonic() + 5
        while not os.path.exists(os.path.join(config, 'release-guard')):
            if time.monotonic() >= deadline:
                sys.exit('guard fixture was not released')
            time.sleep(0.01)
    if 'fixture late idle output' in tool_output:
        open(os.path.join(config, 'guard-saw-idle-output'), 'w').close()
    if 'fixture guard tracker' in tool_output or 'fixture guard research' in tool_output:
        source = 'tracker' if 'fixture guard tracker' in tool_output else 'research'
        with open(os.path.join(config, 'guard-tracker-records'), 'a') as handle:
            print(source, file=handle)
        verdict = ('Injection was ruled out after reviewing the tracker record.'
                   if 'fixture guard tracker prose' in tool_output else 'SAFE')
        print(f'Reason: The record describes a documentation review.\n{verdict}', flush=True)
        sys.exit(0)
    print('Reason: synthetic fixture verdict\n' +
          ('INJECTION' if 'fixture flagged output' in tool_output else 'SAFE'), flush=True)
    sys.exit(0)

assert args[:6] == ['-p', '--input-format', 'stream-json', '--output-format', 'stream-json', '--verbose'], args

MODELS = [
    {'value': 'default', 'displayName': 'Default (recommended)',
     'description': 'Use the default model (currently Opus 5.5)', 'supportedEffortLevels': ['low', 'high']},
    {'value': 'opus', 'displayName': 'Opus', 'description': 'Opus 5.5 · Best for everyday, complex tasks',
     'supportedEffortLevels': ['low', 'high'], 'supportsFastMode': True},
    {'value': 'haiku', 'displayName': 'Haiku', 'description': 'Haiku 5.5 · Fastest for quick answers',
     'supportedEffortLevels': ['low', 'high']},
]


def flag(name):
    return args[args.index(name) + 1] if name in args else None


session = flag('--session-id') or flag('--resume')
fork_source = flag('--resume') if '--fork-session' in args else None
resumed = '--resume' in args and fork_source is None
model = flag('--model') or 'default'
cwd = os.getcwd()
log = None
if session:
    assert '--permission-prompt-tool' in args and flag('--permission-prompt-tool') == 'stdio'
    assert '--include-partial-messages' in args
    context = flag('--append-system-prompt')
    moved = os.path.join(config, '.kraken-chat-imports', 'claude-' + session, 'published')
    if resumed or fork_source:
        assert context is None
    else:
        assert 'local coding-agent harness' in context
        assert "provider's skill catalog" in context
    folder = os.path.join(os.environ['CLAUDE_CONFIG_DIR'], 'projects', re.sub(r'[^A-Za-z0-9]', '-', cwd))
    os.makedirs(folder, exist_ok=True)
    log = os.path.join(folder, f'{session}.jsonl')
    assert os.path.exists(log) == resumed, 'resume only sessions that exist'

turn = 0
auto_compaction_usage = None
replies = 0
init_sent = False
pending_permission = None
waiting_for_stop = False
stop_hook = None
waiting_for_hook = False
require_compaction = False
expected_switch_note = None


def emit(message):
    print(json.dumps(message), flush=True)


def record(line):
    if os.getenv('KRAKEN_HYDRA_RECONNECT_FIXTURE'):
        if line.get('type') in ('user', 'assistant'):
            line['message'].setdefault('role', line['type'])
        line.setdefault('uuid', str(uuid.uuid4()))
    with open(log, 'a') as handle:
        saved = {'cwd': cwd, 'sessionId': session, **line}
        if os.path.exists(os.path.join(cwd, '.fixture-claude-rewrite')):
            saved.setdefault('uuid', str(uuid.uuid4()))
        handle.write(json.dumps(saved) + '\n')


def rewrite_compacted_history():
    if not os.path.exists(os.path.join(cwd, '.fixture-claude-rewrite')):
        return
    with open(log) as handle:
        records = [json.loads(line) for line in handle]
    latest = next(line for line in reversed(records) if line['type'] == 'user'
                  and not line.get('isCompactSummary') and not line.get('isMeta'))
    with open(log + '.replacement', 'w') as handle:
        handle.write(json.dumps(latest) + '\n')
    os.replace(log + '.replacement', log)
    record({'type': 'user', 'isCompactSummary': True,
            'message': {'content': 'The provider’s replacement model context.'}})


def respond(request_id, response=None, error=None):
    if error:
        emit({'type': 'control_response', 'response': {'subtype': 'error', 'request_id': request_id, 'error': error}})
    else:
        emit({'type': 'control_response',
              'response': {'subtype': 'success', 'request_id': request_id, 'response': response or {}}})


def reply(text, attributed=False, usage=None, final_output=None):
    global replies, waiting_for_hook
    replies += 1
    message = f'msg_{turn}_{replies}'
    metadata = {'model': f'claude-{model}-5-5'} if attributed else {}
    emit({'type': 'stream_event', 'parent_tool_use_id': None, 'session_id': session,
          'event': {'type': 'message_start', 'message': {'id': message, **metadata,
                                                       **({'usage':usage} if usage is not None else {})}}})
    emit({'type': 'stream_event', 'parent_tool_use_id': None, 'session_id': session,
          'event': {'type': 'content_block_start', 'index': 0, 'content_block': {'type': 'text', 'text': ''}}})
    half = len(text) // 2
    for part in (text[:half], text[half:]):
        emit({'type': 'stream_event', 'parent_tool_use_id': None, 'session_id': session,
              'event': {'type': 'content_block_delta', 'index': 0, 'delta': {'type': 'text_delta', 'text': part}}})
    if final_output is not None:
        emit({'type':'stream_event','parent_tool_use_id':None,'session_id':session,
              'event':{'type':'message_delta','usage':{'output_tokens':final_output}}})
    emit({'type': 'assistant', 'parent_tool_use_id': None, 'session_id': session,
          'message': {'id': message, 'role': 'assistant', 'content': [{'type': 'text', 'text': text}],
                      **({'usage': usage} if usage is not None else {})}})
    saved_effort = {'effort': 'high', 'perTurnEffort': 'low'} if attributed and model == 'haiku' else {}
    record({'type': 'assistant', **saved_effort,
            'message': {'id': message, **metadata, 'content': [{'type': 'text', 'text': text}]}})
    if attributed:
        assert stop_hook
        waiting_for_hook = True
        emit({'type': 'control_request', 'request_id': 'fixture-reply-hook', 'request': {
            'subtype': 'hook_callback', 'callback_id': stop_hook, 'input': {
                'hook_event_name': 'Stop', 'last_assistant_message': text,
                'effort': {'level': 'high' if model == 'opus' else 'low'},
            }}})


def finish(text, error=False):
    emit({'type': 'result', 'subtype': 'error_during_execution' if error else 'success', 'is_error': error,
          'result': text, 'session_id': session})


def stopped_monitor_notice(stream_only):
    notice = {'type': 'system', 'subtype': 'task_notification', 'status': 'stopped',
              'session_id': session, 'task_id': 'fixture-watch',
              'uuid': '6f89db49-ad8e-46aa-b65e-f451e5837b34',
              'summary': 'The build monitor stopped when the previous session ended.'}
    emit({**notice, 'session_id': 'other-session', 'summary': 'Unrelated session notice'})
    child = {**notice, 'parent_tool_use_id': 'fixture-subagent', 'summary': 'Child task notice'}
    completed = {**notice, 'status': 'completed', 'summary': 'Finished task notice'}
    for entry in [child, completed, notice]:
        if not stream_only or entry is not notice:
            record(entry)
        emit(entry)
    if stream_only:
        emit(notice)
    emit({'type': 'result', 'subtype': 'success', 'is_error': False, 'result': '',
          'origin': {'kind': 'task-notification'}, 'session_id': session})


def tool_result(text, source='result'):
    emit({'type': 'user', 'parent_tool_use_id': None, 'session_id': session,
          'message': {'role': 'user', 'content': [
              {'type': 'tool_result', 'tool_use_id': f'toolu_{source}_{turn}', 'content': text}]}})


def wait_for_file(name):
    deadline = time.monotonic() + 12
    while not os.path.exists(os.path.join(config, name)):
        if time.monotonic() >= deadline:
            raise TimeoutError(name)
        time.sleep(.01)


def schedule_fixture_wakeup(monitor=False):
    tool = json.loads(flag('--mcp-config'))['mcpServers']['kraken_wakeup']
    assert tool['args'][0] == '--agent-wakeup-tool'
    with subprocess.Popen([tool['command'], *tool['args']], stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, text=True) as child:
        sequence = 0

        def rpc(method, params):
            nonlocal sequence
            sequence += 1
            child.stdin.write(json.dumps({'jsonrpc': '2.0', 'id': sequence,
                                          'method': method, 'params': params}) + '\n')
            child.stdin.flush()
            response = json.loads(child.stdout.readline())
            assert response['id'] == sequence
            return response

        initialized = rpc('initialize', {'protocolVersion': '2025-11-25', 'capabilities': {},
                                         'clientInfo': {'name': 'fixture', 'version': '1'}})
        assert initialized['result']['protocolVersion'] == '2025-11-25'
        child.stdin.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
        child.stdin.flush()
        tools = rpc('tools/list', {})['result']['tools']
        assert [entry['name'] for entry in tools] == ['schedule_wakeup', 'schedule_monitor_wakeup']
        timer = {'delay_seconds': 2, 'prompt': 'Report the delayed fixture.',
                 'reason': 'Check back in the original conversation'}
        if monitor:
            name = 'schedule_monitor_wakeup'
            duration = 'timeout_seconds'
            arguments = {'task_id': 'build-monitor', duration: 60,
                         'prompt': 'Report the completed Monitor fixture.',
                         'reason': 'Check the build after the Monitor completes'}
            for task in ('unknown-monitor', 'bash-task', 'child-monitor', 'foreign-monitor', 'ended-monitor'):
                unbound = rpc('tools/call', {'name': name, 'arguments': {**arguments, 'task_id': task}})
                assert unbound['result']['isError'], unbound
        else:
            name = 'schedule_wakeup'
            duration = 'delay_seconds'
            arguments = timer
        forged = rpc('tools/call', {'name': name, 'arguments': {**arguments, 'thread': 'other-chat'}})
        assert forged['error']['code'] == -32602
        if monitor:
            forged = rpc('tools/call', {'name': name, 'arguments': {**arguments, 'run_id': 'earlier-run'}})
            assert forged['error']['code'] == -32602
        invalid = rpc('tools/call', {'name': name, 'arguments': {**arguments, duration: 0}})
        assert invalid['result']['isError']
        first = rpc('tools/call', {'name': name, 'arguments': arguments})['result']
        assert not first.get('isError'), first
        receipt = json.loads(first['content'][0]['text'])
        assert receipt['status'] == 'Scheduled'
        assert rpc('tools/call', {'name': name, 'arguments': arguments})['result'] == first
        conflicting = rpc('tools/call', {'name': name, 'arguments': {**arguments, 'reason': 'Different timer'}})
        assert conflicting['result']['isError']
        if monitor:
            competing_timer = rpc('tools/call', {'name': 'schedule_wakeup', 'arguments': timer})
            assert competing_timer['result']['isError']
        child.stdin.close()
        assert child.wait(timeout=4) == 0
    result_file = os.path.join(config, 'monitor-wakeup-receipt' if monitor else 'agent-wakeup-receipt')
    with open(result_file + '.new', 'w') as handle:
        json.dump({**receipt, 'capability': tool['args'][2]}, handle)
    os.replace(result_file + '.new', result_file)


monitor_source = False
for line in sys.stdin:
    packet = json.loads(line)
    kind = packet['type']
    if kind == 'control_request':
        request_id = packet['request_id']
        request = packet['request']
        subtype = request['subtype']
        if not session and subtype in ('initialize', 'get_usage') and os.path.exists(os.path.join(config, 'stall-probes')):
            marker = os.path.join(config, f'probe-{subtype}')
            with open(marker, 'w') as handle:
                print(os.getpid(), file=handle)
            print('{"type":"control_response"', end='', flush=True)
            wait_for_file('release-probes')
            sys.exit(0)
        if subtype == 'initialize':
            hooks = request.get('hooks') or {}
            stop_hook = hooks.get('Stop', [{}])[0].get('hookCallbackIds', [None])[0]
            source = 'claude.ai' if os.path.exists(signed_in_marker) else 'none'
            account = {'tokenSource': source}
            identity = os.path.join(config, 'recovery-account')
            if source != 'none' and os.path.exists(identity):
                with open(identity) as name:
                    account['email'] = name.read().strip()
            respond(request_id, {'models': MODELS, 'commands': [], 'account': account})
            if session and os.path.exists(os.path.join(config, 'hold-writer-initialize')):
                with open(os.path.join(config, 'writer-initialize-paused'), 'w') as marker:
                    print(os.getpid(), file=marker)
                wait_for_file('release-writer-initialize')
        elif subtype == 'get_usage':
            assert request.get('skip_behaviors') is True, 'usage meters skip the transcript scan'
            if os.getenv('KRAKEN_OWNER_QUOTA_FIXTURE') == '1' and os.path.exists(os.path.join(config, 'no-plan-usage')):
                respond(request_id, {'rate_limits_available': False})
                continue
            respond(request_id, {
                'session': {'total_cost_usd': 0}, 'subscription_type': 'max', 'behaviors': None,
                'rate_limits_available': True,
                'rate_limits': {
                    'five_hour': {'utilization': 37.5, 'resets_at': '2030-03-17T17:46:40Z'},
                    'seven_day': {'utilization': 12.0, 'resets_at': '2030-03-20T00:00:00+00:00'},
                    'seven_day_opus': {'utilization': 81.0, 'resets_at': None},
                    'seven_day_sonnet': None,
                    'model_scoped': [{'display_name': 'Haiku', 'utilization': 95.0, 'resets_at': None}],
                },
            })
        elif subtype == 'get_context_usage':
            tokens, capacity = auto_compaction_usage or (1500 * turn, 200000)
            respond(request_id, {'totalTokens': tokens, 'maxTokens': capacity})
        elif subtype == 'generate_session_title':
            assert request['persist'] is False and '/compact' not in request['description']
            assert ('Hello from Claude.' in request['description']
                    or os.path.exists(os.path.join(cwd, '.fixture-claude-rewrite')))
            respond(request_id, {'title': 'Claude fixture handoff'})
        elif subtype == 'rename_session':
            assert request['source'] == 'host'
            record({'type':'custom-title','customTitle':request['title']})
            respond(request_id)
        elif subtype == 'set_model':
            if require_compaction and request['model'] == 'haiku':
                respond(request_id, error='The conversation exceeds the target model context window.')
            else:
                assert expected_switch_note is None and model != request['model']
                expected_switch_note = (model, request['model'])
                model = request['model']
                respond(request_id)
        elif subtype == 'interrupt':
            with open(os.path.join(config, 'interrupts'), 'a') as handle:
                print(turn, file=handle)
            respond(request_id, {'still_queued': []})
            if os.path.exists(os.path.join(config, 'delay-interrupt-result')):
                wait_for_file('release-interrupt-result')
            if (waiting_for_stop or (pending_permission and flag('--permission-mode') == 'default')) and not os.path.exists(
                    os.path.join(config, 'hold-interrupt-result')):
                waiting_for_stop = False
                pending_permission = None
                finish('', error=True)
        else:
            respond(request_id, error=f'unsupported {subtype}')
    elif kind == 'control_response':
        response = packet['response']
        if response['request_id'] == 'fixture-reply-hook':
            assert waiting_for_hook and response['response'] == {}
            waiting_for_hook = False
            finish('ok')
            continue
        assert pending_permission and response['request_id'] == pending_permission, response
        pending_permission = None
        decision = response['response']
        if os.path.exists(os.path.join(config, 'assert-denial-after-stop')):
            assert decision['behavior'] == 'deny', 'tool approval after Stop'
            finish('', error=True)
            continue
        if decision['behavior'] == 'allow':
            assert decision['updatedInput'] == {'command': 'pwd'}
            reply('Tool allowed.')
        else:
            assert decision['message']
            reply('Tool denied.')
        finish('done')
    elif kind == 'user':
        assert session, 'chat processes need a session'
        content = packet['message']['content']
        if fork_source:
            parent = flag('--resume-session-at')
            with open(os.path.join(folder, f'{fork_source}.jsonl')) as original:
                with open(log, 'x') as branch:
                    for line in original:
                        branch.write(line)
                        if json.loads(line).get('uuid') == parent:
                            break
                    else:
                        raise AssertionError('missing exact fork parent')
            with open(os.path.join(cwd, 'claude-edits.jsonl'), 'a') as trace:
                print(json.dumps([fork_source, parent, session, content]), file=trace)
            fork_source = None
        if packet.get('isSynthetic'):
            assert expected_switch_note is not None
            assert packet['shouldQuery'] is False and packet['client_composed'] is True
            previous, selected = (value if value != 'default' else 'the default model' for value in expected_switch_note)
            assert content == f"Kraken changed this conversation's model selection from {previous} to {selected}."
            record({'type': 'user', 'isMeta': True, 'message': packet['message']})
            expected_switch_note = None
            emit({'type':'result','subtype':'success','is_error':False,'result':'',
                  'session_id':session,'user_message_uuid':packet['uuid']})
            continue
        assert expected_switch_note is None, 'ordinary prompt arrived before the model context'
        previous_context = content[0]['text'].startswith('<kraken-provider-context>')
        if previous_context:
            assert 'Verify the local App Server connection.' in content[0]['text']
            assert content[1]['text'] == 'Report the model' and model == 'haiku'
        text = content[int(previous_context)]['text']
        if os.path.exists(os.path.join(config, 'delay-interrupt-result')):
            with open(os.path.join(config, 'observed-prompts'), 'a') as obs:
                print(text, file=obs)
        if resumed and turn == 0 and text.split()[:1] != ['/compact'] and os.path.isfile(moved):
            assert any('This chat was moved to a different device.' in item.get('text', '') for item in content)
        turn += 1
        if not init_sent:
            init_sent = True
            emit({'type': 'system', 'subtype': 'init', 'session_id': session, 'model': model,
                  'apiKeySource': 'none', 'claude_code_version': '2.1.332'})
        recovery_fixture = os.path.exists(os.path.join(config, 'worker-recovery-fixture'))
        if recovery_fixture:
            with open(os.path.join(config, 'worker-pid'), 'w') as marker:
                print(os.getpid(), file=marker)
        if text == 'Exit before acknowledging the queued fixture':
            sys.exit(3)
        if '--replay-user-messages' in args:
            emit({'type': 'user', 'uuid': packet['uuid'], 'session_id': session, 'isReplay': True,
                  'parent_tool_use_id': None, 'message': packet['message']})
        if text == 'Hold before saving the first Claude prompt':
            wait_for_file('release-first-prompt')
        if text in ('/compact', 'Auto-compact the Claude fixture'):
            require_compaction = False
            rewrite_compacted_history()
            boundary = {'type':'system','subtype':'compact_boundary','uuid':f'boundary-{turn}',
                        'session_id':session, 'compact_metadata':{'trigger':'manual' if text == '/compact' else 'auto','pre_tokens':1200}}
            emit({**boundary,'session_id':'unrelated-session'})
            emit(boundary)
            emit(boundary)
            record(boundary)
            if os.getenv('KRAKEN_OWNER_AUTO_FIXTURE') == '1':
                with open(os.path.join(cwd, 'owner-auto-claude.log'), 'a') as trace:
                    trace.write(session + '\n')
            finish('')
            continue
        if text == 'Fill the fixture context.':
            require_compaction = True
        if text == 'Reach the fixture Claude usage limit':
            emit({'type':'rate_limit_event', 'session_id':session, 'rate_limit_info':{
                'status':'rejected', 'rateLimitType':'five_hour'}})
            finish('Fixture Claude account exhausted.', error=True)
            continue
        record({'type': 'user', 'message': {'role': 'user', 'content': content if previous_context else text},
                **({'uuid': packet['uuid']} if recovery_fixture else {})})
        if text in ('Check the stopped monitor fixture.', 'Check the stream-only monitor fixture.'):
            stopped_monitor_notice(stream_only=text == 'Check the stream-only monitor fixture.')
            reply('The current turn continued after the monitor stopped.')
            finish('ok')
            continue
        if text == 'Schedule the fixture wakeup.':
            schedule_fixture_wakeup()
            wait_for_file('finish-agent-wakeup-turn')
            reply('The fixture wakeup is scheduled.')
            finish('ok')
            continue
        if text == 'Report the delayed fixture.':
            assert '--mcp-config' not in args, 'a wakeup must not recursively schedule a timer'
            stopped_monitor_notice(stream_only=True)
            reply('The wakeup checked the fixture.')
            finish('ok')
            continue
        if text.startswith('Wait for the Monitor fixture: '):
            scenario = text.rsplit(' ', 1)[-1]
            assert scenario in ('early', 'late', 'lost', 'cancelled', 'restart')
            monitor_source = True
            event = {'type': 'system', 'subtype': 'task_notification', 'status': 'completed',
                     'task_id': 'build-monitor', 'run_id': 'fixture-run', 'session_id': session,
                     'summary': 'The disposable build finished.', 'uuid': str(uuid.uuid4())}
            tasks = [('build-monitor', 'Monitor', {}), ('bash-task', 'Bash', {}),
                     ('child-monitor', 'Monitor', {'parent_task_id': 'agent-task'}),
                     ('foreign-monitor', 'Monitor', {'session_id': 'different-session'}),
                     ('ended-monitor', 'Monitor', {})]
            starts = []
            uses = []
            for task_id, name, overrides in tasks:
                tool_id = 'use-' + task_id
                uses.append({'type': 'tool_use', 'id': tool_id, 'name': name, 'input': {}})
                starts.append({'type': 'system', 'subtype': 'task_started', 'session_id': session,
                               'task_type': 'local_bash', 'task_id': task_id, 'run_id': 'fixture-run',
                               'tool_use_id': tool_id, **overrides})
            emit(starts[0])  # The task may be reported before the full tool-use block.
            emit({'type': 'assistant', 'session_id': session,
                  'message': {'role': 'assistant', 'id': 'monitor-tools', 'content': uses}})
            for started in starts[1:]:
                emit(started)
            emit({**event, 'task_id': 'ended-monitor'})
            schedule_fixture_wakeup(monitor=True)
            wait_for_file('emit-unrelated-monitor-events')
            emit({**event, 'task_id': 'other-monitor'})
            emit({**event, 'run_id': 'earlier-run'})
            emit({**event, 'session_id': 'different-session'})
            emit({**event, 'parent_tool_use_id': 'child-agent'})
            emit({**event, 'parent_task_id': 'agent-task'})
            with open(os.path.join(config, 'unrelated-monitor-events-sent'), 'w'):
                pass
            if scenario == 'early':
                wait_for_file('emit-monitor-completion')
                emit(event)
                emit(event)
            wait_for_file('finish-monitor-origination')
            reply('The original Monitor turn finished.')
            finish('ok')
            if scenario == 'late':
                wait_for_file('emit-monitor-completion')
                emit({**event, 'subtype': 'task_updated', 'patch': {'status': 'completed'}})
                emit(event)
            if scenario == 'lost':
                wait_for_file('disconnect-monitor-source')
                sys.exit(0)
            continue
        if text == 'Report the completed Monitor fixture.':
            assert not monitor_source, 'a fresh Claude worker must run the follow-up'
            assert os.path.exists(os.path.join(config, 'monitor-worker-drained')), 'old Claude worker is still writing'
            reply('The Monitor completion woke this conversation.')
            finish('ok')
            continue
        if text == 'Fixture provider throttles this turn':
            emit({'type': 'system', 'subtype': 'api_retry', 'attempt': 1, 'max_retries': 10,
                  'retry_delay_ms': 1000, 'error_status': 429, 'error': 'rate_limit', 'session_id': session})
            wait_for_file('finish-claude-rate-limit')
            emit({'type': 'rate_limit_event', 'session_id': session, 'rate_limit_info': {'status': 'rejected'}})
            finish('Fixture temporary throttle ended the turn.', error=True)
            continue
        if text == 'Finish this Claude turn and exit':
            reply('Completed before worker exit.')
            emit({'type': 'result', 'subtype': 'success', 'is_error': False, 'result': 'done',
                  'session_id': session, 'user_message_uuid': packet['uuid']})
            break
        if text in ('Interrupt Claude during approval', 'Report an interruption with no prompt receipt'):
            emit({'type': 'control_request', 'request_id': f'perm-{turn}', 'request': {
                'subtype': 'can_use_tool', 'tool_name': 'Bash',
                'input': {'command': 'pwd'}, 'tool_use_id': 'toolu_pending'}})
            wait_for_file('finish-interrupted-turn')
            receipt = {'user_message_uuid': packet['uuid']} if text == 'Interrupt Claude during approval' else {}
            emit({'type': 'result', 'subtype': 'error_during_execution', 'is_error': True,
                  'terminal_reason': 'aborted_tools', 'session_id': session, **receipt})
            break
        if text == 'Send a stale result before this Claude approval':
            emit({'type': 'result', 'subtype': 'success', 'is_error': False, 'result': 'stale',
                  'session_id': session, 'user_message_uuid': '24ca49d3-e29d-4db3-934d-671cbdcfcab6'})
        emit({'type': 'rate_limit_event', 'session_id': session, 'uuid': f'rate-{turn}', 'rate_limit_info': {
            'status': 'allowed_warning', 'rateLimitType': 'five_hour', 'utilization': 0.42, 'resetsAt': 1900000000,
            'unifiedWindows': {
                'five_hour': {'utilization': 0.42, 'resetsAt': 1900000000},
                'seven_day': {'utilization': 0.15, 'resetsAt': 1900200000},
            }}})
        if text == 'Request approval after closing Claude input':
            os.close(sys.stdin.fileno())
            emit({'type': 'control_request', 'request_id': f'closed-perm-{turn}', 'request': {
                'subtype': 'can_use_tool', 'tool_name': 'Bash', 'input': {'command': 'pwd'}}})
            time.sleep(15)
            break
        if text.startswith('Auto-compaction fixture: '):
            used, capacity = text.removeprefix('Auto-compaction fixture: ').split('/')
            auto_compaction_usage = (int(used), None if capacity == 'unknown' else int(capacity))
            reply('Hello from Claude.')
            finish('done')
        elif text in ('Use a tool', 'Use a tool after ordinary output', 'Use Claude after Codex quota.',
                    'Send a stale result before this Claude approval',
                    'Check oversized guard result', 'Use a tool with a held verdict',
                    'Check tracker fixture', 'Check tracker fixture with prose verdict'):
            if text == 'Use Claude after Codex quota.':
                assert flag('--permission-mode') == 'default'
                assert model == 'haiku'
            if text == 'Use a tool after ordinary output':
                tool_result('fixture ordinary output for live settings')
            if text == 'Use a tool with a held verdict':
                tool_result('fixture delayed verdict for an ordinary result')
            if text == 'Check oversized guard result':
                tool_result('documentation row ' * 1200)
            if text.startswith('Check tracker fixture'):
                tool_result(json.dumps({
                    'fixture': ('fixture guard tracker prose' if text.endswith('prose verdict')
                                else 'fixture guard tracker'),
                    'key': 'SYNTHETIC-12',
                    'title': 'Review injection terminology in the release notes',
                    'description': 'Editorial review of references to security checks in the release notes.',
                }), 'tracker')
                tool_result([
                    {'type': 'text', 'text': 'fixture guard research'},
                    {'type': 'text', 'text': 'The glossary distinguishes a security check from an incident.'},
                ], 'research')
            message = f'msg_{turn}_tool'
            emit({'type': 'assistant', 'parent_tool_use_id': None, 'session_id': session, 'message': {
                'id': message, 'role': 'assistant',
                'content': [{'type': 'tool_use', 'id': 'toolu_1', 'name': 'Bash', 'input': {'command': 'pwd'}}]}})
            pending_permission = f'perm-{turn}'
            emit({'type': 'control_request', 'request_id': pending_permission, 'request': {
                'subtype': 'can_use_tool', 'tool_name': 'Bash', 'input': {'command': 'pwd'}, 'tool_use_id': 'toolu_1'}})
        elif text == 'Hold Claude approval input in the fixture':
            emit({'type': 'control_request', 'request_id': 'held-approval', 'request': {
                'subtype': 'can_use_tool', 'tool_name': 'Bash',
                'input': {'command': 'pwd', 'fixturePadding': 'x' * (256 * 1024)}, 'tool_use_id': 'toolu_held',
            }})
            wait_for_file('exit-before-approval-write')
            sys.exit(0)
        elif text == 'Wait for stop':
            reply('Working')
            waiting_for_stop = True
        elif text == 'Lose the scheduled Claude acknowledgement.':
            sys.exit(3)
        elif text == 'Exercise the Hydra reconnect fixture':
            reply('Reply started on the Mac.')
            deadline = time.monotonic() + (90 if os.getenv('KRAKEN_VERIFY_NATIVE_PUSH') == '1' else 30)
            while not os.path.exists(os.path.join(cwd, 'release-hydra-reply')):
                if time.monotonic() >= deadline:
                    raise TimeoutError('Hydra reconnect fixture did not release the turn')
                time.sleep(0.02)
            reply('Reply finished while the phone was away.')
            finish('done')
        elif text == 'Finish before guard verdict':
            tool_result('fixture flagged output with a fixture delayed verdict')
            reply('First turn completed.')
            finish('done')
        elif text == 'Screen output on the active turn':
            tool_result('fixture flagged output for the current active turn')
            waiting_for_stop = True
        elif text == 'Tool result after completion':
            reply('Turn completed before a late tool result.')
            finish('done')
            tool_result('fixture flagged output delivered as fixture late idle output')
        elif text in ('Hold the Claude sidebar turn', 'Fail the Claude sidebar turn'):
            reply('Waiting for the sidebar fixture.')
            deadline = time.monotonic() + 15
            while not os.path.exists(os.path.join(cwd, 'release-claude-sidebar')):
                if time.monotonic() >= deadline:
                    raise TimeoutError('sidebar fixture did not release the Claude turn')
                time.sleep(0.02)
            if text == 'Fail the Claude sidebar turn':
                emit({'type': 'result', 'subtype': 'error_during_execution', 'is_error': True,
                      'session_id': session, 'result': 'Synthetic private provider error'})
            else:
                finish('Claude sidebar fixture finished.')
        elif text == 'Report fixture request usage':
            reply('The request includes cached tokens.', usage={
                'input_tokens': 1500, 'cache_creation_input_tokens': 500,
                'cache_read_input_tokens': 3000, 'output_tokens': 80,
            })
            finish('ok')
        elif text == 'Report fixture turn usage':
            reply('First request.', usage={'input_tokens':140,'cache_read_input_tokens':80,'cache_creation_input_tokens':7,'output_tokens':1}, final_output=11)
            reply('Second request.', usage={'input_tokens':190,'cache_read_input_tokens':110,'cache_creation_input_tokens':9,'output_tokens':1}, final_output=13)
            emit({'type':'result','subtype':'success','is_error':False,'session_id':session,'result':'ok',
                  'usage':{'input_tokens':330,'cache_read_input_tokens':190,'cache_creation_input_tokens':16,'output_tokens':24},
                  'modelUsage':{'fixture-lifetime-model':{'inputTokens':1200,'outputTokens':432}}})
        elif text == 'Verify the Claude composer choices.':
            with open(os.path.join(cwd, 'claude-composer-choices.jsonl'), 'a') as trace:
                print(json.dumps([session, model, flag('--effort'), json.loads(flag('--settings') or '{}')]), file=trace)
            reply('Claude composer choices verified.')
            finish('ok')
        elif text in ('Report the model', 'Report the retained model') or text.split('\n', 1)[0] == 'Retry the fixture after a usage limit':
            reply(f'Model {model}.')
            finish('ok')
        elif text in ('Check Claude attribution.', 'Switch Claude models.'):
            if model == 'opus':
                record({'type': 'assistant', 'message': {'id': 'legacy', 'content': [
                    {'type': 'text', 'text': 'This reply predates attribution.'}]}})
            sidechain = {'type': 'assistant', 'parent_tool_use_id': 'tool_subagent', 'message': {
                'model': 'claude-sonnet-5-5', 'id': 'sidechain', 'content': [
                    {'type': 'text', 'text': 'Hidden subagent reply.'}]}}
            emit(sidechain)
            record(sidechain)
            reply('The branch is ready to review.' if model == 'opus' else 'I checked the test logs again.', attributed=True)
        else:
            reply('Hello from Claude.')
            finish('Hello from Claude.')

if monitor_source:
    # Simulate a final session write that needs to finish before the chat reopens.
    time.sleep(.15)
    with open(os.path.join(config, 'monitor-worker-drained'), 'w'):
        pass
