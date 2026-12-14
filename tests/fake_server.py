#!/usr/bin/env python3
"""Deterministic local App Server fixture. No credentials or network."""
import base64
import json
import os
from pathlib import Path
import sys
import threading
import time

if (os.environ.get("KRAKEN_TEST_PROVIDER_ENVIRONMENT") == "1"
        or Path(".fixture-provider-environment").is_file()):
    for name in ("ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN"):
        assert name not in os.environ, f"{name} must not reach Codex"
    for name in ("OPENAI_API_KEY", "OPENAI_ADMIN_KEY", "OPENAI_EXECUTOR_API_KEY", "CODEX_API_KEY"):
        assert os.environ.get(name) == "kraken-synthetic-credential", f"Missing Codex fixture variable {name}"

if sys.argv[1:2] == ["cloud"]:
    verb, *args = sys.argv[2:]
    if verb == "list":
        assert args == ["--limit", "12", "--json"]
        print(json.dumps({"tasks": [{"id": "task_fixture", "title": "Hosted fixture",
                                    "status": "completed", "environment_id": "env_fixture",
                                    "environment_label": "QA"}]}))
    elif verb == "exec":
        assert args == ["--env", "env_fixture", "--", "-"]
        assert sys.stdin.read() == "Run fixture only\nThis prompt came over stdin."
        print("https://chatgpt.com/codex/tasks/task_fixture")
    else:
        if verb == "status" and args == ["--", "task_denied"]:
            print("403 Forbidden: fixture-cloud-secret", file=sys.stderr)
            sys.exit(17)
        fixture_apply = verb == "apply" and args == ["--", "task_repository_guard"]
        assert args == ["--", "task_fixture"] or fixture_apply
        if verb == "status":
            print("Completed")
        elif verb == "diff":
            print("diff --git a/fixture.txt b/fixture.txt")
        elif verb == "apply":
            assert os.path.exists(".git")
            if fixture_apply:
                Path('cloud-patch.txt').write_text('Fixture cloud patch applied.\n')
            print("Applied fixture patch")
        else:
            raise AssertionError(verb)
    sys.exit(0)

thread = 'fixture-thread'
owner_provider_switch = Path('.fixture-owner-provider-switch')
archive_thread = 'fixture-rewritten-history'
owner_history_fixture = os.getenv('KRAKEN_OWNER_HISTORY_FIXTURE') == '1'
owner_queue_fixture = os.getenv('KRAKEN_OWNER_QUEUE_FIXTURE') == '1'
composer_speed_fixture = Path('.fixture-composer-speed').is_file()
composer_retry_fixture = os.getenv('KRAKEN_COMPOSER_RETRY_FIXTURE') == '1'
composer_edit_fixture = os.getenv('KRAKEN_COMPOSER_EDIT_FIXTURE') == '1'
edit_forks = 0
edit_sent = False


def with_notes(text):
    paths = json.dumps([str(Path.cwd() / 'notes.txt')], ensure_ascii=False)
    prefix = f'{text}\n\n' if text else ''
    return f'{prefix}Attached local files: {paths}'


def edit_history(target):
    previous = {'id': 'edit-previous-turn', 'status': 'completed', 'items': [
        {'type': 'userMessage', 'content': [{'type': 'text', 'text': 'Prior saved question.'}]},
        {'type': 'agentMessage', 'text': 'Prior saved reply.'},
    ]}
    if target == 'fixture-edit-fork':
        if not edit_sent:
            return [previous]
        return [{'id': 'edit-new-turn', 'status': 'completed', 'items': [
            {'type': 'userMessage', 'content': [
                {'type': 'text', 'text': with_notes('Résumé review.\nOnly summarize the table.')},
                {'type': 'localImage', 'path': str(Path.cwd() / 'sample.png')},
                {'type': 'mention', 'name': 'notes.txt', 'path': str(Path.cwd() / 'notes.txt')},
            ]},
            {'type': 'agentMessage', 'text': 'Edited branch reply.'},
        ]}, previous]
    selected = {'id': 'edit-target-turn', 'status': 'completed', 'items': [
        {'type': 'userMessage', 'content': [
            {'type': 'text', 'text': 'Résumé review.\nSummarize every section.'},
            {'type': 'localImage', 'path': str(Path.cwd() / 'sample.png')},
            {'type': 'mention', 'name': 'notes.txt', 'path': str(Path.cwd() / 'notes.txt')},
        ]},
        {'type': 'agentMessage', 'text': 'Original selected reply.'},
    ]}
    later = {'id': 'edit-later-turn', 'status': 'completed', 'items': [
        {'type': 'userMessage', 'content': [{'type': 'text', 'text': 'Later original question.'}]},
        {'type': 'agentMessage', 'text': 'Later original reply.'},
    ]}
    return [later, selected, previous]
composer_retry_requests = []
owner_quote_fixture = os.getenv('KRAKEN_OWNER_QUOTE_FIXTURE')
owner_organize_fixture = os.getenv('KRAKEN_OWNER_ORGANIZE_FIXTURE') == '1'
owner_forks = []
owner_sidebar_fixture = os.getenv('KRAKEN_OWNER_SIDEBAR_FIXTURE') == '1'
linked_sidebar_fixture = os.getenv('KRAKEN_LINKED_SIDEBAR_FIXTURE')
linked_sidebar_thread = '35bff993-27a2-4a66-b067-5132b3db945d' if linked_sidebar_fixture == 'owner' else None
linked_sidebar_archived = False
missing_linked_sidebar_thread = 'f7ffe651-2f58-42fc-b71a-64fa95474f02'
all_project_chats = Path('.fixture-all-project-chats').is_file()
sidebar_names = {thread: 'Alpha', 'fixture-older': 'Bravo'}
sidebar_history = {}
owner_new_goal_fixture = os.getenv('KRAKEN_OWNER_NEW_GOAL_FIXTURE') == '1'
owner_goal_stage = 0
archive_stage_file = Path('.fixture-archive-stage')
archive_goal_rewritten = Path('.fixture-goal-archive-rewritten')
archive_goal_reattach = Path('.fixture-goal-archive-reattach')
archive_goal_waiting = False


def archive_stage():
    return int(archive_stage_file.read_text()) if archive_stage_file.exists() else 0


def archive_fixture_page(cursor, limit):
    original = [{'id': f'original-{n}', 'items': [
        {'type': 'agentMessage', 'text': f'Original reply {n}.'},
    ]} for n in reversed(range(1, 7))]
    original[-1]['items'] += [
        {'type': 'userMessage', 'content': [
            {'type': 'text', 'text': 'Original attached image.'},
            {'type': 'localImage', 'path': os.path.abspath('original.png')},
        ]},
        {'type': 'commandExecution', 'command': 'pwd', 'status': 'completed',
         'aggregatedOutput': 'Saved tool output.'},
    ]
    if archive_goal_rewritten.exists():
        original = [
            {'id': 'goal-recovery-2', 'items': [
                {'type': 'agentMessage', 'id': 'goal-result-2', 'text': 'Second unattended goal reply.'},
            ]},
            {'id': 'goal-recovery-1', 'items': []},
        ]
        offset = int(cursor or 0)
        end = offset + limit
        return {'data': original[offset:end], 'nextCursor': str(end) if end < len(original) else None}
    stage = archive_stage()
    if stage:
        original = [{'id': f'after-{stage}', 'items': [
            {'type': 'agentMessage', 'text': f'Reply after compaction {stage}.'},
        ]}, {'id': 'original-6' if stage == 1 else f'after-{stage - 1}', 'items': []}]
        if stage == 2 and auto_compaction_fixture:
            original.insert(0, {'id': 'threshold-turn', 'items': [
                {'type': 'userMessage', 'content': [{'type': 'text', 'text': 'Automatic compaction input.'}]},
            ]})
    offset = int(cursor or 0)
    end = offset + limit
    return {'data': original[offset:end], 'nextCursor': str(end) if end < len(original) else None}


turn = 'fixture-turn-0'
turn_count = 0
hydra_held_turn = None
visual_demo = os.getenv('CODEX_CLIENT_VISUAL_FIXTURE') == '1'
snapshot_view = os.getenv('CODEX_CLIENT_SNAPSHOT_VIEW')
inline_images = visual_demo and os.getenv('KRAKEN_INLINE_IMAGE_FIXTURE') == '1'
artifact_demo = visual_demo and snapshot_view in ('artifact', 'owner-artifact')
transcript_demo = visual_demo and snapshot_view in ('artifact', 'owner-artifact', 'transcript', 'guard', 'chat', 'handoff', 'provider-switch', 'transcript-jump', 'title', 'title-accepted', 'title-dismissed', 'composer-cue-restored')
title = 'Inline image previews' if inline_images else ('Verify the Git handoff' if visual_demo else 'App Server smoke test')
archived = False
deleted = False
active = {}
compact_count = 0
review_count = 0
scheduled_turn_count = 0
scheduled_turn = None
auto_compaction_fixture = False
pending_auto_queue = None
title_runs = 0
title_helper = 'ephemeral-title-helper'


def wait_for_push_fixture(signal):
    root = os.environ['KRAKEN_OFFLINE_PUSH_FIXTURE']
    deadline = time.monotonic() + 10
    while not os.path.exists(os.path.join(root, signal)):
        assert time.monotonic() < deadline, 'offline push fixture signal did not arrive'
        time.sleep(0.025)
show_title = visual_demo and os.getenv('CODEX_CLIENT_SNAPSHOT_VIEW', '').startswith('title')
released_background = False
quota_reads = 0
pinned_section = {'id': 'fixture-pinned', 'name': 'Pinned'} if linked_sidebar_thread else None
pinned = False
search_workspace = None
search_turn = None
delegate_parent = None
scoped_delegation_workspace = None
scoped_child_count = 0
scoped_waiting_to_revoke = False
scoped_account_changed = False
fixture_skills = {
    '/fixture/skills/fixture-skill/SKILL.md': True,
    '/fixture/skills/disabled-skill/SKILL.md': False,
}
deferred_compaction = None
proposal_stage = 0
queued = []
owner_queue_history = []
owner_queue_loaded = False
guard_fixture = os.path.basename(os.getcwd()).startswith('kraken-guard-codex-')
guard_trip_turn = None
guard_requests = {}
if guard_fixture:
    queued.append({'id': 'fixture-queue-1', 'input': [{'type': 'text', 'text': 'Queued guard fixture.'}]})
queue_reads = 0
owner_quota_fixture = os.getenv('KRAKEN_OWNER_QUOTA_FIXTURE') == '1'
owner_accounts_fixture = os.getenv('KRAKEN_OWNER_ACCOUNTS_FIXTURE') == '1'
signed_in = not ((owner_quota_fixture or owner_accounts_fixture) and os.path.exists('.fixture-codex-signed-out'))
if owner_accounts_fixture:
    with open('.fixture-codex-pid', 'w') as pid_file:
        pid_file.write(str(os.getpid()))
login_attempt = 0
interaction_turn = None
flood_turn = None
held_desktop = None
held_models = []
goal ={'threadId':thread,'objective':'Verify the branch handoff. Both fixture checks must pass.', 'status':'active', 'tokensUsed':88,'tokenBudget':20000, 'createdAt':1} if visual_demo and not transcript_demo and snapshot_view != "memory-benchmark" else None
goal_generation = 1
native_agent_items = []
phone_goal_turn = None
goal_continuing = False
shells = {}
deferred_keyboard_write = None
attribution_thread = 'fixture-attribution'
attribution_history = [
    {'id': 'attribution-2', 'items': [
        {'type': 'userMessage', 'content': [{'text': 'Try a second model.'}]},
        {'type': 'agentMessage', 'id': 'reply-1', 'text': 'I checked the test results again.'},
        {'type': 'agentMessage', 'id': 'reply-2', 'text': 'The targeted tests passed.'},
    ]},
    {'id': 'attribution-1', 'items': [
        {'type': 'userMessage', 'content': [{'text': 'Check the branch.'}]},
        {'type': 'agentMessage', 'id': 'reply-1', 'text': 'The worktree starts at a clean base.'},
    ]},
    {'id': 'legacy', 'items': [
        {'type': 'agentMessage', 'id': 'reply-1', 'text': 'This reply predates attribution.'},
    ]},
]


def emit(message):
    print(json.dumps(message), flush=True)


def assert_harness(params):
    context = params['additionalContext']
    assert list(context) == ['kraken/harness']
    assert context['kraken/harness']['kind'] == 'application'
    note = context['kraken/harness']['value']
    assert 'local coding-agent harness' in note
    assert "provider's skill catalog" in note


def event(method, thread_id=thread, **params):
    emit({'method': method, 'params': {'threadId': thread_id, **params}})


def finish_fixture_throttle(target, turn):
    deadline = time.monotonic() + 8
    while not Path('finish-codex-rate-limit').exists() and time.monotonic() < deadline:
        time.sleep(.01)
    event('turn/completed', target, turn={'id': turn, 'status': 'failed', 'error': {
        'message': 'Fixture temporary throttle ended the turn.',
        'codexErrorInfo': {'responseTooManyFailedAttempts': {'httpStatusCode': 429}},
    }})


def guard_approval(stage, turn, expected='decline', status='completed'):
    request = f'fixture-guard-{stage}'
    guard_requests[request] = (turn, expected, status)
    emit({'id': request, 'method': 'item/commandExecution/requestApproval', 'params': {
        'threadId': thread, 'turnId': turn, 'command': 'pwd', 'reason': stage,
    }})


def guard_output(turn, text):
    event('item/completed', turnId=turn, item={
        'type': 'commandExecution', 'command': 'pwd', 'aggregatedOutput': text,
    })


def context_usage(thread_id, last, capacity, turn_id='fixture-history-turn', breakdown=None):
    event('thread/tokenUsage/updated', thread_id, turnId=turn_id, tokenUsage={
        'last': {'totalTokens': last, **(breakdown or {})},
        'total': {'totalTokens': 251830},
        'modelContextWindow': capacity,
    })


delegate_prompt = (
    'Work on the **independent review**. Read the [handoff](https://example.invalid/handoff).'
    if os.environ.get('CODEX_CLIENT_SNAPSHOT_VIEW') == 'popup-project-chat-approval'
    else 'Work on the fixture independently.'
)


def propose(chat, model, parent=thread, parent_turn=None):
    emit({'id': chat, 'method': 'item/tool/call', 'params': {
        'tool': 'start_project_chat', 'callId': chat, 'threadId': parent,
        'turnId': parent_turn or delegate_parent,
        'arguments': {'title': 'Delegated fixture', 'prompt': delegate_prompt,
                      'model': model},
    }})


for line in sys.stdin:
    packet = json.loads(line)
    method = packet.get('method')
    ident = packet.get('id')
    if method is None:
        if ident in guard_requests:
            guard_turn, decision, status = guard_requests.pop(ident)
            assert packet['result']['decision'] == decision, (ident, packet)
            if status is not None:
                event('turn/completed', turn={'id': guard_turn, 'status': status})
        elif ident == 'unsupported':
            assert packet['error']['code'] == -32601
        elif ident == 'stale-approval':
            assert packet['result']['decision'] == 'decline'
        elif ident == 'inactive-search':
            assert packet['result']['success'] is False
        elif ident in ('unavailable-desktop-tool', 'unavailable-namespaced-tool'):
            assert packet['result'] == {
                'success': False,
                'contentItems': [{'type': 'inputText', 'text': 'This tool is unavailable in Kraken.'}],
            }
        elif ident == 'unauthorized-chat-read':
            assert packet['result']['success'] is False
        elif ident == 'authorized-chat-read':
            response = packet['result']
            assert response['success']
            excerpt = json.loads(response['contentItems'][0]['text'])
            assert excerpt['chatId'] == 'workspace-match'
            assert excerpt['title'] == 'Build notes'
            assert 'Read fixture build notes.' in excerpt['excerpt']
            assert 'internal fixture text' not in excerpt['excerpt']
            active.pop(thread)
            event('turn/completed', turn={'id': search_turn, 'status': 'completed'})
        elif ident == 'fixture-search':
            response = packet['result']
            assert response['success']
            search = json.loads(response['contentItems'][0]['text'])
            assert search == {'matches': [
                {'chatId': 'workspace-match', 'title': 'Build notes', 'excerpt': 'Found a fixture build note.'},
            ], 'moreResults': False}
            call = {'tool': 'read_project_chat', 'namespace': None, 'threadId': thread,
                    'turnId': search_turn, 'callId': 'read-call'}
            emit({'id': 'unauthorized-chat-read', 'method': 'item/tool/call',
                  'params': {**call, 'arguments': {'chat_id': 'other-project'}}})
            emit({'id': 'authorized-chat-read', 'method': 'item/tool/call',
                  'params': {**call, 'arguments': {'chat_id': 'workspace-match'}}})
        elif ident == 'delegate-denied':
            assert packet['result']['success'] is False and proposal_stage == 0
            proposal_stage = 1
            propose('delegate-wrong-model', 'fixture-missing')
        elif ident == 'delegate-wrong-model':
            assert packet['result']['success'] is False and proposal_stage == 1
            proposal_stage = 2
            propose('delegate-approved', 'fixture-model')
        elif ident == 'delegate-approved':
            assert packet['result']['success'] and proposal_stage == 2
            created = json.loads(packet['result']['contentItems'][0]['text'])
            assert created == {'chatId': 'fixture-delegated', 'model': 'fixture-model', 'status': 'started'}
            propose('delegate-ask-again', 'fixture-model')
        elif ident == 'delegate-ask-again':
            assert packet['result']['success'] is False
            event('item/agentMessage/delta', turnId=delegate_parent, delta='Parent still selected.')
            event('turn/completed', turn={'id': delegate_parent, 'status': 'completed'})
        elif ident in ('scoped-first', 'scoped-second', 'scoped-after-revoke', 'scoped-next-turn'):
            response = packet['result']
            assert response['success']
            created = json.loads(response['contentItems'][0]['text'])
            assert created == {
                'chatId': f'fixture-scoped-child-{scoped_child_count}',
                'model': 'fixture-model', 'status': 'started',
            }
            if ident == 'scoped-first':
                propose('scoped-child-proposal', 'fixture-model', created['chatId'], 'scoped-child-turn')
            elif ident == 'scoped-second':
                scoped_waiting_to_revoke = True
                event('item/agentMessage/delta', turnId=delegate_parent, delta='Fixture ready to revoke.')
            elif ident == 'scoped-after-revoke':
                event('turn/completed', turn={'id': delegate_parent, 'status': 'completed'})
                propose('scoped-expired', 'fixture-model')
            else:
                scoped_account_changed = True
                emit({'method': 'account/updated', 'params': {'authMode': 'chatgpt'}})
        elif ident == 'scoped-child-proposal':
            assert packet['result']['success'] is False
            emit({'id': 'scoped-child-command', 'method': 'item/commandExecution/requestApproval',
                  'params': {'threadId': 'fixture-scoped-child-1', 'turnId': 'scoped-child-turn',
                             'command': 'pwd'}})
        elif ident == 'scoped-child-command':
            assert packet['result']['decision'] == 'decline'
            event('turn/completed', 'fixture-scoped-child-1',
                  turn={'id': 'scoped-child-turn', 'status': 'completed'})
            propose('scoped-other-project', 'fixture-model', 'unrelated-project-thread')
        elif ident == 'scoped-other-project':
            assert packet['result']['success'] is False
            propose('scoped-second', None)
        elif ident in ('scoped-expired', 'scoped-old-account'):
            assert packet['result']['success'] is False
            if ident == 'scoped-old-account':
                event('turn/completed', turn={'id': delegate_parent, 'status': 'completed'})
        elif ident == 'fixture-questions':
            assert packet['result'] == {'answers': {'checks': {'answers': ['Unit tests']}}}
            emit({'id':'fixture-permissions','method':'item/permissions/requestApproval','params': {
                'threadId':thread,'turnId':interaction_turn,'itemId':'permission',
                'cwd':'/synthetic','reason':'Inspect the fixture without network access.',
                'permissions':{'network': {'enabled':True}, 'fileSystem': {'read':['/synthetic']}},
            }})
        elif ident == 'fixture-permissions':
            assert packet['result'] == {'permissions': {'fileSystem': {'read':['/synthetic']}}, 'scope':'turn'}
            event('turn/completed',turn={'id':interaction_turn,'status':'completed'})
        elif ident == 'fixture-guard-scope':
            assert packet['result']['decision'] == 'accept'
            event('turn/completed', turn={'id': turn, 'status': 'completed'})
        elif ident == 'fixture-network-scope':
            assert packet['result']['decision'] == 'acceptForSession'
            emit({'id': 'fixture-managed-checkpoint', 'method': 'item/commandExecution/requestApproval',
                  'params': {'threadId': thread, 'turnId': turn, 'itemId': 'checkpoint',
                             'kind': 'humanCommand', 'command': 'pwd',
                             'availableDecisions': ['accept', 'acceptForSession', 'decline']}})
        elif ident == 'fixture-managed-checkpoint':
            assert packet['result']['decision'] == 'decline'
            emit({'id': 'fixture-stale-network', 'method': 'item/commandExecution/requestApproval',
                  'params': {'threadId': thread, 'turnId': 'expired-turn', 'itemId': 'network',
                             'networkApprovalContext': {'host': 'stale.example.invalid', 'protocol': 'https'},
                             'availableDecisions': ['accept', 'cancel']}})
        elif ident == 'fixture-stale-network':
            assert packet['result']['decision'] == 'cancel'
            event('turn/completed', turn={'id': turn, 'status': 'completed'})
        elif ident == 'fixture-file-unknown':
            assert packet['result']['decision'] == 'decline'
        elif ident == 'fixture-file-session':
            assert packet['result']['decision'] == 'acceptForSession'
            event('item/completed', turnId=turn, item={
                'id': 'fixture-file-patch', 'type': 'fileChange', 'status': 'completed', 'changes': [],
            })
            emit({'id': 'fixture-file-unknown', 'method': 'item/fileChange/requestApproval',
                  'params': {'threadId': thread, 'turnId': turn, 'itemId': 'fixture-file-patch'}})
            emit({'id': 'fixture-permission-session', 'method': 'item/permissions/requestApproval', 'params': {
                'threadId': thread, 'turnId': turn, 'itemId': 'fixture-access',
                'cwd': '/synthetic/project', 'environmentId': 'fixture-box',
                'reason': 'Read the fixture report.',
                'permissions': {'fileSystem': {'read': ['/synthetic/project/report.txt']},
                                'network': {'enabled': True}},
            }})
        elif ident == 'fixture-permission-session':
            assert packet['result'] == {'permissions': {'fileSystem': {'read': ['/synthetic/project/report.txt']}},
                                        'scope': 'session'}
            emit({'id': 'fixture-permission-limited', 'method': 'item/permissions/requestApproval', 'params': {
                'threadId': thread, 'turnId': turn, 'itemId': 'fixture-limited-access',
                'cwd': '/synthetic/project', 'permissions': {'fileSystem': {'read': ['/synthetic/project/other.txt']}},
            }})
        elif ident == 'fixture-permission-limited':
            assert packet['result'] == {'permissions': {}, 'scope': 'turn'}
            if proof := os.getenv('KRAKEN_FILE_SCOPE_FIXTURE_PROOF'):
                Path(proof).write_text('Verified both session decisions and the exact permission subset.\n')
            event('turn/completed', turn={'id': turn, 'status': 'completed'})
        elif ident == 'fixture-mcp-form':
            assert packet['result'] == {'action': 'accept', 'content': {
                'name': 'Ada', 'count': 2, 'confirmed': False, 'checks': ['read', 'write'],
            }}
            event('turn/completed', turn={'id': turn, 'status': 'completed'})
            emit({'id': 'fixture-mcp-url', 'method': 'mcpServer/elicitation/request', 'params': {
                'threadId': thread, 'turnId': None, 'serverName': 'fixture-tools',
                'mode': 'url', 'message': 'Continue on the fixture site.',
                'url': 'https://accounts.example.invalid/authorize', 'elicitationId': 'fixture-browser',
            }})
        elif ident == 'fixture-mcp-url':
            action = 'accept' if os.getenv('KRAKEN_MCP_FIXTURE_URL_ACCEPT') == '1' else 'decline'
            assert packet['result'] == {'action': action, 'content': None}
            emit({'id': 'fixture-mcp-unsafe', 'method': 'mcpServer/elicitation/request', 'params': {
                'threadId': thread, 'turnId': None, 'serverName': 'fixture-tools',
                'mode': 'url', 'message': 'Invalid destination.',
                'url': 'https://trusted.example.invalid@elsewhere.example.invalid/', 'elicitationId': 'fixture-unsafe',
            }})
        elif ident == 'fixture-mcp-unsafe':
            assert packet['result'] == {'action': 'cancel', 'content': None}
            emit({'id': 'fixture-mcp-expired', 'method': 'mcpServer/elicitation/request', 'params': {
                'threadId': thread, 'turnId': 'expired-turn', 'serverName': 'fixture-tools',
                'mode': 'form', 'message': 'This turn is over.',
                'requestedSchema': {'type': 'object', 'properties': {}},
            }})
        elif ident == 'fixture-mcp-expired':
            assert packet['result'] == {'action': 'cancel', 'content': None}
            if proof := os.getenv('KRAKEN_MCP_FIXTURE_PROOF'):
                Path(proof).write_text('Typed form, URL decision and invalid request cancellation verified.\n')
            event('thread/name/updated', threadName='Verified MCP cancellation.')
        elif ident in ('fixture-tool-allow-once', 'fixture-tool-allow-session'):
            expected = {'action': 'accept', 'content': None}
            if ident == 'fixture-tool-allow-session':
                expected['_meta'] = {'persist': 'session'}
            assert packet['result'] == expected
            if ident == 'fixture-tool-allow-session':
                event('thread/name/updated', threadName='Verified MCP tool decisions.')
                event('turn/completed', turn={'id': turn, 'status': 'completed'})
        elif ident == 'fixture-scheduled-approval':
            Path('scheduled-approval.txt').write_text(packet['result']['decision'])
            event('turn/completed', 'fixture-scheduled',
                  turn={'id': scheduled_turn, 'status': 'completed'})
        elif ident == 'fixture-scheduled-delegation':
            assert packet['result']['success'] is False
            event('turn/completed', 'fixture-scheduled',
                  turn={'id': scheduled_turn, 'status': 'completed'})
        elif ident == 'fixture-schedule-question':
            assert packet['result'] == {'answers':{'fixture-choice':{'answers':['Continue']}}}
            event('turn/completed', 'fixture-scheduled', turn={'id': scheduled_turn, 'status': 'completed'})
        elif isinstance(ident, str) and ident.startswith('sidebar-approval-'):
            target = ident.removeprefix('sidebar-approval-')
            name = sidebar_names[target]
            decision = packet['result']['decision']
            assert decision == ('accept' if name == 'Alpha' else 'decline')
            turn_id = active.pop(target)
            reply = f'{name} finished with {decision}.'
            sidebar_history[target]['items'].append({'type': 'agentMessage', 'id': f'{turn_id}-reply', 'text': reply})
            with Path('sidebar-decisions.log').open('a') as log:
                log.write(f'{name} {decision}\n')
            event('item/agentMessage/delta', target, turnId=turn_id, itemId=f'{turn_id}-reply', delta=reply)
            event('turn/completed', target, turn={'id': turn_id, 'status': 'completed'})
        elif ident == 'fixture-owner-approval':
            assert packet['result']['decision'] == 'accept'
            with Path('owner-fixture.log').open('a') as log:
                log.write('approve\n')
            event('turn/completed', turn={'id': turn, 'status': 'completed'})
        elif ident in ('native-child-approval', 'native-foreign-approval'):
            assert packet['result']['decision'] == ('decline' if ident == 'native-child-approval' else 'cancel')
            if ident == 'native-child-approval':
                event('turn/completed', 'native-child-approved', turn={'id': 'native-child-approved-turn',
                                                                     'status': 'completed'})
                event('turn/completed', turn={'id': 'native-child-parent-turn', 'status': 'completed'})
        elif ident == 'fixture-approval':
            decision = packet['result']['decision']
            assert decision in ('accept', 'decline')
            if os.getenv('KRAKEN_OFFLINE_PUSH_FIXTURE'):
                wait_for_push_fixture('complete-offline')
            event('item/agentMessage/delta', turnId=turn, itemId='message', delta=f'\nApproval response: {decision}.')
            event('turn/completed', turn={'id': turn, 'status': 'completed'})
        continue
    if method == 'initialized':
        continue
    if method == 'initialize':
        assert packet['params']['capabilities']['experimentalApi']
        result = {'userAgent': 'synthetic app server'}
    elif method == 'account/read':
        assert packet['params'] == {'refreshToken': False}
        result = {'account': {'type': 'chatgpt'} if signed_in else None}
        if scoped_account_changed:
            emit({'id': ident, 'result': result})
            propose('scoped-old-account', 'fixture-model')
            continue
    elif method == 'accountSession/list':
        assert packet['params'] == {'refreshWorkspaceMetadata': False}
        result = {'activeSessionId':'fixture-login', 'sessions':[{
            'isActive':True,'sessionId':'fixture-login','userId':'fixture-user',
            'selectedWorkspaceAccountId':'fixture-team'}]} if signed_in else {'sessions':[]}
        if signed_in and Path('.phone-skill-account').is_file():
            result['sessions'][0]['selectedWorkspaceAccountId'] = Path('.phone-skill-account').read_text()
    elif method == 'account/logout':
        signed_in = False
        emit({'id':ident,'result':{}})
        emit({'method':'account/updated','params':{'authMode':None}})
        continue
    elif method == 'account/login/start':
        assert packet['params'] == {'type':'chatgpt'}
        login_attempt += 1
        expected = f'fixture-login-{login_attempt}'
        auth_url = 'https://auth.openai.com/oauth/authorize?fixture=1'
        if login_attempt == 2:
            auth_url = 'https://auth.openai.com.example.invalid/oauth/authorize'
        emit({'id':ident,'result':{'type':'chatgpt','authUrl':auth_url,'loginId':expected}})
        if login_attempt == 1:
            emit({'method':'account/login/completed','params':{'loginId':'stale-id','success':True}})
        if login_attempt == 3:
            signed_in = True
            emit({'method':'account/login/completed','params':{'loginId':expected,'success':True}})
            emit({'method':'account/updated','params':{'authMode':'chatgpt'}})
        continue
    elif method == 'account/login/cancel':
        assert packet['params'] == {'loginId':'fixture-login-1'}
        result = {'status':'canceled'}
    elif method == 'account/rateLimits/read':
        quota_reads += 1
        if quota_reads == 2:
            emit({'id': ident, 'error': {'code': -32000, 'message': 'Synthetic quota read failure'}})
            if not owner_quota_fixture:
                emit({'method': 'account/rateLimits/updated', 'params': {'rateLimits': {
                    'limitId': 'codex',
                    'primary': {'usedPercent': 31},
                    'secondary': None,
                }}})
            continue
        result = {
            'rateLimits': {'limitId': 'codex', 'primary': {
                'usedPercent': 28 if owner_quota_fixture and quota_reads > 2 else 24,
                'windowDurationMins': 300, 'resetsAt': 1795838400,
            }, 'secondary': {'usedPercent': 9, 'windowDurationMins': 10080, 'resetsAt': 1796356800}},
            'rateLimitsByLimitId': {'codex_review': {'limitName': 'Code review', 'primary': {
                'usedPercent': 10, 'windowDurationMins': 10080, 'resetsAt': 1796356800,
            }}},
        }
        if os.path.basename(os.getcwd()) == 'quota-preflight':
            result['rateLimits']['rateLimitReachedType'] = 'workspace_member_credits_depleted'
    elif method == 'modelProvider/list':
        if not owner_provider_switch.exists():
            emit({'id': ident, 'error': {'code': -32601, 'message': 'Method not found'}})
            continue
        result = {'defaultProviderId': 'openai', 'data': [
            {'id': 'openai', 'name': 'OpenAI', 'settings': {'type': 'openai'}},
        ]}
    elif method == 'model/list':
        assert not packet['params']['includeHidden']
        marker = os.path.basename(os.getcwd())
        if marker in ('catalog-limit', 'catalog-repeat', 'catalog-terminal'):
            cursor = packet['params'].get('cursor')
            page = 1 if cursor is None else int(cursor)
            assert page <= 4, 'catalog exceeded its request bound'
            next_cursor = str(page + 1)
            if marker == 'catalog-repeat' and page == 2:
                next_cursor = cursor
            if marker == 'catalog-terminal' and page == 4:
                next_cursor = None
            emit({'id': ident, 'result': {'data': [{'model':f'fixture-{page}'}], 'nextCursor':next_cursor}})
            continue
        result = {'data': [
            {'model':'fixture-model','displayName':'Fixture Model','supportedReasoningEfforts':[{'reasoningEffort':'high'}],
             'serviceTiers':[{'id':'priority','name':'Fast','description':'Uses the priority tier.'}]},
            {'model':'fixture-hidden','hidden':True},
        ]}
        if composer_speed_fixture:
            result['data'].append({'model':'fixture-no-speed','displayName':'Fixture Basic'})
        if visual_demo and snapshot_view == 'model-label-codex':
            result['data'].append({
                'model': 'fixture-long-codex', 'displayName': 'GPT-5.3 Codex Extended Context',
            })
        if held_desktop:
            held_models.append((ident, result))
            if len(held_models) < 7:
                continue
            Path('requests-held').touch()
            deadline = time.monotonic() + 5
            while not Path('release-requests').exists():
                assert time.monotonic() < deadline, 'fixture was not released'
                time.sleep(.01)
            for waiting, models in held_models:
                emit({'id': waiting, 'result': models})
            request, target = held_desktop
            held_desktop = None
            held_models.clear()
            emit({'id':request, 'result':{'turn':{'id':'held-desktop-turn'}}})
            event('item/agentMessage/delta', target, turnId='held-desktop-turn', itemId='desktop-reply',
                  delta='The original desktop request finished.')
            event('turn/completed', target, turn={'id':'held-desktop-turn','status':'completed'})
            continue
        if scoped_waiting_to_revoke:
            scoped_waiting_to_revoke = False
            emit({'id': ident, 'result': result})
            propose('scoped-after-revoke', 'fixture-model')
            continue
    elif method == 'threadSection/list':
        result = {'data': [pinned_section] if pinned_section else []}
    elif method == 'threadSection/create':
        assert pinned_section is None
        assert packet['params'] == {'name': 'Pinned'}
        pinned_section = {'id': 'fixture-pinned', 'name': 'Pinned'}
        result = {'section': pinned_section}
    elif method == 'thread/section/move':
        assert packet['params']['threadId'] == thread
        section = packet['params']['sectionId']
        assert section in (None, 'fixture-pinned')
        pinned = section is not None
        result = {}
    elif method == 'thread/list':
        params = packet['params']
        assert params['sortKey'] == 'updated_at'
        if search_workspace is None:
            search_workspace = params['cwd']
        assert params['limit'] == 20
        assert params['useStateDbOnly'] and params['currentAccountOnly']
        assert params['cwd'].startswith('/')
        search = params.get('searchTerm') or ''
        if all_project_chats:
            folder = Path(params['cwd'])
            group = folder.name
            assert group in ('studio', 'lab'), folder
            if params['archived']:
                entries = [(f'{group}-archived', f'{group.title()} archived Codex chat', 80)]
            elif params.get('cursor') == 'fixture-project-next':
                entries = [(f'{group}-older', f'{group.title()} older Codex chat', 100)]
            else:
                entries = [(f'{group}-recent', f'{group.title()} recent Codex chat', 200)]
            rows = [{'id': key, 'name': name, 'updatedAt': activity, 'cwd': str(folder)}
                    for key, name, activity in entries if search.casefold() in name.casefold()]
            rows.extend([
                {'id': 'hidden-project-row', 'name': 'Wrong workspace', 'cwd': str(folder.parent / 'hidden')},
                {'id': 'missing-workspace-row', 'name': 'No workspace'},
                {'id': 'ephemeral-workspace-row', 'name': 'Ephemeral', 'cwd': str(folder), 'ephemeral': True},
            ])
            next_cursor = 'fixture-project-next' if not params['archived'] and not params.get('cursor') else None
            emit({'id': ident, 'result': {'data': rows, 'nextCursor': next_cursor}})
            continue
        if composer_edit_fixture:
            rows = [{'id': thread, 'name': 'Original edit fixture chat', 'cwd': os.getcwd(), 'ephemeral': False}]
            if edit_forks:
                rows.append({'id': 'fixture-edit-fork', 'name': 'Edited message fork', 'cwd': os.getcwd(), 'ephemeral': False})
            emit({'id': ident, 'result': {'data': rows}})
            continue
        if owner_sidebar_fixture:
            rows = [{'id': target, 'name': f'{name} sidebar chat', 'cwd': os.getcwd(), 'ephemeral': False}
                    for target, name in sidebar_names.items() if search.lower() in name.lower()]
            emit({'id': ident, 'result': {'data': rows}})
            continue
        if owner_quote_fixture:
            if search == 'Build notes' or params.get('cursor') == 'owner-quote-next':
                rows = [{'id': 'workspace-match', 'name': 'Build notes', 'updatedAt': 1}]
                if not search:
                    rows.append({'id': 'owner-foreign-thread', 'name': 'Foreign fixture'})
                result = {'data': rows}
            else:
                result = {'data': [{'id': thread, 'name': 'Current draft', 'updatedAt': 2}],
                          'nextCursor': 'owner-quote-next'}
            emit({'id': ident, 'result': result})
            continue
        if archive_goal_reattach.exists() and search == 'recovered goal':
            emit({'id':ident,'result':{'data':[{'id':archive_thread,'name':'Recovered goal'}]}})
            continue
        if search == 'shared plan':
            if params.get('cursor') == 'shared-plan-next':
                result = {'data': [
                    {'id': 'shared-plan', 'name': 'Shared plan updated', 'updatedAt': 200},
                    {'id': 'shared-implementation', 'name': 'Shared plan implementation', 'updatedAt': 139},
                ]}
            else:
                result = {'data': [
                    {'id': 'shared-plan', 'name': 'Shared plan first draft', 'updatedAt': 150},
                ], 'nextCursor': 'shared-plan-next'}
            emit({'id': ident, 'result': result})
            continue
        if search == 'fixture context':
            emit({'id': ident, 'result': {'data': [{'id': 'workspace-match', 'name': 'Build notes'}]}})
            continue
        if search == 'background-cleanup':
            assert released_background
            emit({'id': ident, 'result': {'data': [{'id':'fixture-thread','name':'Background subscription released'}]}})
            continue
        if 'sectionId' in params:
            assert params['sectionId'] == 'fixture-pinned'
        matches = not deleted and params['archived'] == archived and search.casefold() in title.casefold()
        matches = matches and ('sectionId' not in params or pinned)
        result = {'data': [{'id': thread, 'name': title, 'section': pinned_section if pinned else None}] if matches else []}
        if owner_organize_fixture and not params['archived'] and 'sectionId' not in params:
            result['data'].extend({'id': id, 'name': name} for id, name in owner_forks)
            result['data'].extend({'id': id, 'name': id} for id in ('owner-foreign-thread', 'fixture-active-profile'))
        if not search and not params['archived'] and 'sectionId' not in params:
            if params.get('cursor') == 'fixture-page-2':
                result = {'data': [{'id': 'fixture-older', 'name': 'Older thread'}]}
            else:
                result['nextCursor'] = 'fixture-page-2'
                if visual_demo:
                    result['data'] += [
                        {'id': attribution_thread, 'name': 'Verify model attribution'},
                        {'id':'workspace-match','name':'Audit model picker'},
                        {'id':'fixture-keyboard','name':'Keyboard navigation'},
                        {'id':'fixture-queue','name':'Queue a follow-up'},
                        {'id':'fixture-layout','name':'Composer layout notes'},
                        {'id':'fixture-regression','name':'App Server regression check'},
                    ]
                elif params['cwd'].endswith('/Demo Workspace'):
                    result['data'].append({'id': 'workspace-match', 'name': 'Build notes'})
        if linked_sidebar_thread and params['archived'] == linked_sidebar_archived and params.get('cursor') is None \
                and search.casefold() in 'saved on the linked installation':
            result['data'].append({'id': linked_sidebar_thread, 'name': 'Saved on the linked installation',
                                   'updatedAt': 2_000_000_002, 'section': pinned_section,
                                   'cwd': os.getcwd(), 'ephemeral': False})
        if linked_sidebar_thread and not params['archived'] and params.get('cursor') is None \
                and search and search.casefold() in 'unavailable on the linked installation':
            result['data'].append({'id': missing_linked_sidebar_thread, 'name': 'Unavailable on the linked installation',
                                   'updatedAt': 2_000_000_003, 'section': pinned_section,
                                   'cwd': os.getcwd(), 'ephemeral': False})
        if linked_sidebar_thread and params.get('cursor') == 'fixture-page-2':
            result['data'].append({'id': 'linked-older-fixture', 'name': 'Older linked chat',
                                   'updatedAt': 2_000_000_001, 'cwd': os.getcwd(), 'ephemeral': False})
        if linked_sidebar_fixture:
            for row in result['data']:
                row.setdefault('cwd', os.getcwd())
    elif method == 'thread/search':
        params = packet['params']
        assert params['currentAccountOnly']
        assert not params['includeAttachedThreads']
        assert params['searchTerm'] == 'fixture build'
        def row(chat_id, workspace, match, ephemeral=False):
            return {'thread': {'id': chat_id, 'cwd': workspace, 'ephemeral': ephemeral,
                               'name': 'Build notes'}, 'snippet': match}
        if params['cursor'] is None:
            result = {'data': [
                row('other-project', '/another/workspace', 'Do not disclose.'),
                row(thread, search_workspace, 'Current chat.'),
                row('discarded-thread', search_workspace, 'Ephemeral text.', True),
            ], 'nextCursor': 'search-page-2'}
        else:
            assert params['cursor'] == 'search-page-2'
            match = row('workspace-match', search_workspace, 'Found a fixture build note.')
            result = {'data': [match, match], 'nextCursor': None}
    elif method == 'thread/start' and packet['params'].get('ephemeral'):
        params = packet['params']
        assert params['sandbox'] == 'read-only' and params['approvalPolicy'] == 'never'
        assert params['config']['features']['shell_tool'] is False
        assert params['config']['mcp_servers']['fixture_server']['enabled'] is False
        assert 'dynamicTools' not in params
        result = {'thread': {'id':title_helper,'ephemeral':True}}
        if Path('.fixture-route-result').is_file():
            assert params['modelProvider'] == 'fixture_ollama'
            assert params['model'] == 'fixture-model' and not params['allowFallbackModel']
            result.update(modelProvider='fixture_ollama', model='fixture-model')
    elif method == 'thread/start' and packet['params']['sandbox'] == 'read-only':
        params = packet['params']
        assert params['cwd'].startswith('/') and params['approvalPolicy'] == 'on-request'
        assert params['ephemeral'] is False and 'dynamicTools' not in params
        result = {'thread': {'id':'fixture-scheduled','cwd':params['cwd']}}
    elif method == 'thread/resume' and snapshot_view == 'sidebar-chat-loading' \
            and packet['params']['threadId'] == 'fixture-older':
        ready = Path('.fixture-sidebar-ready').is_file()
        release = Path('.fixture-sidebar-retry-respond' if ready else '.fixture-sidebar-first-respond')
        deadline = time.monotonic() + 8
        while not release.exists():
            assert time.monotonic() < deadline, 'Sidebar fixture did not release the history request'
            time.sleep(0.01)
        if ready:
            emit({'id': ident, 'result': {'thread': {'id': 'fixture-older'}}})
        else:
            emit({'id': ident, 'error': {'code': -32600, 'message': 'The saved chat history file is temporarily unavailable.'}})
        continue
    elif method == 'thread/resume' and Path('.fixture-route-result').is_file():
        params = packet['params']
        assert params['threadId'] == thread
        assert params['modelProvider'] == 'fixture_ollama' and params['cwd'] == os.getcwd()
        mode = Path('.fixture-route-result').read_text()
        result = {'thread': {'id': thread, 'cwd': os.getcwd(), 'ephemeral': False,
                             'modelProvider': 'fixture_ollama'},
                  'modelProvider': 'fixture_ollama'}
        if mode == 'changed-provider':
            result['modelProvider'] = 'openai'
        elif mode == 'missing-provider':
            del result['modelProvider']
        elif mode == 'inconsistent-provider':
            result['thread']['modelProvider'] = 'openai'
        elif mode == 'changed-workspace':
            result['thread']['cwd'] = str(Path.cwd().parent)
        elif mode == 'missing-workspace':
            del result['thread']['cwd']
    elif method == 'thread/resume' and packet['params'].get('threadId') == 'fixture-permission-profile':
        assert packet['params'] == {'threadId':'fixture-permission-profile','excludeTurns':True,
                                    'approvalPolicy':'on-request','permissions':'fixture-read'}
        with Path('.fixture-permission-resumes').open('a') as resumed:
            resumed.write('fixture-read\n')
        result = {'thread': {'id':'fixture-permission-profile','cwd':os.getcwd(),'ephemeral':False},
                  'activePermissionProfile':{'id':'fixture-read'}}
    elif method == 'thread/resume' and packet['params'].get('threadId') in ('fixture-agent-docs', 'fixture-agent-tests'):
        result = {'thread': {'id': packet['params']['threadId'], 'cwd': os.getcwd(), 'ephemeral': False}}
    elif method == 'thread/start' and owner_provider_switch.exists() and packet['params'].get('modelProvider') == 'openai':
        params = packet['params']
        assert params['cwd'] == os.getcwd() and params['allowProviderModelFallback'] is False
        result = {'modelProvider': 'openai', 'model': params['model'], 'thread': {
            'id': 'fixture-provider-switch', 'cwd': os.getcwd(), 'ephemeral': False, 'modelProvider': 'openai',
        }}
    elif method in ('thread/start', 'thread/resume'):
        assert packet['params']['approvalPolicy'] == 'on-request'
        assert packet['params']['sandbox'] == 'workspace-write'
        if method == 'thread/start':
            if owner_new_goal_fixture:
                assert packet['params']['ephemeral'] is False
                assert packet['params']['model'] in (None, 'fixture-model')
                assert not Path('.fixture-goal-created').exists()
                Path('.fixture-goal-created').write_text(packet['params']['model'] or 'default')
                emit({'id': ident, 'result': {
                    'thread': {'id': thread, 'cwd': os.getcwd(), 'ephemeral': False},
                    'model': packet['params']['model'] or 'fixture-model',
                }})
                continue
            if scoped_delegation_workspace is not None and packet['params'].get('allowFallbackModel') is False:
                assert packet['params']['cwd'] == scoped_delegation_workspace
                scoped_child_count += 1
                expected_model = None if scoped_child_count == 2 else 'fixture-model'
                assert packet['params']['model'] == expected_model
                child = f'fixture-scoped-child-{scoped_child_count}'
                emit({'id': ident, 'result': {'thread': {'id': child}, 'model': 'fixture-model'}})
                continue
            search_workspace = packet['params']['cwd']
            tools = packet['params']['dynamicTools']
            assert tools[0]['name'] == 'search_project_chats'
            assert tools[0]['type'] == 'function'
            assert tools[1]['name'] == 'read_project_chat'
            assert tools[2]['name'] == 'start_project_chat'
            if packet['params'].get('allowFallbackModel') is False:
                requested = packet['params']['model']
                if proposal_stage == 0:
                    assert requested == 'fixture-model'
                    emit({'id': ident, 'result': {'thread': {'id': 'fixture-provider-switch',
                         'cwd': search_workspace}, 'model': requested}})
                    continue
                assert requested == {1: 'fixture-missing', 2: 'fixture-model'}[proposal_stage]
                child = 'fixture-mismatch' if proposal_stage == 1 else 'fixture-delegated'
                emit({'id': ident, 'result': {'thread': {'id': child}, 'model': 'fixture-model'}})
                continue
        result = {'thread': {'id': packet['params'].get('threadId', thread)}}
        if result['thread']['id'] == 'fixture-provider-state':
            result['thread']['status'] = {'type':'active','activeFlags':['waitingOnUserInput']}
        if result['thread']['id'] == attribution_thread:
            result.update(model='gpt-6.1-sol', reasoningEffort='medium')
        if method == 'thread/resume' and result['thread']['id'] == 'fixture-older' and archive_goal_waiting:
            archive_goal_waiting = False
            emit({'id': ident, 'result': result})
            first = 'goal-recovery-1'
            event('turn/started', archive_thread, turn={'id': first})
            prompt = {'type': 'userMessage', 'id': 'goal-input-1', 'content': [
                {'type': 'text', 'text': 'Original unattended goal input.'},
                {'type': 'localImage', 'path': os.path.abspath('goal.png')},
            ]}
            tool = {'type': 'commandExecution', 'id': 'goal-tool-1', 'command': 'pwd',
                    'status': 'completed', 'aggregatedOutput': 'Original unattended tool output.'}
            reply = {'type': 'agentMessage', 'id': 'goal-result-1', 'text': 'First unattended goal reply.'}
            event('item/started', archive_thread, turnId=first, item=prompt)
            event('item/started', archive_thread, turnId=first, item=tool)
            event('item/completed', archive_thread, turnId=first, item=prompt)
            event('item/completed', archive_thread, turnId=first, item=tool)
            event('item/completed', archive_thread, turnId=first, item=tool)
            event('item/completed', archive_thread, turnId=first, item=reply)
            event('item/completed', archive_thread, turnId='irrelevant-turn',
                  item={'type': 'agentMessage', 'id': 'irrelevant-result', 'text': 'Wrong turn.'})
            event('turn/completed', archive_thread, turn={'id': first, 'status': 'completed', 'items': [],
                                                         'itemsView': 'notLoaded'})
            # Codex immediately starts the next goal turn and no longer returns
            # the first continuation's full items or any of the pre-goal turns.
            archive_goal_rewritten.write_text('compacted')
            second = 'goal-recovery-2'
            event('turn/started', archive_thread, turn={'id': second})
            event('item/completed', archive_thread, turnId=second,
                  item={'type': 'contextCompaction', 'id': 'goal-context-2'})
            goal['status'] = 'complete'
            event('thread/goal/updated', archive_thread, goal=goal)
            event('turn/completed', archive_thread,
                  turn={'id': second, 'status': 'completed', 'itemsView': 'full', 'items': [
                      {'type': 'agentMessage', 'id': 'goal-result-2', 'text': 'Second unattended goal reply.'},
                  ]})
            continue
        if method == 'thread/resume' and result['thread']['id'] == 'fixture-older' and goal_continuing:
            assert not released_background
            emit({'id':ident,'result':result})
            event('turn/started',turn={'id':'goal-turn-2'})
            goal['status']='complete'
            goal['tokensUsed']=74
            event('thread/goal/updated',goal=goal)
            event('turn/completed',turn={'id':'goal-turn-2','status':'completed'})
            goal_continuing = False
            continue
        if method == 'thread/resume' and result['thread']['id'] == 'fixture-older' and search_turn:
            emit({'id': ident, 'result': result})
            tool = {'tool': 'search_project_chats', 'namespace': None, 'threadId': thread,
                    'callId': 'search-call', 'arguments': {'query': 'fixture build'}}
            emit({'id': 'inactive-search', 'method': 'item/tool/call',
                  'params': {**tool, 'turnId': 'inactive-turn'}})
            emit({'id': 'unavailable-desktop-tool', 'method': 'item/tool/call',
                  'params': {**tool, 'tool': 'observe_window', 'callId': 'observe-call',
                             'turnId': search_turn, 'arguments': {}}})
            emit({'id': 'unavailable-namespaced-tool', 'method': 'item/tool/call',
                  'params': {**tool, 'namespace': 'desktop', 'callId': 'desktop-search-call',
                             'turnId': search_turn}})
            emit({'id': 'fixture-search', 'method': 'item/tool/call',
                  'params': {**tool, 'turnId': search_turn}})
            continue
    elif method == 'thread/name/set':
        if packet['params']['threadId'] == 'fixture-delegated' or packet['params']['threadId'].startswith('fixture-scoped-child-'):
            assert packet['params']['name'] == 'Delegated fixture'
        else:
            assert packet['params']['threadId'] == thread
            title = packet['params']['name']
        result = {}
    elif method == 'thread/archive':
        target = packet['params']['threadId']
        assert target in (thread, linked_sidebar_thread)
        if target == linked_sidebar_thread:
            linked_sidebar_archived = True
        else:
            archived = True
        result = {}
    elif method == 'thread/unarchive':
        target = packet['params']['threadId']
        assert target in (thread, linked_sidebar_thread)
        if target == linked_sidebar_thread:
            linked_sidebar_archived = False
        else:
            archived = False
        result = {'thread': {'id': target}}
    elif method == 'thread/fork':
        assert packet['params']['threadId'] == thread
        assert packet['params']['excludeTurns']
        if composer_edit_fixture:
            assert packet['params']['cwd'] == os.getcwd()
            turn_id = packet['params']['beforeTurnId']
            if turn_id != 'edit-target-turn':
                emit({'id': ident, 'error': {'code': -32602, 'message': 'The turn is outside this chat.'}})
                continue
            edit_forks += 1
            Path('.fixture-edit-forks').write_text(str(edit_forks))
            result = {'thread': {'id': 'fixture-edit-fork', 'cwd': os.getcwd(),
                                 'ephemeral': False, 'forkedFromId': thread}}
            if Path('.fixture-edit-profile').exists():
                assert packet['params']['permissions'] == 'fixture-read'
                assert 'sandbox' not in packet['params']
                result['activePermissionProfile'] = {'id': 'fixture-read'}
            emit({'id': ident, 'result': result})
            continue
        result = {'thread': {'id': 'fixture-fork'}}
        if owner_organize_fixture:
            fork = f'fixture-fork-{len(owner_forks) + 1}'
            owner_forks.append((fork, f'Fork of {title}'))
            Path('.fixture-fork-count').write_text(str(len(owner_forks)))
            result = {'thread': {'id': fork, 'cwd': os.getcwd(), 'ephemeral': False}}
    elif method == 'thread/delete':
        target = packet['params']['threadId']
        if owner_organize_fixture and target == thread and owner_forks:
            emit({'id': ident, 'error': {'code': -32600, 'message': 'Forked history still references this thread.'}})
            continue
        if owner_organize_fixture and target != thread:
            assert any(id == target for id, _ in owner_forks)
            owner_forks = [(id, name) for id, name in owner_forks if id != target]
        else:
            assert target == thread
            deleted = True
        result = {}
    elif method == 'thread/read':
        target = packet['params']['threadId']
        assert packet['params'] == {'threadId':target, 'includeTurns':False}
        if linked_sidebar_thread and target == missing_linked_sidebar_thread:
            emit({'id': ident, 'error': {'code': -32600, 'message': 'Fixture chat was removed'}})
            continue
        if target == thread and Path('.fixture-route-result').is_file():
            emit({'id': ident, 'result': {'thread': {'id': target, 'cwd': os.getcwd(),
                  'ephemeral': False, 'modelProvider': 'fixture_ollama', 'model': 'fixture-model'}}})
            continue
        if owner_provider_switch.exists() and target in (thread, 'fixture-provider-switch'):
            row = {'id': target, 'cwd': os.getcwd(), 'ephemeral': False, 'modelProvider': 'openai'}
            if owner_provider_switch.read_text() == 'busy':
                row['status'] = {'type': 'active'}
            emit({'id': ident, 'result': {'thread': row}})
            continue
        if all_project_chats and target.startswith(('studio-', 'lab-')):
            project = Path.cwd().parent / target.split('-', 1)[0]
            emit({'id': ident, 'result': {'thread': {'id': target, 'cwd': str(project), 'ephemeral': False}}})
            continue
        if target == thread and Path('.phone-skill-fixture').exists():
            cwd = Path.cwd().parent if Path('.phone-skill-moved').exists() else Path.cwd()
            if Path('.phone-skill-removed').exists():
                emit({'id':ident,'error':{'code':-32600,'message':'Fixture chat was removed'}})
                continue
            result = {'thread':{'id':target,'cwd':str(cwd),'ephemeral':False,
                                'status':{'type':'active' if target in active else 'idle'}}}
            emit({'id':ident,'result':result})
            continue
        if owner_new_goal_fixture and target == thread and owner_goal_stage == 0:
            emit({'id': ident, 'error': {'code': -32600, 'message': 'No saved turns yet'}})
            continue
        if target in ('fixture-agent-docs', 'fixture-agent-tests', 'fixture-agent-unrelated', 'fixture-agent-foreign'):
            cwd = Path.cwd().parent if target == 'fixture-agent-foreign' else Path.cwd()
            result = {'thread': {
                'id': target, 'parentThreadId': 'fixture-older' if target == 'fixture-agent-unrelated' else thread,
                'cwd': str(cwd), 'ephemeral': False, 'name': target.removeprefix('fixture-agent-'),
            }}
        elif target in ('native-child-approved', 'native-child-foreign', 'native-child-fast'):
            cwd = Path.cwd().parent if target == 'native-child-foreign' else Path.cwd()
            result = {'thread': {'id': target, 'parentThreadId': thread, 'cwd': str(cwd), 'ephemeral': False}}
        elif target == 'fixture-project-authorization':
            Path('.fixture-authorization-read').touch()
            deadline = time.monotonic() + 8
            while not Path('.fixture-authorization-resume').exists():
                assert time.monotonic() < deadline, 'workspace review fixture timed out'
                time.sleep(0.01)
            result = {'thread': {'id': target, 'cwd': os.getcwd(), 'ephemeral': False}}
        elif (owner_history_fixture or owner_quote_fixture or owner_organize_fixture) and target == 'owner-foreign-thread':
            result = {'thread': {'id':target, 'cwd':str(Path.cwd().parent / 'other'), 'ephemeral':False}}
        elif composer_edit_fixture and target == 'fixture-edit-fork':
            result = {'thread': {'id': target, 'cwd': os.getcwd(), 'ephemeral': False}}
        elif (owner_sidebar_fixture and target in sidebar_names) or target == linked_sidebar_thread:
            result = {'thread': {'id': target, 'cwd': os.getcwd(), 'ephemeral': False}}
        elif owner_organize_fixture and any(target == id for id, _ in owner_forks):
            result = {'thread': {'id':target,'cwd':os.getcwd(),'ephemeral':False}}
        elif target in ('fixture-permission-profile', 'fixture-foreign-profile', 'fixture-active-profile'):
            cwd = Path.cwd().parent if target == 'fixture-foreign-profile' else Path.cwd()
            result = {'thread': {'id':target,'cwd':str(cwd),'ephemeral':False,
                                 'status':{'type':'active' if target == 'fixture-active-profile' else 'idle'}}}
        elif target == 'workspace-match' or (owner_history_fixture and target == 'fixture-large-history') \
                or (composer_speed_fixture and target == 'fixture-older'):
            result = {'thread': {'id':target, 'cwd': search_workspace or os.getcwd(), 'name':'Build notes', 'ephemeral':False}}
        elif target == archive_thread:
            result = {'thread': {'id':target, 'cwd':os.getcwd(), 'ephemeral':not owner_history_fixture}}
        else:
            assert target in (thread, 'fixture-context')
            result = {'thread': {'id':target,'cwd':search_workspace or os.getcwd(),'name':title,'ephemeral':False if target == thread else True}}
    elif method == 'command/exec':
        params = packet['params']
        assert params['command'] == ['/bin/zsh','-f','-i'] and params['tty']
        assert params['streamStdin'] and params['streamStdoutStderr']
        shell_id = params['processId']
        if shell_id == 'terminal-fixture':
            assert params['size'] == {'rows':23, 'cols':79}
            assert params['env']['TERM'] == 'xterm-256color'
        assert shell_id not in shells
        shells[shell_id] = ident
        emit({'method':'command/exec/outputDelta','params':{
            'processId':shell_id,'stream':'stdout','deltaBase64':'c2hlbGw+IA==','capReached':False}})
        continue
    elif method == 'command/exec/resize':
        shell_id = packet['params']['processId']
        assert shell_id in shells
        if not visual_demo:
            assert packet['params'] == {'processId':shell_id,'size':{'rows':20,'cols':70}}
        if shell_id == 'keyboard-first':
            assert deferred_keyboard_write is None
            emit({'method':'command/exec/outputDelta','params':{
                'processId':shell_id,'stream':'stdout','deltaBase64':'cmVzaXplZA==','capReached':False}})
        result = {}
    elif method == 'command/exec/write':
        shell_id = packet['params']['processId']
        assert shell_id in shells
        data = base64.b64decode(packet['params']['deltaBase64'], validate=True)
        if shell_id == 'keyboard-first':
            assert deferred_keyboard_write is None, 'overlapping requests to one PTY'
            if data == b'first':
                deferred_keyboard_write = ident
                continue
            delta = packet['params']['deltaBase64']
        else:
            assert data == b'pwd\n'
            delta = 'L2ZpeHR1cmU='
        emit({'method':'command/exec/outputDelta','params':{
            'processId':shell_id,'stream':'stdout','deltaBase64':delta,'capReached':False}})
        if shell_id == 'keyboard-second':
            assert deferred_keyboard_write is not None
            emit({'id':deferred_keyboard_write,'result':{}})
            deferred_keyboard_write = None
        result = {}
    elif method == 'command/exec/terminate':
        shell_id = packet['params']['processId']
        assert packet['params'] == {'processId':shell_id}
        emit({'id': shells.pop(shell_id),'result':{'exitCode':0,'stdout':'','stderr':''}})
        result = {}
    elif method == 'skills/list':
        params = packet['params']
        assert len(params['cwds']) == 1
        skills = [
            {'name':'fixture-skill','description':'Verify setup','scope':'repo',
             'path':'/fixture/skills/fixture-skill/SKILL.md',
             'dependencies':{'tools':[{'type':'mcp','value':'archive',
                                       'url':'https://example.invalid/mcp/archive'}]}},
            {'name':'disabled-skill','description':'Check shared notes','scope':'user',
             'path':'/fixture/skills/disabled-skill/SKILL.md',
             'dependencies':{'tools':[{'type':'mcp','value':'notes'}]}},
        ]
        for skill in skills:
            skill['enabled'] = fixture_skills[skill['path']]
        schedule_skill = Path(params['cwds'][0]) / 'schedule-skill/SKILL.md'
        if schedule_skill.is_file():
            skills.append({'name':'schedule-skill','description':'Read fixture archive entries',
                           'scope':'repo','path':str(schedule_skill),'enabled':True,
                           'dependencies':{'tools':[{'type':'mcp','value':'fixture_archive',
                                                     'url':'https://example.invalid/mcp/archive',
                                                     'description':'Read a test archive entry'}]}})
        if os.environ.get('CODEX_CLIENT_SNAPSHOT_VIEW') == 'popup-skills-markdown':
            skills[0]['description'] = 'Verify **setup** with the [guide](https://example.invalid/skills).\n\nRun `cargo check`.'
            skills.append({
                'name': 'fixture-skill', 'path': '/fixture/shared/fixture-skill/SKILL.md',
                'scope': 'user', 'description': 'Shared copy of the fixture skill.', 'enabled': True,
            })
        result = {'data': [{'cwd':params['cwds'][0],'skills':skills,'errors':[]}]}
    elif method == 'app/list':
        result = {'data': [
            {'name':'Notes *fixture*','description':'Read **project notes** using the [guide](https://example.invalid/notes).'},
            {'name':'Workspace tasks','description':'Use `today` to see open tasks.'},
        ]}
    elif method == 'mcpServerStatus/list':
        selected = packet['params']['threadId']
        assert selected in (None, 'fixture-thread')
        assert packet['params'] == {'threadId': selected, 'limit': 30, 'detail': 'toolsAndAuthOnly'}
        mcp_mode = Path('.fixture-mcp-status')
        if mcp_mode.is_file():
            emit({'id': ident, 'result': {'data': 'invalid'}})
            continue
        result = {'data': [
            {'name': 'Fixture notes', 'runtimeStatus': 'connected' if selected else None,
             'authStatus': 'unsupported', 'tools': {'read_note': {'description': 'fixture-private-schema'}}},
            {'name': 'Fixture remote calendar', 'runtimeStatus': 'authenticationRequired' if selected else None,
             'authStatus': 'notLoggedIn', 'httpOrigin': 'https://fixture-private-origin.invalid',
             'toolsError': 'fixture-private-error', 'tools': {}},
        ], 'nextCursor': None}
    elif method == 'skills/config/write':
        params = packet['params']
        assert set(params) == {'path', 'enabled'}
        assert params['path'] in fixture_skills and isinstance(params['enabled'], bool)
        fixture_skills[params['path']] = params['enabled']
        result = {'effectiveEnabled': fixture_skills[params['path']]}
    elif method == 'permissionProfile/list':
        assert packet['params'] == {'cwd':os.getcwd()}
        catalog_mode = Path('.fixture-permission-catalog')
        mode = catalog_mode.read_text() if catalog_mode.exists() else 'available'
        result = {'data': [
            {'id':'fixture-read','allowed':mode != 'restricted','description':'Read-only access for the fixture'},
            {'id':'fixture-write','allowed':False,'description':None},
        ], 'nextCursor':None}
        if mode == 'malformed':
            result['data'][0].pop('allowed')
    elif method == 'thread/settings/update':
        assert packet['params'] == {'threadId':'fixture-permission-profile','permissions':'fixture-read'}
        with Path('.fixture-permission-updates').open('a') as updates:
            updates.write('fixture-read\n')
        result = {}
    elif method == 'configRequirements/read':
        assert packet['params'] == {}
        if Path('.project-settings-fixture').is_file():
            emit({'id':ident,'result':{'requirements':{'allowedWebSearchModes':['cached']}}})
            continue
        policy_fixture = Path('.fixture-managed-policy')
        mode = policy_fixture.read_text() if policy_fixture.exists() else 'none'
        if mode == 'error':
            emit({'id': ident, 'error': {'code': -32603, 'message': 'fixture-policy-secret'}})
            continue
        if mode == 'malformed':
            result = {'requirements': 'fixture-policy-secret'}
        elif mode == 'configured':
            result = {'requirements': {
                'allowedApprovalPolicies': ['on-request', 'never'],
                'allowedApprovalsReviewers': ['user'],
                'allowedSandboxModes': ['read-only', 'workspace-write'],
                'allowedLoginMethods': [],
                'defaultPermissions': 'fixture-read',
                'allowedPermissionProfiles': {'fixture-read': True, 'fixture-write': False},
                'allowRemoteControl': False,
                'featureRequirements': {'fast_mode': False},
                'additionalDeveloperInstructions': 'fixture-policy-secret',
                'modelProviders': {'fixture': {'api_key': 'fixture-policy-secret'}},
            }}
        else:
            result = {'requirements': None}
    elif method == 'config/mcpServer/reload' and Path('.project-settings-fixture').is_file():
        with Path('.project-mcp-reloads').open('a') as log:
            log.write('reload\n')
        if Path('.project-settings-fixture').read_text() == 'mcp-reload-error':
            emit({'id': ident, 'error': {'code': -32603, 'message': 'fixture-credential'}})
            continue
        result = {}
    elif method == 'config/read':
        params = packet['params']
        project_settings = Path('.project-settings-fixture')
        if project_settings.is_file():
            import tomllib
            assert set(params) == {'cwd', 'includeLayers'} and params['cwd'] == os.getcwd()
            mode = project_settings.read_text()
            config = {'model':'user-default','web_search':'cached','model_auto_compact_token_limit':64000,
                      'projects':{params['cwd']:{'trust_level':'untrusted' if mode == 'untrusted' else 'trusted'}},
                      'mcp_servers': {'fixture_archive': {'url':'https://example.invalid/mcp', 'enabled':True,
                                                           'bearer_token_env_var':'fixture-credential'}}}
            folder = Path(params['cwd'])/'.codex'
            layers = []
            if folder.is_dir():
                layers.append({'name':{'type':'project','dotCodexFolder':str(folder)},'disabledReason':'Project is not trusted' if mode == 'untrusted' else None})
                if mode != 'untrusted' and (folder/'config.toml').is_file():
                    with (folder/'config.toml').open('rb') as file:
                        local = tomllib.load(file)
                    for name, server in local.pop('mcp_servers', {}).items():
                        config['mcp_servers'].setdefault(name, {}).update(server)
                    config.update(local)
            if mode == 'shadowed':
                config['model'] = 'higher-precedence-model'
            if mode == 'mcp-shadowed':
                config['mcp_servers']['fixture_archive']['enabled'] = True
            if mode == 'mcp-setup-shadowed' and 'workspace_unverified' in config['mcp_servers']:
                config['mcp_servers']['workspace_unverified']['enabled'] = False
            emit({'id':ident,'result':{'config':config, 'layers':layers if params['includeLayers'] else None}})
            continue
        assert set(params) == {'cwd', 'includeLayers'} and params['includeLayers'] is False
        project = os.path.basename(params['cwd'])
        config = {'model': 'fixture-model', 'api_key': 'fixture-secret',
                  'approval_policy': 'on-request', 'mcp_servers': {
                      'fixture_server': {},
                      'fixture_archive': {'url': 'https://example.invalid/mcp/archive', 'enabled': True}
                  }}
        if owner_provider_switch.exists():
            config['chatgpt_base_url'] = 'https://chatgpt.com/backend-api'
        if Path('.phone-skill-binding').is_file():
            config['mcp_servers']['fixture_archive']['http_headers'] = {'Fixture-Binding':'updated'}
        effective_settings_fixture = Path(params['cwd']) / '.fixture-effective-settings'
        if effective_settings_fixture.exists():
            behavior = effective_settings_fixture.read_text()
            if behavior == 'error':
                emit({'id': ident, 'error': {'code': -32603, 'message': 'fixture-secret'}})
                continue
            if behavior == 'malformed':
                emit({'id': ident, 'result': {'config': 'fixture-secret'}})
                continue
        if project == 'compaction-stale':
            deferred_compaction = ident
            continue
        if project in ('compaction-error', 'skill-settings-error'):
            emit({'id': ident, 'error': {'code': -32603, 'message': 'fixture-config-error'}})
            continue
        if project == 'compaction-default':
            emit({'id': ident, 'result': {'config': config}})
            if deferred_compaction is not None:
                emit({'id': deferred_compaction, 'result': {'config': {
                    'model_auto_compact_token_limit': 99999,
                }}})
                deferred_compaction = None
            continue
        config['model_auto_compact_token_limit'] = {
            'compaction-malformed': 'fixture-bad-value',
            'compaction-zero': 0,
            'compaction-negative': -42000,
        }.get(project, 42000)
        result = {'config': config}
    elif method == 'thread/goal/get':
        if composer_edit_fixture or all_project_chats or packet['params']['threadId'] == linked_sidebar_thread:
            emit({'id': ident, 'result': {'goal': None}})
            continue
        if owner_provider_switch.exists() and packet['params']['threadId'] == 'fixture-provider-switch':
            emit({'id': ident, 'result': {'goal': None}})
            continue
        if owner_sidebar_fixture and packet['params']['threadId'] in sidebar_names:
            emit({'id': ident, 'result': {'goal': None}})
            continue
        if owner_organize_fixture and any(packet['params']['threadId'] == id for id, _ in owner_forks):
            emit({'id':ident,'result':{'goal':None}})
            continue
        if composer_speed_fixture and packet['params']['threadId'] == 'fixture-older':
            emit({'id':ident,'result':{'goal':None}})
            continue
        assert packet['params']['threadId'] in (thread, attribution_thread, 'workspace-match', archive_thread, 'fixture-permission-profile')
        if packet['params']['threadId'] == archive_thread and archive_goal_reattach.exists() and not archive_goal_rewritten.exists():
            goal = {'threadId':archive_thread,'objective':'Restore an existing unattended goal.',
                    'status':'active','tokensUsed':0,'tokenBudget':None,'createdAt':1}
            archive_goal_waiting = True
        if owner_new_goal_fixture and goal and packet['params']['threadId'] == thread:
            if Path('.fixture-goal-next').exists() and owner_goal_stage == 0:
                owner_goal_stage = 1
                event('turn/started', turn={'id':'owner-goal-1'})
            elif Path('.fixture-goal-finish-first').exists() and owner_goal_stage == 1:
                owner_goal_stage = 2
                event('turn/completed', turn={'id':'owner-goal-1','status':'completed'})
                event('turn/started', turn={'id':'owner-goal-2'})
            elif Path('.fixture-goal-finish-second').exists() and owner_goal_stage == 2:
                owner_goal_stage = 3
                goal.update(status='complete', tokensUsed=74)
                event('thread/goal/updated', goal=goal)
                event('turn/completed', turn={'id':'owner-goal-2','status':'completed'})
        result = {'goal':goal if goal and goal['threadId'] == packet['params']['threadId'] else None}
    elif method == 'thread/goal/set':
        params = packet['params']
        if params['threadId'] == archive_thread and params.get('objective') == 'Preserve unattended goal history.':
            assert params['origin'] == 'user' and params['status'] == 'active'
            goal = {'threadId': archive_thread, 'objective': params['objective'], 'status': 'active',
                    'tokensUsed': 0, 'tokenBudget': None, 'createdAt': 1}
            archive_goal_waiting = True
            emit({'id': ident, 'result': {'goal': goal}})
            continue
        assert params['threadId'] == thread and params['origin'] == 'user'
        if goal is None or ('objective' in params and goal['objective'] != params['objective']):
            goal_generation += 1
            goal = {'threadId':thread,'objective':params['objective'],'status':'active','tokensUsed':8,'createdAt':goal_generation}
        if 'tokenBudget' in params:
            goal['tokenBudget'] = params['tokenBudget']
        if params.get('status'):
            goal['status'] = params['status']
        if guard_fixture and params.get('objective') == 'Run the guard goal fixture.':
            emit({'id': ident, 'result': {'goal': goal}})
            event('turn/started', turn={'id': 'guard-goal-continuation'})
            guard_approval('goal', 'guard-goal-continuation')
            continue
        if params.get('objective','').startswith('Finish the disposable goal.'):
            assert params['status']=='active'
            assert params['objective'].endswith('Both fixture checks pass.')
            emit({'id':ident,'result':{'goal':goal}})
            event('turn/started',turn={'id':'goal-turn-1'})
            event('turn/completed',turn={'id':'goal-turn-1','status':'completed'})
            goal_continuing=True
            continue
        result = {'goal':goal}
    elif method == 'thread/goal/clear':
        assert packet['params'] == {'threadId':thread,'origin':'user'}
        goal = None
        result = {'cleared':True}
    elif method == 'thread/queue/add':
        params = packet['params']
        if Path('.phone-skill-fixture').exists() and params['input'][0]['text'].startswith('Phone skill queue.'):
            assert params['threadId'] == thread and thread in active
            with Path('phone-skill-audit.jsonl').open('a') as log:
                log.write(json.dumps({'method':method,'text':params['input'][0]['text']}) + '\n')
            entry = {'id':params['clientUserMessageId'],'input':params['input']}
            queued.append(entry)
            emit({'id':ident,'result':{'queuedSubmission':entry}})
            continue
        if owner_queue_fixture and params['input'][0].get('text', '').startswith('Queue for owner:'):
            assert params['threadId'] == thread and thread in active
            entry = {'id':params['clientUserMessageId'], 'input':params['input']}
            queued.append(entry)
            emit({'id':ident, 'result':{'queuedSubmission':entry}})
            event('thread/queue/changed', thread_id=thread)
            continue
        if pending_auto_queue and params['input'] == [{'type':'text','text':'Queue at the compaction boundary.'}]:
            target, finishing = pending_auto_queue
            assert params['threadId'] == target
            pending_auto_queue = None
            entry = {'id':'auto-queued', 'input':params['input']}
            queued.append(entry)
            context_usage(target, 80000, 100000, finishing)
            event('turn/completed', target, turn={'id':finishing, 'status':'completed'})
            emit({'id':ident, 'result':{'queuedSubmission':entry}})
            continue
        if params['input'] == [{'type':'text','text':'Review the queued fixture next.'}]:
            assert params['threadId'] == thread and not queued
            with Path('owner-fixture.log').open('a') as log:
                log.write('queue\n')
            entry = {'id':'owner-queued', 'input':params['input']}
            queued.append(entry)
            emit({'id':ident, 'result':{'queuedSubmission':entry}})
            event('thread/queue/changed', thread_id=thread)
            continue
        assert params['threadId'] == thread and params['clientUserMessageId'] == 'fixture-message-1'
        assert [item['type'] for item in params['input']] == ['text','localImage','mention']
        assert params['input'][0]['text'].endswith(with_notes(''))
        assert params['input'][1]['path'].endswith('/fixture.png')
        assert params['input'][2]['name'] == 'notes.txt'
        entry = {'id':'fixture-queue-1','clientUserMessageId':params['clientUserMessageId'],'input':params['input']}
        queued.append(entry)
        result = {'queuedSubmission':entry}
    elif method == 'thread/queue/list':
        params = packet['params']
        if params['threadId'] == 'fixture-provider-state':
            assert 'limit' not in params
            if params.get('cursor') is None:
                queue_reads += 1
                if queue_reads == 1:
                    event('thread/queue/changed', thread_id=params['threadId'])
                    emit({'id':ident,'result':{'data':[{'id':'superseded-item'}]}})
                    continue
                if queue_reads == 3:
                    emit({'id':ident,'error':{'code':-32000,'message':'Provider queue unavailable'}})
                    continue
                indices, cursor = range(10), 'fixture-queue-next'
            else:
                assert params['cursor'] == 'fixture-queue-next'
                indices, cursor = range(9, 15), None
            result = {'data':[{'id':f'provider-item-{i}'} for i in indices], 'nextCursor':cursor}
        else:
            result = {'data': queued}
    elif method == 'thread/queue/delete':
        params = packet['params']
        target = params['queuedSubmissionId']
        assert params['threadId'] == thread
        if not owner_queue_fixture:
            assert target == 'fixture-queue-1' and len(queued) == 1
        before = len(queued)
        queued[:] = [entry for entry in queued if entry['id'] != target]
        result = {'deleted':len(queued) < before}
        if owner_queue_fixture:
            with Path('owner-queue.log').open('a') as log:
                print('remove', target, file=log)
    elif method == 'thread/queue/start':
        params = packet['params']
        target = params['queuedSubmissionId']
        assert params['threadId'] == thread and not active and len(queued) == 1
        if owner_queue_fixture:
            assert owner_queue_loaded, 'the owner must resume the selected chat before Run'
        if not owner_queue_fixture:
            assert target == 'fixture-queue-1'
        entry = queued[0]
        assert entry['id'] == target
        if owner_queue_fixture and Path('.fixture-unrelated-queue-turn').exists():
            Path('.fixture-unrelated-queue-turn').unlink()
            unrelated = {'id':'unrelated-queue-turn', 'status':'completed'}
            event('turn/started', turn={'id':unrelated['id']})
            emit({'id':ident, 'error':{'code':-32000, 'message':'Queue item was not started'}})
            event('turn/completed', turn=unrelated)
            continue
        queued.clear()
        if owner_queue_fixture:
            with Path('owner-queue.log').open('a') as log:
                print('run', target, file=log)
        queue_turn = 'fixture-queued-turn'
        if owner_queue_fixture:
            owner_queue_history.append({'id':queue_turn, 'items':[
                {'type':'userMessage', 'id':'queue-user', 'content':entry['input']},
                {'type':'agentMessage', 'id':'queue-reply', 'text':'I ran the queued follow-up.'},
            ]})
        event('turn/started',turn={'id':queue_turn})
        emit({'id':ident,'result':{'turn':{'id':queue_turn}}})
        event('item/completed',turnId=queue_turn,item={'type':'userMessage','content':entry['input']})
        if guard_fixture:
            guard_approval('queue', queue_turn)
            continue
        event('item/agentMessage/delta',turnId=queue_turn,delta='I ran the queued follow-up.')
        event('turn/completed',turn={'id':queue_turn,'status':'completed'})
        if owner_queue_fixture:
            event('thread/queue/changed', thread_id=thread)
        continue
    elif method == 'turn/steer':
        params = packet['params']
        assert params['expectedTurnId'] == active[thread]
        if Path('.phone-skill-fixture').exists() and params['input'][0]['text'].startswith('Phone skill steer.'):
            with Path('phone-skill-audit.jsonl').open('a') as log:
                log.write(json.dumps({'method':method,'text':params['input'][0]['text']}) + '\n')
            steered = active.pop(thread)
            emit({'id':ident,'result':{'turnId':steered}})
            event('turn/completed',turn={'id':steered,'status':'completed'})
            continue
        assert params['input'][0]['text'] == 'Steer the original turn.'
        steered = active.pop(thread)
        emit({'id':ident,'result':{'turnId':steered}})
        event('turn/completed',turn={'id':steered,'status':'completed'})
        continue
    elif method == 'thread/compact/start':
        compact_thread = packet['params']['threadId']
        if os.getenv('KRAKEN_OWNER_COMPACT_ERROR') == '1':
            emit({'id': ident, 'error': {'code': -32603, 'message': 'Fixture refused compaction'}})
            continue
        if compact_thread == archive_thread:
            stage = archive_stage() + 1
            archive_stage_file.write_text(str(stage))
            compact_turn = {'id': f'archive-compaction-{stage}'}
            emit({'id': ident, 'result': {}})
            event('turn/started', compact_thread, turn=compact_turn)
            event('item/completed', compact_thread, turnId=compact_turn['id'],
                  item={'type': 'contextCompaction', 'id': 'compacted'})
            event('turn/completed', compact_thread, turn={**compact_turn, 'status': 'completed'})
            continue
        assert compact_thread in (thread, 'fixture-context')
        compact_count += 1
        if compact_count == 3:
            emit({'id':ident,'error':{'code':-32603,'message':'Compaction unavailable in fixture'}})
            continue
        compact_turn = {'id': f'compact-{compact_count}'}
        if compact_count == 1:
            emit({'id':ident,'result':{}})
        event('turn/started',compact_thread,turn=compact_turn)
        event('item/completed',compact_thread,turnId=compact_turn['id'],item={'type':'contextCompaction','id':'compacted'})
        if guard_fixture:
            guard_approval('compaction', compact_turn['id'])
            continue
        if compact_thread == 'fixture-context':
            context_usage(compact_thread, 12280, 128000, compact_turn['id'])
        if auto_compaction_fixture:
            context_usage(compact_thread, 70000, 100000, compact_turn['id'])
        event('turn/completed',compact_thread,turn={**compact_turn,'status':'completed'})
        if compact_count == 2:
            emit({'id':ident,'result':{}})
        continue
    elif method == 'review/start':
        assert packet['params']['threadId'] == thread
        assert packet['params']['target'] in [
            {'type':'uncommittedChanges'},
            {'type':'baseBranch','branch':'origin/main'},
            {'type':'commit','sha':'fedcba9'},
            {'type':'custom','instructions':'Review the fixture handoff.'},
        ]
        review_count += 1
        review_turn = f'fixture-review-turn-{review_count}'
        event('turn/started',turn={'id':review_turn})
        emit({'id':ident,'result':{'turn':{'id':review_turn},'reviewThreadId':thread}})
        event('item/completed',turnId=review_turn,item={'type':'exitedReviewMode','review':'Fixture review finished.'})
        if review_count % 2 == 0:
            event('item/completed',turnId=review_turn,item={
                'type':'agentMessage','id':f'{review_turn}-report','text':'Fixture review finished.',
            })
        event('turn/completed',turn={'id':review_turn,'status':'completed'})
        continue
    elif method == 'thread/turns/list':
        if owner_provider_switch.exists() and packet['params']['threadId'] == 'fixture-provider-switch':
            result = {'data': [{'id': 'provider-switch-turn', 'status': 'completed', 'items': [
                {'type': 'userMessage', 'content': [{'type': 'text', 'text': 'Continue on Codex.'}]},
                {'type': 'agentMessage', 'text': 'Codex picked up the conversation.'},
            ]}]}
            emit({'id': ident, 'result': result})
            continue
        if all_project_chats:
            target = packet['params']['threadId']
            reply = {'type': 'agentMessage', 'id': 'saved-response', 'text': f'Saved response for {target}.'}
            emit({'id': ident, 'result': {'data': [{'id': 'saved-turn', 'status': 'completed', 'items': [reply]}]}})
            continue
        if composer_edit_fixture:
            data = edit_history(packet['params']['threadId'])
            emit({'id': ident, 'result': {'data': data}})
            continue
        if owner_sidebar_fixture and packet['params']['threadId'] in sidebar_names:
            target = packet['params']['threadId']
            turns = [sidebar_history[target]] if target in sidebar_history else []
            emit({'id': ident, 'result': {'data': turns}})
            continue
        if composer_retry_fixture and len(composer_retry_requests) == 2:
            result = {'data': [{'id': 'fixture-edited-turn', 'status': 'completed', 'items': [
                {'type': 'userMessage', 'id': 'fixture-edited-prompt',
                 'content': composer_retry_requests[1]},
                {'type': 'agentMessage', 'id': 'fixture-edited-reply',
                 'text': 'The edited draft was accepted.'},
            ]}], 'nextCursor': None}
            emit({'id': ident, 'result': result})
            continue
        if owner_queue_history and packet['params']['threadId'] == thread:
            original = {'id':'pre-queue-turn', 'items':[
                {'type':'userMessage', 'id':'pre-queue-user',
                 'content':[{'type':'text', 'text':'Verify the local App Server connection.'}]},
                {'type':'agentMessage', 'id':'pre-queue-assistant',
                 'text':'The test session resumed. History and streaming are handled through the private App Server connection.'},
            ]}
            emit({'id':ident, 'result':{'nextCursor':None, 'data':[*reversed(owner_queue_history), original]}})
            continue
        if packet['params']['threadId'] in ('fixture-agent-docs', 'fixture-agent-tests'):
            name = packet['params']['threadId'].removeprefix('fixture-agent-')
            result = {'data': [{'id': name, 'items': [
                {'type': 'agentMessage', 'id': 'result', 'text': f'Saved {name} result.'},
            ]}]}
            emit({'id': ident, 'result': result})
            continue
        if native_agent_items and packet['params']['threadId'] == thread:
            emit({'id': ident, 'result': {'nextCursor': None, 'data': [
                {'id': 'native-agent-parent-turn', 'items': native_agent_items},
            ]}})
            continue
        if owner_history_fixture and packet['params']['threadId'] == thread and goal and goal['status'] == 'paused' and not packet['params'].get('cursor'):
            emit({'id':ident, 'result':{'nextCursor':'history-prev','data':[{'items':[
                {'type':'userMessage','content':[{'type':'text','text':'Keep this approval for the next viewer.'}]},
                {'type':'agentMessage','text':'I need approval to finish the check.'},
            ]}]}})
            continue
        if packet['params']['threadId'] == 'fixture-history-worker' and not packet['params'].get('cursor'):
            emit({'id': ident, 'result': {'nextCursor': 'history-prev', 'data': [{
                'id': 'saved-turn', 'items': [{'id': 'saved-reply', 'type': 'agentMessage',
                                              'text': 'Saved reply before the live turn.'}],
            }]}})
            continue
        if packet['params']['threadId'] == archive_thread:
            params = packet['params']
            emit({'id': ident, 'result': archive_fixture_page(params.get('cursor'), params['limit'])})
            continue
        if packet['params']['threadId'] == 'fixture-opaque-history':
            token = 'opaque:🦀' * 1000
            cursor = packet['params'].get('cursor')
            assert cursor is None or cursor == token
            text = 'The older opaque page.' if cursor else 'The latest opaque page.'
            emit({'id':ident,'result':{'data':[{'items':[{'type':'agentMessage','text':text}]}],
                                       'nextCursor':None if cursor else token}})
            continue
        if visual_demo and (snapshot_view or '').startswith('tool-output-'):
            emit({'id': ident, 'result': {'data': [{'items': [
                {'type': 'userMessage', 'content': [{'type': 'text', 'text': 'Run the transcript checks.'}]},
                {'type': 'commandExecution', 'command': 'cargo test --locked', 'status': 'completed',
                 'aggregatedOutput': ''.join(f'Check {number:02}: passed\n' for number in range(1, 19))},
            ]}]}})
            continue
        if visual_demo and snapshot_view in ('history-pages', 'memory-benchmark') and not packet['params'].get('cursor'):
            answer = ('Long saved reply begins here.\n\n'
                      + 'Keep this previously saved line.\n\n' * 4500
                      + 'The tail of the saved reply.')
            emit({'id': ident, 'result': {'data': [{'items': [
                {'type': 'userMessage', 'content': [{'text': 'What did we agree to keep?'}]},
                {'type': 'agentMessage', 'text': 'The full conversation, including the earliest message.'},
                {'type': 'agentMessage', 'text': answer},
            ]}], 'nextCursor': 'history-prev'}})
            continue
        if visual_demo and snapshot_view in ('history-find', 'history-find-error', 'history-scroll'):
            if snapshot_view == 'history-scroll' and packet['params']['threadId'] == 'workspace-match':
                emit({'id': ident, 'result': {'data': [{'items': [
                    {'type': 'agentMessage', 'text': 'This is a different chat.'},
                ]}], 'nextCursor': None}})
                continue
            cursor = packet['params'].get('cursor')
            assert cursor is None or cursor == 'find-page-token'
            if cursor and snapshot_view == 'history-find-error':
                emit({'id': ident, 'error': {'code': -32000, 'message': 'Fixture page unavailable'}})
                continue
            text = ('Earlier provider page needle.' if cursor else
                    'Needle inside the long saved reply.\n\n' +
                    'There are enough saved paragraphs to require several display pages.\n\n' * 2100 +
                    'The latest end of the saved reply.')
            emit({'id': ident, 'result': {'data': [{'items': [
                {'type': 'agentMessage', 'text': text},
            ]}], 'nextCursor': None if cursor else 'find-page-token'}})
            continue
        if packet['params']['threadId'] == 'fixture-provider-state':
            event('error', thread_id='fixture-provider-state', turnId='provider-turn', willRetry=True,
                  error={'message':'Connection interrupted','additionalDetails':'Provider diagnostic.'})
        if packet['params']['threadId'] == 'fixture-large-history' and not packet['params'].get('cursor'):
            print('unexpected diagnostic on stdout', flush=True)
            emit({'id': ident, 'result': {'data': [{'items': [
                {'type': 'commandExecution', 'command': 'fixture-check', 'status': 'completed',
                 'aggregatedOutput': 'fixture output\n' * 1120000},
                {'type': 'agentMessage', 'text': 'The large saved chat reopened.'},
            ]}], 'nextCursor': 'history-prev'}})
            continue
        if packet['params']['threadId'] == attribution_thread:
            data = attribution_history
            if visual_demo:
                data = [{**turn, 'items': [turn['items'][1]]} for turn in data[:2]]
            emit({'id': ident, 'result': {'data': data}})
            continue
        if packet['params']['limit'] == 2:
            assert packet['params']['threadId'] == 'workspace-match'
            if owner_quote_fixture:
                assert packet['params']['itemsView'] == 'full'
                assert packet['params']['sortDirection'] == 'desc'
                earlier = [{'id': 'earlier', 'items': [
                    {'type': 'agentMessage', 'text': '🦀' * 900},
                ]}] if owner_quote_fixture == '1' else []
                emit({'id': ident, 'result': {'data': [{'id': 'recent', 'items': [
                    {'type': 'userMessage', 'content': [{'type': 'text', 'text': 'What passed the release check?'}]},
                    {'type': 'agentMessage', 'text': 'The build checklist passed.'},
                    {'type': 'reasoning', 'summary': ['internal fixture scratch']},
                    {'type': 'commandExecution', 'command': 'internal fixture output'},
                ]}, *earlier]}})
                continue
            emit({'id': ident, 'result': {'data': [{'items': [
                {'type': 'agentMessage', 'text': 'Read fixture build notes.'},
                {'type': 'reasoning', 'summary': ['internal fixture text']},
                {'type': 'commandExecution', 'command': 'internal fixture text'},
            ]}]}})
            continue
        if packet['params'].get('cursor') == 'history-prev':
            earlier = [
                {'type':'agentMessage','text':'Earlier assistant answer.'},
                {'type':'commandExecution','command':'git status','status':'completed','aggregatedOutput':'Clean.'},
            ]
            if packet['params']['threadId'] == 'fixture-context':
                earlier.insert(0, {'type':'userMessage','content':[
                    {'type':'text','text':'Keep the original attachment.'},
                    {'type':'localImage','path':os.path.abspath('original.png')},
                ]})
            saved_turn = {'items': earlier}
            if packet['params']['threadId'] == 'fixture-history-worker':
                saved_turn['id'] = 'earlier-turn'
            emit({'id':ident,'result':{'data':[saved_turn]}})
            continue
        assert packet['params']['limit'] == 4
        if visual_demo and snapshot_view == 'provider-switch':
            emit({'id': ident, 'result': {'data': [{'items': [
                {'type': 'userMessage', 'content': [{'text': 'Verify the local App Server connection.'}]},
                {'type': 'agentMessage', 'text': 'The connection is ready and the project opened successfully.'},
            ]}]}})
            continue
        if inline_images:
            emit({'id': ident, 'result': {'data': [{'items': [
                {'type': 'userMessage', 'content': [
                    {'type': 'text', 'text': 'Here is the layout I attached.'},
                    {'type': 'localImage', 'path': os.path.abspath('layout.png')},
                ]},
                {'type': 'agentMessage', 'text': 'Here is the revised layout.\n\n'
                    '![Updated workspace preview](preview.png)\n\n'
                    '![Reference image](https://example.com/reference.png)'},
            ]}]}})
            continue
        if visual_demo:
            if goal:
                event('thread/goal/updated',thread_id=packet['params']['threadId'],goal=goal)
            prompt = ('Review the working tree before handoff.' if transcript_demo else
                      '/goal Verify the branch handoff. Both fixture checks must pass.')
            emit({'id': ident, 'result': {'data': [{'items': [
                {'type': 'userMessage', 'content': [{'type':'text','text': prompt}]},
                {'type':'agentMessage','text': ('See [Review notes](review-notes.md:6) for the line to check.' if artifact_demo else (
                    '## Checkout review\n\n'
                    'The **feature branch** is isolated. I’m checking the handoff.\n\n'
                    '- [x] Confirm the worktree\n'
                    '- [ ] Verify the patch\n\n'
                    '```sh\ngit status --short\ngit diff --check\n```\n\n'
                    '[App Server reference](https://learn.chatgpt.com/docs/app-server)'
                ))},
            ] + ([
                {'type':'commandExecution','command':'cargo test --quiet','status':'completed',
                 'aggregatedOutput':'running 63 tests\n...............................................................\ntest result: ok. 63 passed; 0 failed'},
                {'type':'fileChange','changes':[{'path':'src/window.rs'},{'path':'README.md'}]},
            ] if transcript_demo and not artifact_demo else []) + ([
                {'type':'agentMessage','text':'## Verification\n\n' + '\n\n'.join(
                    f'Check {number} passed in the isolated worktree.' for number in range(1, 14)
                )},
            ] if snapshot_view == 'transcript-jump' else [])}],'nextCursor':'history-prev'}})
            continue
        result = {'data': [{'items': [
            {'type': 'userMessage', 'content': [{'type': 'text', 'text': 'Verify the local App Server connection.'}]},
            {'type': 'agentMessage', 'text': 'The test session resumed. History and streaming are handled through the private App Server connection.'},
        ]}],'nextCursor':'history-prev'}
    elif method == 'turn/start':
        if linked_sidebar_thread and packet['params']['threadId'] == linked_sidebar_thread:
            assert packet['params']['input'][0]['text'] == 'Send from the shared Mac window.'
            Path('.fixture-linked-send').write_text(linked_sidebar_thread)
            linked_turn = {'id': 'embedded-owner-turn', 'status': 'inProgress'}
            emit({'id': ident, 'result': {'turn': linked_turn}})
            event('turn/started', linked_sidebar_thread, turn=linked_turn)
            event('turn/completed', linked_sidebar_thread, turn={**linked_turn, 'status': 'completed'})
            continue
        if Path('.paired-reconnect-fixture').is_file():
            target = packet['params']['threadId']
            with Path('paired-submissions.jsonl').open('a') as output:
                print(json.dumps([target, packet['params']['input'][0]['text']]), file=output)
            emit({'id': ident, 'result': {'turn': {'id': 'paired-fixture-turn'}}})
            event('turn/started', target, turn={'id': 'paired-fixture-turn'})
            event('turn/completed', target, turn={'id': 'paired-fixture-turn', 'status': 'completed'})
            continue
        if packet['params']['threadId'] == thread and Path('.fixture-route-result').is_file():
            assert Path('.fixture-route-result').read_text() == 'match'
            with Path('provider-turns.log').open('a') as output:
                print(packet['params']['input'][0]['text'], file=output)
            native_turn = 'pinned-provider-turn'
            emit({'id': ident, 'result': {'turn': {'id': native_turn}}})
            event('turn/started', thread, turn={'id': native_turn})
            event('turn/completed', thread, turn={'id': native_turn, 'status': 'completed'})
            continue
        assert not owner_new_goal_fixture, 'the owner must let the App Server continue the goal'
        assert not owner_quote_fixture, 'adding saved context must leave it in the draft'
        params = packet['params']
        target = params['threadId']
        prompt = params['input'][0]['text']
        if Path('.phone-skill-fixture').exists() and target == thread and prompt.startswith('Phone skill '):
            with Path('phone-skill-audit.jsonl').open('a') as log:
                log.write(json.dumps({'method':method,'text':prompt}) + '\n')
            native_turn = 'phone-skill-active' if prompt == 'Phone skill base.' else f'phone-skill-{ident}'
            emit({'id':ident,'result':{'turn':{'id':native_turn}}})
            event('turn/started',target,turn={'id':native_turn})
            if native_turn == 'phone-skill-active':
                active[target] = native_turn
            else:
                event('turn/completed',target,turn={'id':native_turn,'status':'completed'})
            continue
        if composer_edit_fixture:
            assert target == 'fixture-edit-fork' and not edit_sent
            assert params['input'] == [
                {'type': 'text', 'text': with_notes('Résumé review.\nOnly summarize the table.')},
                {'type': 'localImage', 'path': str(Path.cwd() / 'sample.png')},
                {'type': 'mention', 'name': 'notes.txt', 'path': str(Path.cwd() / 'notes.txt')},
            ]
            edit_sent = True
            Path('.fixture-edit-send').write_text(target)
            turn_id = 'edit-new-turn'
            emit({'id': ident, 'result': {'turn': {'id': turn_id}}})
            event('item/agentMessage/delta', target, turnId=turn_id, itemId='edit-response', delta='Edited branch reply.')
            event('turn/completed', target, turn={'id': turn_id, 'status': 'completed'})
            continue
        if owner_sidebar_fixture:
            name = sidebar_names[target]
            assert prompt == f'{name} sidebar test.'
            turn_id = f'sidebar-turn-{name}'
            active[target] = turn_id
            sidebar_history[target] = {'id': turn_id, 'items': [
                {'type': 'userMessage', 'id': f'{turn_id}-prompt', 'content': params['input']},
            ]}
            emit({'id': ident, 'result': {'turn': {'id': turn_id}}})
            emit({'id': f'sidebar-approval-{target}', 'method': 'item/commandExecution/requestApproval', 'params': {
                'threadId': target, 'turnId': turn_id, 'command': f'printf {name}',
                'reason': f'{name} disposable approval.',
            }})
            continue
        if composer_retry_fixture:
            first = 'Review the résumé.\nKeep both files for this draft.'
            edited = 'Review the résumé.\nRevise only the summary.'
            assert params['threadId'] == thread
            assert len(composer_retry_requests) < 2
            assert prompt == with_notes([first, edited][len(composer_retry_requests)])
            assert params['input'] == [
                {'type': 'text', 'text': prompt},
                {'type': 'localImage', 'path': str(Path.cwd() / 'sample.png')},
                {'type': 'mention', 'name': 'notes.txt', 'path': str(Path.cwd() / 'notes.txt')},
            ]
            composer_retry_requests.append(params['input'])
            Path('composer-retry-inputs.json').write_text(json.dumps(composer_retry_requests))
            if len(composer_retry_requests) == 1:
                emit({'id': ident, 'error': {'code': -32602, 'message': 'The fixture refused the initial draft.'}})
                continue
            turn = 'fixture-edited-turn'
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            event('turn/started', turn={'id': turn})
            event('item/agentMessage/delta', turnId=turn, itemId='fixture-edited-reply',
                  delta='The edited draft was accepted.')
            event('turn/completed', turn={'id': turn, 'status': 'completed'})
            continue
        if prompt == 'Run two child turns and a fast child.':
            emit({'id': ident, 'result': {'turn': {'id': 'native-child-parent-turn'}}})
            for child in ('native-child-approved', 'native-child-foreign', 'native-child-fast'):
                event('turn/started', child, turn={'id': f'{child}-turn', 'status': 'inProgress'})
            for child, request in (('native-child-approved', 'native-child-approval'),
                                   ('native-child-foreign', 'native-foreign-approval')):
                emit({'id': request, 'method': 'item/commandExecution/requestApproval', 'params': {
                    'threadId': child, 'turnId': f'{child}-turn', 'command': 'pwd',
                    'availableDecisions': ['accept', 'cancel' if child.endswith('foreign') else 'decline'],
                }})
            for index in range(96):
                event('item/started', 'native-child-fast', turnId='native-child-fast-turn', item={
                    'id': f'preview-{index}', 'type': 'fileChange', 'status': 'inProgress', 'changes': [],
                })
            event('turn/completed', 'native-child-fast', turn={'id': 'native-child-fast-turn',
                                                              'status': 'completed'})
            continue
        if prompt == 'Show the disposable subagent activity.':
            assert target == thread
            parent = 'native-agent-parent-turn'
            def activity(name, kind, **data):
                return {'type': 'subAgentActivity', 'id': f'{name}-{kind}',
                        'kind': kind, 'agentThreadId': f'fixture-agent-{name}',
                        'agentPath': f'/root/{name}', **data}
            first = activity('docs', 'started', model='fixture-model', reasoningEffort='high')
            second = activity('tests', 'started')
            completed = activity('docs', 'completed')
            interrupted = activity('tests', 'interrupted')
            legacy = {'type': 'collabAgentToolCall', 'id': 'previous-wait', 'tool': 'wait',
                      'status': 'completed', 'senderThreadId': thread,
                      'receiverThreadIds': ['fixture-agent-docs', 'fixture-agent-tests'],
                      'agentsStates': {
                          'fixture-agent-docs': {'status': 'completed', 'message': 'Reviewed the fixture docs.'},
                          'fixture-agent-tests': {'status': 'interrupted', 'message': None},
                      }}
            native_agent_items[:] = [first, second, completed, interrupted, legacy]
            emit({'id': ident, 'result': {'turn': {'id': parent}}})
            event('item/completed', turnId=parent, item=first)
            event('item/completed', turnId=parent, item=second)
            event('turn/completed', turn={'id': parent, 'status': 'completed'})
            event('item/completed', 'fixture-older', turnId=parent, item=activity('wrong-chat', 'completed'))
            event('item/completed', turnId='wrong-turn', item=activity('wrong-turn', 'completed'))
            event('item/completed', turnId=parent, item=completed)
            event('item/completed', turnId=parent, item=interrupted)
            continue
        if prompt in ('Report fixture turn usage', 'Report incomplete fixture turn usage'):
            turn_count += 1
            turn = f'fixture-usage-turn-{turn_count}'
            def counts(input, cached, output):
                return {'inputTokens':input,'cachedInputTokens':cached,'outputTokens':output,'totalTokens':input+output}
            def report(last, total, turn_id=turn):
                event('thread/tokenUsage/updated', target, turnId=turn_id,
                      tokenUsage={'last':counts(*last),'total':counts(*total),'modelContextWindow':128000})
            event('turn/started', target, turn={'id':turn})
            emit({'id':ident,'result':{'turn':{'id':turn}}})
            report((150,90,11),(250,110,19))
            report((1,0,1),(25,12,5),'fixture-stale-turn')
            last = (200,120,13)
            total = (450,230,32) if prompt == 'Report fixture turn usage' else (500,230,32)
            report(last,total)
            report(last,total)
            event('turn/completed',target,turn={'id':turn,'status':'completed'})
            continue
        if prompt == 'Hold the desktop acknowledgement.':
            assert target == 'fixture-older'
            held_desktop = (ident, target)
            continue
        if target == archive_thread and prompt == 'Provider compacts during this turn.':
            assert archive_stage() == 0
            turn = 'provider-compaction'
            event('turn/started', target, turn={'id': turn})
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            archive_stage_file.write_text('1')
            event('item/completed', target, turnId=turn,
                  item={'type': 'contextCompaction', 'id': 'provider-compacted'})
            event('turn/completed', target, turn={'id': turn, 'status': 'completed'})
            continue
        if prompt == 'Request approval after closing Codex input':
            turn = 'fixture-closed-codex-input'
            os.close(sys.stdin.fileno())
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            emit({'id': 'closed-codex-approval', 'method': 'item/commandExecution/requestApproval',
                  'params': {'threadId': target, 'turnId': turn, 'command': 'pwd'}})
            time.sleep(15)
            break
        if target == 'fixture-provider-switch':
            assert params['input'] == [{'type': 'text', 'text': prompt}]
            assert params['model'] == 'fixture-model'
            assert 'kraken/harness' in params['additionalContext']
            context = params['additionalContext']['kraken/provider-switch']['value']
            assert context.startswith('<kraken-provider-context>') and 'Model haiku.' in context
            if owner_provider_switch.exists():
                with Path('owner-provider-switch.jsonl').open('a') as log:
                    print(json.dumps([prompt, context]), file=log)
            if prompt == 'Reject this provider switch.':
                emit({'id': ident, 'error': {'code': -32602, 'message': 'Fixture rejected the switch.'}})
                continue
            assert prompt == 'Continue on Codex.'
            turn = 'provider-switch-turn'
            event('turn/started', target, turn={'id': turn})
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            answer = 'Codex picked up the conversation.'
            event('item/agentMessage/delta', target, turnId=turn, itemId='handoff',
                  delta=answer)
            event('item/completed', target, turnId=turn,
                  item={'type': 'agentMessage', 'id': 'handoff', 'text': answer})
            event('turn/completed', target, turn={'id': turn, 'status': 'completed'})
            continue
        if prompt in ('Reject the first context turn.', 'Accept the first context turn.',
                      'Send a second context turn.', 'Continue the reopened context chat.'):
            assert params['input'] == [{'type': 'text', 'text': prompt}]
            if prompt.startswith(('Reject', 'Accept')):
                assert_harness(params)
            else:
                assert 'additionalContext' not in params
            if prompt.startswith('Reject'):
                emit({'id':ident,'error':{'code':-32602,'message':'Fixture rejected the first turn.'}})
                continue
            turn_count += 1
            turn = f'fixture-turn-{turn_count}'
            emit({'id':ident,'result':{'turn':{'id':turn}}})
            event('turn/completed', target, turn={'id': turn, 'status': 'completed'})
            continue
        if prompt in ('Try a rejected model change.', 'Retry the model change.', 'Keep the current model.'):
            assert params['input'] == [{'type': 'text', 'text': prompt}]
            assert params['model'] == 'fixture-second'
            if prompt == 'Keep the current model.':
                assert 'additionalContext' not in params
            else:
                assert params['additionalContext'] == {'kraken/model-switch': {
                    'kind': 'application',
                    'value': "Kraken changed this conversation's model selection from gpt-6.1-sol to fixture-second.",
                }}
            if prompt == 'Try a rejected model change.':
                emit({'id':ident,'error':{'code':-32602,'message':'Fixture rejected the model.'}})
                continue
            turn_count += 1
            turn = f'fixture-turn-{turn_count}'
            event('thread/settings/updated', target, threadSettings={'model': params['model']})
            event('turn/started', target, turn={'id': turn})
            emit({'id':ident,'result':{'turn':{'id':turn}}})
            event('turn/completed', target, turn={'id': turn, 'status': 'completed'})
            continue
        if prompt == 'Retry the fixture after a usage limit':
            emit({'id':ident, 'error':{'code':-32000, 'message':'Fixture account exhausted.',
                  'data':{'codexErrorInfo':'usageLimitExceeded'}}})
            continue
        if target == title_helper:
            schema = packet['params']['outputSchema']
            assert 'internal fixture text' not in prompt
            title_runs += 1
            if schema['required'] == ['draft']:
                assert prompt == 'User:\nFind an adapter.\n\nAssistant:\nThe delivery date is missing.'
                reply = {'type':'agentMessage','text':json.dumps({'draft':'Can you check the delivery date?'})}
            else:
                assert schema['required'] == ['title']
                assert 'Verify the local App Server' in prompt or show_title or owner_history_fixture
                suggestions = ['Validate the release handoff', 'Review the release findings', 'Review the deployment checklist']
                reply = {'type':'agentMessage','text':json.dumps({'title':suggestions[(title_runs-1) % len(suggestions)]})}
            title_turn = {'id':f'title-{title_runs}'}
            event('item/completed',target,turnId=title_turn['id'],item=reply)
            event('turn/completed',target,turn={**title_turn,'status':'completed','items':[reply]})
            emit({'id':ident,'result':{'turn':title_turn}})
            continue
        if prompt == 'Exit the App Server':
            print('fixture: App Server crashed', file=sys.stderr, flush=True)
            sys.exit(3)
        if target == 'fixture-scheduled':
            assert_harness(params)
            if Path('schedule-skill/SKILL.md').is_file():
                with Path('schedule-prompt-audit.jsonl').open('a') as log:
                    log.write(json.dumps(prompt) + '\n')
            if prompt in ('The scheduled Codex request is over quota.', 'Use Claude after Codex quota.'):
                emit({'id': ident, 'error': {'code': -32000, 'message': 'Fixture quota check rejected admission.',
                                           'data': {'codexErrorInfo': 'usageLimitExceeded'}}})
                continue
            if prompt == 'Lose the scheduled acknowledgement.':
                sys.exit(3)
            scheduled_turn_count += 1
            scheduled_turn = f'fixture-scheduled-turn-{scheduled_turn_count}'
            event('turn/started',target,turn={'id':scheduled_turn})
            emit({'id':ident,'result':{'turn':{'id':scheduled_turn}}})
            if prompt == 'Wait for cancellation.':
                continue
            if prompt == 'Disconnect during the scheduled run.':
                sys.exit(3)
            if prompt == 'Ask for input.':
                emit({'id':'fixture-schedule-question','method':'item/tool/requestUserInput','params':{
                    'threadId':target,'turnId':scheduled_turn,
                    'questions':[{'id':'fixture-choice','header':'Continue','question':'Continue the scheduled fixture?',
                                  'options':[{'label':'Continue','description':'Complete the test'}]}]}})
                continue
            if prompt == 'Approve a command in the scheduled fixture.':
                emit({'id':'fixture-scheduled-approval','method':'item/commandExecution/requestApproval','params':{
                    'threadId':target,'turnId':scheduled_turn,'command':'pwd'}})
                continue
            if prompt == 'Request scheduled approval.':
                emit({'id':'fixture-schedule-approval','method':'item/commandExecution/requestApproval',
                      'params':{'threadId':target,'turnId':scheduled_turn,'itemId':'fixture-command',
                                'command':'echo scheduled-approval-fixture'}})
                continue
            if prompt == 'Propose a separate fixture chat.':
                propose('fixture-scheduled-delegation', 'fixture-model', target, scheduled_turn)
                continue
            assert prompt == 'Read the disposable fixture.' or (Path('schedule-skill/SKILL.md').is_file()
                   and prompt.startswith('Scheduled consent fixture.'))
            event('turn/completed',target,turn={'id':scheduled_turn,'status':'completed'})
            continue
        if target.startswith('fixture-scoped-child-'):
            assert params['model'] == 'fixture-model'
            assert prompt == delegate_prompt
            child_turn = 'scoped-child-turn'
            event('turn/started', target, turn={'id': child_turn})
            emit({'id': ident, 'result': {'turn': {'id': child_turn}}})
            if target != 'fixture-scoped-child-1':
                event('turn/completed', target, turn={'id': child_turn, 'status': 'completed'})
            continue
        if target == 'fixture-delegated':
            assert_harness(params)
            assert proposal_stage == 2 and packet['params']['model'] == 'fixture-model'
            assert prompt == delegate_prompt
            child_turn = 'fixture-delegated-turn'
            event('turn/started', target, turn={'id': child_turn})
            event('item/agentMessage/delta', target, turnId=child_turn, delta='Child only.')
            event('turn/completed', target, turn={'id': child_turn, 'status': 'completed'})
            emit({'id': ident, 'result': {'turn': {'id': child_turn}}})
            continue
        if target == attribution_thread:
            stage = 1 if prompt == 'Check the branch.' else 2
            assert prompt == attribution_history[2-stage]['items'][0]['content'][0]['text']
            data = attribution_history[2-stage]
            turn = data['id']
            if stage == 2:
                assert packet['params']['model'] == 'gpt-6.2-sol'
                assert packet['params']['effort'] == 'high'
                event('thread/settings/updated', target, threadSettings={
                    'model': 'gpt-6.2-sol', 'effort': 'high'})
            event('turn/started', target, turn={'id': turn})
            for item in data['items'][1:]:
                if item['id'] == 'reply-2':
                    event('model/rerouted', target, turnId=turn, fromModel='gpt-6.2-sol', toModel='gpt-6.2-astra')
                event('item/started', target, turnId=turn, item={**item, 'text': ''})
                event('item/agentMessage/delta', target, turnId=turn, itemId=item['id'], delta=item['text'])
                event('item/completed', target, turnId=turn, item=item)
            event('turn/completed', target, turn={'id': turn, 'status': 'completed'})
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            continue
        assert target != 'fixture-mismatch'
        if packet['params']['model'] is not None:
            assert packet['params']['model'] == 'fixture-model'
            if not prompt.startswith('Continuation of '):
                assert packet['params']['effort'] == 'high'
        if prompt == 'Rejected synthetic prompt':
            emit({'id': ident, 'error': {'code': -32602, 'message': 'Synthetic rejection'}})
            continue
        if composer_speed_fixture and prompt.startswith('Composer speed fixture: '):
            params = packet['params']
            choice = prompt.removeprefix('Composer speed fixture: ').split('\n', 1)[0]
            expected = {'Fast':'priority', 'Standard':'default', 'Chat default':None}[choice]
            assert params['model'] == 'fixture-model' and params['effort'] == 'high', params
            assert params.get('serviceTierForTurn') == expected and 'serviceTier' not in params, params
            if expected is None:
                assert 'serviceTierForTurn' not in params
            if choice == 'Fast':
                assert params['input'][1]['name'] == 'notes.txt'
                assert prompt == with_notes('Composer speed fixture: Fast')
            with Path('composer-speed.log').open('a') as log:
                log.write(json.dumps({'choice':choice, 'tier':params.get('serviceTierForTurn'),
                                      'model':params['model'], 'effort':params['effort']}) + '\n')
            speed_turn = f'fixture-speed-{choice}'
            emit({'id':ident,'result':{'turn':{'id':speed_turn}}})
            event('turn/completed', target, turn={'id':speed_turn,'status':'completed'})
            continue
        turn_count += 1
        turn = f'fixture-turn-{turn_count}'
        if guard_fixture and prompt == 'Guard fresh prompt fixture':
            event('turn/started', target, turn={'id': guard_trip_turn})
        event('turn/started', target, turn={'id': turn})
        if prompt == 'Keep this approval for the next viewer.':
            assert target == thread
            goal = {'threadId':thread, 'objective':'Verify the owner fixture.', 'status':'active',
                    'tokensUsed':1, 'createdAt':1}
            with Path('owner-fixture.log').open('a') as log:
                log.write('send\n')
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            event('turn/plan/updated', target, turnId=turn, explanation='Recovery plan', plan=[
                {'step':'Open the chat', 'status':'completed'}, {'step':'Review the request', 'status':'inProgress'},
            ])
            event('turn/plan/updated', target, turnId='stale-turn', plan=[{'step':'Wrong turn', 'status':'pending'}])
            emit({'id': 'fixture-owner-approval', 'method': 'item/commandExecution/requestApproval', 'params': {
                'threadId': target, 'turnId': turn, 'reason': 'Verify the owner fixture.', 'command': 'pwd',
            }})
            continue
        if prompt.startswith('Auto-compaction fixture: '):
            auto_compaction_fixture = True
            used, capacity = prompt.removeprefix('Auto-compaction fixture: ').split('/')
            emit({'id':ident,'result':{'turn':{'id':turn}}})
            context_usage(target, int(used), None if capacity == 'unknown' else int(capacity), turn)
            event('turn/completed', target, turn={'id':turn,'status':'completed'})
            continue
        if prompt == 'Wait for a queued auto-compaction fixture.':
            pending_auto_queue = (target, turn)
            emit({'id':ident,'result':{'turn':{'id':turn}}})
            continue
        if guard_fixture and prompt.startswith('Guard '):
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            if prompt == 'Guard oversized output fixture':
                guard_output(turn, 'documentation row ' * 1200)
                guard_approval('oversized', turn)
            elif prompt == 'Guard full batch fixture':
                guard_output(turn, 'fixture delayed verdict for an ordinary result')
                guard_approval('batch', turn)
                for _ in range(6):
                    guard_output(turn, 'documentation row ' * 600)
            elif prompt == 'Guard stop fixture':
                guard_trip_turn = turn
                guard_output(turn, 'fixture delayed verdict for an ordinary result')
                guard_approval('waiting-after-stop', turn, status=None)
            elif prompt == 'Guard trip fixture':
                guard_trip_turn = turn
                guard_output(turn, 'fixture flagged output')
            elif prompt == 'Guard fresh prompt fixture':
                guard_approval('fresh', turn, expected='accept')
            else:
                raise AssertionError(prompt)
            continue
        if prompt == 'Wait for goal stop.':
            phone_goal_turn = turn
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            continue
        if prompt == 'Reach the fixture usage limit during a turn':
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            event('turn/completed', target, turn={'id':turn, 'status':'failed', 'error':{
                'message':'Fixture model exhausted.', 'codexErrorInfo':'usageLimitExceeded'}})
            continue
        if prompt == 'Fixture provider throttles this turn':
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            event('error', target, turnId=turn, willRetry=True, error={
                'message': 'Fixture rate limit.',
                'codexErrorInfo': {'responseStreamDisconnected': {'httpStatusCode': 429}},
            })
            threading.Thread(target=finish_fixture_throttle, args=(target, turn), daemon=True).start()
            continue
        if prompt.startswith('Hold for Hydra receipt fixture: '):
            hydra_held_turn = (target, turn)
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            continue
        if os.getenv('KRAKEN_OFFLINE_PUSH_FIXTURE'):
            if prompt == 'Fail the background push fixture':
                emit({'id': ident, 'result': {'turn': {'id': turn}}})
                wait_for_push_fixture('fail-offline')
                event('turn/completed', target, turn={'id': turn, 'status': 'failed'})
                continue
            if prompt == 'Request an approval while the phone is offline':
                emit({'id': ident, 'result': {'turn': {'id': turn}}})
                wait_for_push_fixture('approval-offline')
                emit({'id': 'fixture-approval', 'method': 'item/commandExecution/requestApproval', 'params': {
                    'threadId': target, 'turnId': turn, 'command': 'pwd', 'reason': 'Synthetic offline approval',
                }})
                continue
        if prompt.startswith('Continuation of '):
            assert '[Open source chat](kraken-chat:claude-' in prompt
            assert '> Say hello' in prompt and '> Hello from Claude.' in prompt
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            event('item/agentMessage/delta', target, turnId=turn, itemId='handoff', delta='Handoff received.')
            event('turn/completed', target, turn={'id': turn, 'status': 'completed'})
            continue
        if prompt == 'Compact automatically in the fixture':
            emit({'id':ident,'result':{'turn':{'id':turn}}})
            event('item/started',target,turnId=turn,item={'type':'contextCompaction','id':'automatic'})
            event('item/completed',target,turnId='other-turn',item={'type':'contextCompaction','id':'ignored'})
            event('item/completed',target,turnId=turn,item={'type':'contextCompaction','id':'automatic'})
            event('item/completed',target,turnId=turn,item={'type':'contextCompaction','id':'automatic'})
            event('turn/completed',target,turn={'id':turn,'status':'completed'})
            continue
        if prompt == 'Change the title in another client':
            title = 'A newer hand-written title'
            emit({'id':ident,'result':{'turn':{'id':turn}}})
            event('turn/completed',target,turn={'id':turn,'status':'completed'})
            continue
        if prompt == 'Plan the fixture task':
            emit({'id':ident,'result':{'turn':{'id':turn}}})
            event('turn/plan/updated',turnId=turn,explanation='Fixture plan',plan=[
                {'step':'Inspect files','status':'completed'},{'step':'Verify changes','status':'inProgress'}])
            event('turn/completed',turn={'id':turn,'status':'completed'})
            continue
        if prompt == 'Ask a fixture question':
            interaction_turn = turn
            emit({'id':ident,'result':{'turn':{'id':turn}}})
            emit({'id':'fixture-questions','method':'item/tool/requestUserInput','params':{
                'threadId':thread,'turnId':turn,'itemId':'question',
                'questions':[{'id':'checks','header':'Checks','question':'Which checks?',
                    'options':[{'label':'Unit tests','description':'Run the local unit suite.'},
                               {'label':'None','description':'Skip the checks.'}]}],
            }})
            continue
        if prompt == 'Review the fixture network destination.':
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            emit({'id': 'fixture-network-scope', 'method': 'item/commandExecution/requestApproval',
                  'params': {'threadId': target, 'turnId': turn, 'itemId': 'network',
                             'command': 'fixture-fetch artifacts.example.invalid',
                             'cwd': '/synthetic/workspace',
                             'networkApprovalContext': {'host': 'artifacts.example.invalid', 'protocol': 'https'},
                             'additionalPermissions': {'network': {'enabled': True}},
                             'availableDecisions': ['accept', 'acceptForSession', 'decline']}})
            continue
        if prompt == 'Review the fixture changes and permissions.':
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            event('item/started', turnId='finished-turn', item={
                'id': 'fixture-file-patch', 'type': 'fileChange', 'status': 'inProgress',
                'changes': [{'path': 'unrelated.txt', 'kind': {'type': 'update'}, 'diff': ''}],
            })
            emit({'id': 'fixture-file-unknown', 'method': 'item/fileChange/requestApproval',
                  'params': {'threadId': target, 'turnId': turn, 'itemId': 'fixture-file-patch'}})
            event('item/started', turnId=turn, item={
                'id': 'fixture-file-patch', 'type': 'fileChange', 'status': 'inProgress',
                'changes': [
                    {'path': 'docs/plan.md', 'kind': {'type': 'add'}, 'diff': '+Synthetic plan'},
                    {'path': 'old-notes.md', 'kind': {'type': 'update', 'move_path': 'notes.md'}, 'diff': ''},
                    {'path': 'unused.md', 'kind': {'type': 'delete'}, 'diff': '-Synthetic note'},
                ],
            })
            emit({'id': 'fixture-file-session', 'method': 'item/fileChange/requestApproval',
                  'params': {'threadId': target, 'turnId': turn, 'itemId': 'fixture-file-patch'}})
            continue
        if prompt == 'Request fixture MCP tool approval.':
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            for scope in ('once', 'session'):
                meta = {'codex_approval_kind': 'mcp_tool_call', 'connector_name': 'Fixture Calendar',
                        'tool_name': 'calendar_create_event',
                        'tool_params': {'calendar': 'Work', 'title': 'Planning review'}}
                if scope == 'session':
                    meta['persist'] = ['session', 'always']
                emit({'id': f'fixture-tool-allow-{scope}', 'method': 'mcpServer/elicitation/request', 'params': {
                    'threadId': target, 'turnId': turn, 'serverName': 'codex_apps', 'mode': 'form',
                    'message': 'Create “Planning review” on the Work calendar?',
                    'requestedSchema': {'type': 'object', 'properties': {}}, '_meta': meta,
                }})
            continue
        if prompt == 'Collect the fixture MCP form.':
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            emit({'id': 'fixture-mcp-form', 'method': 'mcpServer/elicitation/request', 'params': {
                'threadId': target, 'turnId': turn, 'serverName': 'fixture-tools', 'mode': 'form',
                'message': 'Choose the report details to share.',
                'requestedSchema': {'type': 'object', 'required': ['name', 'count', 'confirmed', 'checks'],
                    'properties': {
                        'name': {'type': 'string', 'title': 'Report name', 'minLength': 3},
                        'count': {'type': 'integer', 'title': 'Copies', 'minimum': 1, 'maximum': 3, 'default': 2},
                        'confirmed': {'type': 'boolean', 'title': 'Include summary', 'default': False},
                        'checks': {'type': 'array', 'title': 'Checks', 'minItems': 1,
                                   'items': {'anyOf': [{'const': 'read', 'title': 'Read'},
                                                       {'const': 'write', 'title': 'Write'}]}},
                    }},
            }})
            continue
        if prompt in ('Try project chat approval for this turn', 'Try project chat approval on the next turn'):
            delegate_parent = turn
            scoped_delegation_workspace = search_workspace
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            call = 'scoped-first' if turn_count == 1 else 'scoped-next-turn'
            propose(call, 'fixture-model')
            continue
        if prompt == 'Delegate the fixture task':
            delegate_parent = turn
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            propose('delegate-denied', 'fixture-model')
            continue
        if prompt == 'Search my saved fixture chats':
            search_turn = turn
            active[target] = turn
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            continue
        if prompt == 'Screen only the running Codex turn.':
            emit({'id':ident,'result':{'turn':{'id':turn}}})
            for scope, owner, item_turn in (
                ('old', target, 'finished-fixture-turn'),
                ('idle', 'idle-fixture-thread', 'old-idle-turn'),
                ('current', target, turn),
            ):
                event('item/completed', owner, turnId=item_turn, item={
                    'type':'commandExecution', 'id':f'fixture-{scope}', 'command':'pwd',
                    'status':'completed', 'aggregatedOutput':f'fixture guard turn scope {scope}',
                })
            emit({'id':'fixture-guard-scope','method':'item/commandExecution/requestApproval','params':{
                'threadId':target,'turnId':turn,'command':'pwd'}})
            continue
        if prompt == 'Flood the fixture stream':
            flood_turn = turn
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            for index in range(200):
                event('item/agentMessage/delta', target, turnId=turn, itemId='message', delta=f'chunk {index} ')
            continue
        if prompt == 'Hold the background turn':
            active[target] = turn
            if owner_queue_fixture:
                owner_queue_history.append({'id':turn, 'items':[
                    {'type':'userMessage', 'id':f'{turn}-user', 'content':packet['params']['input']},
                ]})
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            continue
        if prompt == 'Pause App Server input in the fixture':
            import signal
            active[target] = turn
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            event('item/agentMessage/delta', target, turnId=turn, itemId='pause',
                  delta='App Server stopped reading.')
            while True:
                signal.pause()
        if prompt == 'Continue the slow history fixture':
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            event('item/agentMessage/delta', target, turnId=turn, itemId='live-reply',
                  delta='Live reply after the saved page.')
            event('turn/completed', target, turn={'id': turn, 'status': 'completed'})
            continue
        if prompt == 'Finish foreground and background turns':
            assert target == 'fixture-older'
            held = active.pop(thread)
            emit({'id': ident, 'result': {'turn': {'id': turn}}})
            event('item/agentMessage/delta', thread, turnId=held, delta='Hidden background output.')
            event('turn/completed', thread, turn={'id': held, 'status': 'completed'})
            event('item/agentMessage/delta', target, turnId=turn, delta='Foreground only.')
            event('turn/completed', target, turn={'id': turn, 'status': 'completed'})
            continue
        event('item/agentMessage/delta', turnId=turn, itemId='message', delta='Streaming works.')
        emit({'id': ident, 'result': {'turn': {'id': turn}}})
        emit({'id': 'unsupported', 'method': 'account/chatgptAuthTokens/refresh', 'params': {}})
        emit({'id': 'stale-approval', 'method': 'item/commandExecution/requestApproval', 'params': {
            'threadId': thread, 'turnId': 'finished-turn', 'command': 'stale test command',
        }})
        action = {'threadId': thread, 'turnId': turn, 'reason': 'Verify the approval flow.'}
        if turn_count == 1 or prompt in ('Verify a lost Send reply with RETRY-CANARY-031c.',
                                         'Confirm the replacement Hydra approval.',
                                         'Confirm the Hydra revocation fixture.'):
            action['command'] = 'pwd'
            item_type = 'commandExecution'
        else:
            action['grantRoot'] = '/synthetic/workspace'
            item_type = 'fileChange'
        emit({'id': 'fixture-approval', 'method': f'item/{item_type}/requestApproval', 'params': action})
        continue
    elif method == 'thread/unsubscribe':
        target = packet['params']['threadId']
        assert target not in active
        if visual_demo and snapshot_view == 'memory-benchmark':
            with Path('fixture-memory-unsubscribe.log').open('a') as ledger:
                print(target, file=ledger)
        if target == thread:
            released_background = True
            owner_queue_loaded = False
        result = {}
    elif method == 'turn/interrupt':
        if owner_queue_fixture and packet['params'].get('threadId') == thread:
            stopped = active.pop(thread)
            assert packet['params']['turnId'] == stopped
            event('turn/completed', thread, turn={'id':stopped, 'status':'interrupted'})
        elif guard_fixture and packet['params'].get('turnId') == guard_trip_turn:
            event('turn/started', turn={'id': guard_trip_turn})
            if os.path.exists('hold-stop-approval-result'):
                open('stop-seen', 'w').close()
                deadline = time.monotonic() + 5
                while not os.path.exists('release-stop-approval-result'):
                    assert time.monotonic() < deadline, 'stop fixture was not released'
                    time.sleep(0.01)
            guard_approval('duplicate', guard_trip_turn, status='interrupted')
        elif packet['params'].get('threadId') == 'fixture-scheduled':
            assert packet['params']['turnId'] == scheduled_turn
            event('turn/completed', 'fixture-scheduled', turn={'id': scheduled_turn, 'status': 'interrupted'})
        elif packet['params'].get('turnId') == flood_turn:
            event('turn/completed', packet['params']['threadId'], turn={'id': flood_turn, 'status': 'interrupted'})
        elif phone_goal_turn is not None:
            assert packet['params'] == {'threadId': thread, 'turnId': phone_goal_turn}
            assert goal['status'] == 'paused'
            event('turn/completed', thread, turn={'id': phone_goal_turn, 'status': 'interrupted'})
            phone_goal_turn = None
        elif hydra_held_turn == (packet['params']['threadId'], packet['params']['turnId']):
            target, interrupted_turn = hydra_held_turn
            hydra_held_turn = None
            event('turn/completed', target, turn={'id': interrupted_turn, 'status': 'interrupted'})
        result = {}
    else:
        raise AssertionError(f'Unexpected method: {method}')
    emit({'id': ident, 'result': result})
    if method == 'thread/resume':
        resumed = result['thread']['id']
        if owner_queue_fixture and resumed == thread:
            owner_queue_loaded = True
        if resumed == 'fixture-request-usage' or (visual_demo and snapshot_view == 'request-usage'):
            context_usage(resumed, 47360, 128000, breakdown={
                'inputTokens': 46860, 'cachedInputTokens': 32000, 'outputTokens': 500,
            })
        elif resumed == 'fixture-context' or (visual_demo and resumed == thread):
            context_usage(resumed, 47360, 128000)
        elif resumed == 'fixture-context-empty':
            context_usage('fixture-context', 99584, 128000)
            context_usage(resumed, 200, None)
