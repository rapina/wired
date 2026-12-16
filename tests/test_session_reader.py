import json
import pathlib
import sys
import tempfile
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).parents[1] / 'bridge'))
from session_reader import (
    choose_antigravity,
    choose_claude,
    choose_codex,
    collect,
    conversation_metadata,
    read_conversation,
    recent_records,
)


class SessionsTest(unittest.TestCase):
    def metadata(self, events, agent='codex'):
        with tempfile.TemporaryDirectory() as folder:
            path = pathlib.Path(folder) / 'session.jsonl'
            path.write_text('\n'.join(json.dumps(e) for e in events), encoding='utf-8')
            return conversation_metadata(path, agent)

    def test_response_time_ignores_newer_user_tools_and_reasoning(self):
        events = [dict(self.message('assistant', 'answer'), timestamp='2026-01-01T10:00:00Z'), {'type': 'event_msg', 'timestamp': '2026-01-01T11:00:00Z', 'payload': {'type': 'task_started'}}, dict(self.message('user', 'next'), timestamp='2026-01-01T11:00:01Z'), dict(self.message('assistant', 'private', phase='analysis'), timestamp='2026-01-01T11:00:02Z')]
        self.assertEqual(self.metadata(events), {'lastResponseAt': '2026-01-01T10:00:00Z', 'lastResponseText': 'answer', 'turnStartedAt': '2026-01-01T11:00:00Z'})

    def test_claude_turn_time_ignores_tool_result_user_records(self):
        events = [{'type': 'user', 'timestamp': '2026-01-01T10:00:00Z', 'message': {'content': 'question'}}, {'type': 'assistant', 'timestamp': '2026-01-01T10:00:10Z', 'message': {'content': [{'type': 'text', 'text': 'answer'}]}}, {'type': 'user', 'timestamp': '2026-01-01T10:00:20Z', 'message': {'content': [{'type': 'tool_result', 'content': 'debug'}]}}]
        self.assertEqual(self.metadata(events, 'claude-code'), {'lastResponseAt': '2026-01-01T10:00:10Z', 'lastResponseText': 'answer', 'turnStartedAt': '2026-01-01T10:00:00Z'})

    def test_notification_preview_uses_latest_visible_answer_and_is_bounded(self):
        answer = '한글😀' * 1000
        events = [dict(self.message('assistant', 'old'), timestamp='2026-01-01T10:00:00Z'),
                  {'type': 'event_msg', 'timestamp': '2026-01-01T10:01:00Z', 'payload': {'type': 'agent_message', 'message': answer}},
                  dict(self.message('assistant', 'hidden', channel='analysis'), timestamp='2026-01-01T10:02:00Z')]
        result = self.metadata(events)
        self.assertEqual(result['lastResponseText'], answer[:2000])
        self.assertEqual(result['lastResponseAt'], '2026-01-01T10:01:00Z')
        self.assertEqual(self.metadata([])['lastResponseText'], '')

    def test_reverse_reader_preserves_large_unicode_records_and_partial_tail(self):
        events = [{'text': '한글' * 40000}, {'text': 'last'}]
        with tempfile.TemporaryDirectory() as folder:
            path = pathlib.Path(folder) / 'session.jsonl'
            path.write_text('\n'.join(json.dumps(e, ensure_ascii=False) for e in events) + '\n{"partial":', encoding='utf-8')
            self.assertEqual(list(recent_records(path)), list(reversed(events)))

    def conversation(self, events, agent='codex', before=None):
        with tempfile.TemporaryDirectory() as folder:
            path = pathlib.Path(folder) / 'session.jsonl'
            path.write_text('\n'.join(json.dumps(e) for e in events), encoding='utf-8')
            return read_conversation(path, agent, before)

    def message(self, role, text, **extra):
        return {'type': 'response_item', 'payload': {'type': 'message', 'role': role, 'content': [{'type': 'input_text' if role == 'user' else 'output_text', 'text': text}], **extra}}

    def test_current_title_overrides_old_launch_folder(self):
        sessions = [{'id': 'atlas', 'names': {'Windows에서 재현 확인'}, 'cwd': 'D:\\work\\atlas-core'}, {'id': 'orbit', 'names': {'패키지 업로드'}, 'cwd': 'D:\\work\\orbit-api'}]
        terminal = {'title': '⠧ Windows에서 재현 확인 | atlas-core', 'cwd': 'D:\\work\\orbit-api', 'labels': {'quad.agent': 'codex', 'quad.session': 'orbit'}}
        self.assertEqual(choose_codex(terminal, sessions)['id'], 'atlas')

    def test_ambiguous_titles_and_folder_only_matches_do_not_choose_a_session(self):
        session = {'id': 'one', 'names': {'same'}, 'cwd': 'D:\\work\\orbit-api'}
        self.assertIsNone(choose_codex({'title': 'same | orbit-api'}, [session, {**session, 'id': 'two'}]))
        self.assertIsNone(choose_codex({'title': '', 'cwd': session['cwd']}, [session]))

    def test_action_required_title_preserves_session_identity(self):
        session = {'id': 'one', 'names': {'Question | discussion'}, 'cwd': 'D:\\work\\atlas'}
        terminal = {'title': '[ ! ] Action Required | Question | discussion | atlas'}
        self.assertEqual(choose_codex(terminal, [session]), session)
        self.assertIsNone(choose_codex(terminal, [session, {**session, 'id': 'two'}]))

    def test_reused_terminal_does_not_trust_stale_quad_labels(self):
        old = {'id': 'old', 'names': {'Package upload'}, 'cwd': 'D:\\work\\orbit'}
        labels = {'quad.agent': 'codex', 'quad.session': 'old', 'quad.cwd': old['cwd']}
        for title in ['atlas', '', 'Package upload | atlas']:
            self.assertIsNone(choose_codex({'title': title, 'cwd': 'C:\\work\\atlas', 'labels': labels}, [old]))
        self.assertEqual(choose_codex({'title': 'Package upload | orbit', 'labels': labels}, [old]), old)

    def test_chat_keeps_only_visible_user_and_assistant_messages(self):
        events = [self.message('user', '# AGENTS.md instructions\nprivate context'), self.message('developer', 'internal'), self.message('user', '한글 질문', internal_chat_message_metadata_passthrough={'content_item_kinds': ['user.text']}), {'type': 'response_item', 'payload': {'type': 'custom_tool_call_output', 'output': 'debug output'}}, self.message('assistant', 'internal reasoning', phase='analysis'), self.message('assistant', '진행 설명', phase='commentary', id='progress'), self.message('assistant', '답변', phase='final_answer', id='answer'), self.message('assistant', '답변', phase='final_answer', id='answer')]
        messages = self.conversation(events)['messages']
        self.assertEqual([(m['role'], m['text']) for m in messages], [('user', '한글 질문'), ('assistant', '진행 설명'), ('assistant', '답변')])

    def test_history_pagination_does_not_duplicate_or_omit_messages(self):
        events = [self.message('user', str(i), id=str(i)) for i in range(100)]
        latest = self.conversation(events)
        earlier = self.conversation(events, before=latest['before'])
        self.assertTrue(latest['hasMore'])
        self.assertFalse(earlier['hasMore'])
        self.assertEqual([m['text'] for m in earlier['messages'] + latest['messages']], [str(i) for i in range(100)])

    def test_claude_ignores_tools_thinking_and_background_agent_messages(self):
        events = [{'type': 'user', 'uuid': 'u', 'message': {'role': 'user', 'content': '질문'}}, {'type': 'user', 'message': {'role': 'user', 'content': [{'type': 'tool_result', 'content': 'debug'}]}}, {'type': 'assistant', 'uuid': 'a', 'message': {'role': 'assistant', 'content': [{'type': 'thinking', 'thinking': 'private'}, {'type': 'text', 'text': '답변'}, {'type': 'tool_use', 'input': {}}]}}, {'type': 'assistant', 'isSidechain': True, 'message': {'content': 'other agent'}}]
        self.assertEqual([m['text'] for m in self.conversation(events, 'claude-code')['messages']], ['질문', '답변'])

    def test_claude_process_ancestry_selects_own_session(self):
        sessions = [{'pid': 11, 'sessionId': 'root'}, {'pid': 12, 'sessionId': 'nested'}, {'pid': 99, 'sessionId': 'unrelated'}]
        self.assertEqual(choose_claude({'pid': 10}, sessions, {11: 10, 12: 11})['sessionId'], 'root')

    def test_claude_session_file_with_leftover_tail_still_matches(self):
        with tempfile.TemporaryDirectory() as folder:
            home = pathlib.Path(folder)
            (home / '.claude/sessions').mkdir(parents=True)
            (home / '.claude/projects/p').mkdir(parents=True)
            session = {'pid': 4242, 'sessionId': 'sid', 'cwd': '/work/p', 'status': 'shell', 'statusUpdatedAt': 5}
            (home / '.claude/sessions/4242.json').write_text(json.dumps(session) + '}', encoding='utf-8')
            (home / '.claude/projects/p/sid.jsonl').write_text('', encoding='utf-8')
            terminal = {'address': 't1', 'pid': 1, 'status': {'app': 'claude-code'}, 'labels': {'quad.agent': 'claude', 'quad.session': 'sid'}}
            item = collect({'terminals': [terminal]}, home)[0]
            self.assertEqual((item['sessionId'], item['claudeStatus'], item['claudeStatusAt']), ('sid', 'shell', 5))

    def test_parked_claude_session_follows_its_background_job(self):
        sessions = [{'pid': 11, 'sessionId': 'old', 'parkedJobId': 'job1', 'status': 'idle'},
                    {'pid': 50, 'sessionId': 'job1-full', 'jobId': 'job1', 'kind': 'bg', 'status': 'busy'}]
        chosen = choose_claude({'pid': 10}, sessions, {11: 10, 50: 40})
        self.assertEqual((chosen['sessionId'], chosen['status'], chosen['parked']), ('job1-full', 'busy', True))
        # A job whose process is gone leaves the parked session as the match.
        self.assertEqual(choose_claude({'pid': 10}, sessions, {11: 10})['sessionId'], 'old')

    def test_claude_terminal_without_herdr_status_is_still_read(self):
        with tempfile.TemporaryDirectory() as folder:
            home = pathlib.Path(folder)
            (home / '.claude/sessions').mkdir(parents=True)
            (home / '.claude/projects/p').mkdir(parents=True)
            session = {'pid': 4242, 'sessionId': 'sid', 'cwd': '/work/p', 'status': 'busy'}
            (home / '.claude/sessions/4242.json').write_text(json.dumps(session), encoding='utf-8')
            (home / '.claude/projects/p/sid.jsonl').write_text('', encoding='utf-8')
            terminal = {'address': 't1', 'pid': 1, 'status': None, 'labels': {'quad.agent': 'claude', 'quad.session': 'sid'}}
            item = collect({'terminals': [terminal]}, home)[0]
            self.assertEqual((item['sessionId'], item['agent'], item['claudeStatus']), ('sid', 'claude-code', 'busy'))

    def test_codex_live_message_event_is_visible_once(self):
        item = {'type': 'AgentMessage', 'id': 'progress', 'phase': 'commentary', 'content': [{'type': 'text', 'text': '파일을 확인하고 있습니다.'}]}
        events = [self.message('user', '확인해줘'), {'type': 'event_msg', 'payload': {'type': 'item_completed', 'item': item}}, self.message('assistant', '파일을 확인하고 있습니다.', id='progress', phase='commentary')]
        self.assertEqual([m['text'] for m in self.conversation(events)['messages']], ['확인해줘', '파일을 확인하고 있습니다.'])

    def test_activity_tracks_tools_without_returning_commands_or_reasoning(self):
        call = {'type': 'response_item', 'timestamp': '2026-01-01T00:00:00Z', 'payload': {'type': 'function_call', 'name': 'exec_command', 'call_id': 'tool1', 'arguments': 'private command'}}
        events = [self.message('user', '확인'), call, {'type': 'response_item', 'payload': {'type': 'reasoning', 'text': 'private reasoning'}}]
        live = self.conversation(events)
        self.assertEqual(live['activity']['label'], 'activity_command')
        self.assertEqual(live['activity']['state'], 'running')
        self.assertNotIn('private', json.dumps(live))
        events.append({'type': 'response_item', 'payload': {'type': 'function_call_output', 'call_id': 'tool1', 'output': 'private output'}})
        self.assertEqual(self.conversation(events)['activity']['state'], 'completed')
        events.append(self.message('assistant', '끝', phase='final_answer'))
        self.assertIsNone(self.conversation(events)['activity'])

    def test_claude_tools_expose_activity_not_debug_output(self):
        events = [{'type': 'assistant', 'message': {'content': [{'type': 'tool_use', 'id': 't', 'name': 'Edit', 'input': {'path': 'private'}}]}}]
        live = self.conversation(events, 'claude-code')
        self.assertEqual(live['messages'], [])
        self.assertEqual(live['activity']['label'], 'activity_edit')
        events.append({'type': 'user', 'message': {'content': [{'type': 'tool_result', 'tool_use_id': 't', 'content': 'private debug'}]}})
        self.assertEqual(self.conversation(events, 'claude-code')['activity']['state'], 'completed')

    def test_long_transcript_reads_tail_window_like_full_scan(self):
        # Large filler records push early turns outside the first tail window.
        filler = {'type': 'response_item', 'payload': {'type': 'reasoning', 'text': 'x' * 100000}}
        events = []
        for turn in range(80):
            events += [{'type': 'event_msg', 'payload': {'type': 'task_started'}}, self.message('user', f'q{turn}', id=f'q{turn}'), filler, self.message('assistant', f'a{turn}', id=f'a{turn}')]
        call = {'type': 'response_item', 'timestamp': 't', 'payload': {'type': 'function_call', 'name': 'apply_patch', 'call_id': 'c'}}
        events += [{'type': 'event_msg', 'payload': {'type': 'task_started'}}, self.message('user', 'last', id='last'), call]
        latest = self.conversation(events)
        self.assertTrue(latest['hasMore'])
        self.assertEqual(latest['activity']['label'], 'activity_edit')
        self.assertEqual(latest['messages'][-1]['text'], 'last')
        texts = [m['text'] for m in latest['messages']]
        with tempfile.TemporaryDirectory() as folder:
            path = pathlib.Path(folder) / 'session.jsonl'
            path.write_text('\n'.join(json.dumps(e) for e in events), encoding='utf-8')
            before = latest['before']
            while before is not None:
                page = read_conversation(path, 'codex', before)
                texts = [m['text'] for m in page['messages']] + texts
                before = page['before'] if page['hasMore'] else None
        expected = [t for turn in range(80) for t in (f'q{turn}', f'a{turn}')] + ['last']
        self.assertEqual(texts, expected)

    @unittest.skipUnless(sys.platform == 'win32', 'Toolhelp snapshots are Windows only')
    def test_windows_process_tree_matches_current_process(self):
        from session_reader import windows_parents
        import os
        self.assertEqual(windows_parents().get(os.getpid()), os.getppid())

    @unittest.skipUnless(sys.platform == 'win32', 'extended-length paths are Windows only')
    def test_codex_rollout_with_extended_length_prefix_is_readable(self):
        import sqlite3
        from session_reader import codex_sessions
        # The reader leaves its read-only connection to the process exit, which locks the file on Windows.
        with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as folder:
            home = pathlib.Path(folder)
            rollout = home / '.codex/sessions/2026/01/01/rollout-a.jsonl'
            rollout.parent.mkdir(parents=True)
            rollout.write_text(json.dumps(self.message('assistant', '완료')), encoding='utf-8')
            with sqlite3.connect(home / '.codex/state_5.sqlite') as db:
                db.execute('create table threads (id, name, title, cwd, rollout_path, thread_source, source, archived)')
                db.execute("insert into threads values ('a', '', 'demo', ?, ?, 'user', 'cli', 0)", ('\\\\?\\D:\\work\\demo', '\\\\?\\' + str(rollout)))
            db.close()
            path = pathlib.Path(codex_sessions(home)[0]['rollout_path'])
            self.assertTrue(path.resolve().is_relative_to((home / '.codex/sessions').resolve()))
            self.assertEqual(read_conversation(path, 'codex')['messages'][0]['text'], '완료')

    def test_antigravity_matches_process_locks_and_rejects_subagents_or_stale_usage(self):
        data = {
            'summaries': {
                'conv-main': {'id': 'conv-main', 'title': 'Main task', 'cwd': 'C:\\work\\herdr-pocket', 'subagent': False},
                'conv-sub': {'id': 'conv-sub', 'title': 'Subagent', 'cwd': 'C:\\work\\herdr-pocket', 'subagent': True},
                'conv-other': {'id': 'conv-other', 'title': 'Other', 'cwd': 'C:\\work\\site0', 'subagent': False},
            },
            'locks': {'conv-main': [22], 'conv-sub': [23], 'conv-other': [99]},
            'usage': {
                't2': {'conversation_id': 'conv-main', 'mtime': 500},
                't3': {'conversation_id': 'conv-sub', 'mtime': 500},
                't4': {'conversation_id': 'conv-fallback', 'mtime': 500},
            },
        }
        tree = {22: 20, 23: 22, 99: 90}
        matched = choose_antigravity({'address': 't1', 'pid': 20, 'status': {'app': 'antigravity'}}, data, tree)
        self.assertEqual((matched['id'], matched['title'], matched['cwd']), ('conv-main', 'Main task', 'C:\\work\\herdr-pocket'))
        # A conversation locked by another process or marked as a subagent cannot be claimed via quad-usage.
        self.assertIsNone(choose_antigravity({'address': 't2', 'pid': 30, 'created_ms': 100, 'status': {'app': 'antigravity'}}, data, tree))
        self.assertIsNone(choose_antigravity({'address': 't3', 'pid': 30, 'created_ms': 100, 'status': {'app': 'antigravity'}}, data, tree))
        # Stale usage written before terminal creation is ignored; fresh usage falls back to foreground cwd.
        self.assertIsNone(choose_antigravity({'address': 't4', 'pid': 30, 'created_ms': 600, 'status': {'app': 'antigravity'}}, data, tree))
        fallback = choose_antigravity(
            {'address': 'remote/t4', 'pid': 30, 'created_ms': 400, 'cwd': '/workspace', 'foreground': {'cwd': '/workspace/demo'}, 'status': {'app': 'antigravity'}},
            data,
            tree,
        )
        self.assertEqual((fallback['id'], fallback['cwd']), ('conv-fallback', '/workspace/demo'))

    def test_antigravity_transcript_extracts_visible_messages_and_tool_activity(self):
        events = [
            {'step_index': 0, 'source': 'SYSTEM_SDK', 'type': 'USER_INPUT', 'status': 'DONE', 'created_at': '2026-11-30T00:00:00Z', 'content': '<USER_REQUEST>\nhook banner\n</USER_REQUEST>'},
            {'step_index': 1, 'source': 'USER_EXPLICIT', 'type': 'USER_INPUT', 'status': 'DONE', 'created_at': '2026-11-30T00:01:00Z', 'content': '<USER_REQUEST>\n태그 </USER_REQUEST> 포함 질문\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nlocal time\n</ADDITIONAL_METADATA>'},
            {'step_index': 2, 'source': 'MODEL', 'type': 'PLANNER_RESPONSE', 'status': 'DONE', 'created_at': '2026-11-30T00:01:05Z', 'thinking': 'private reasoning', 'content': '파일을 먼저 읽습니다.', 'tool_calls': [{'name': 'read_file'}, {'name': 'run_command'}]},
            {'step_index': 3, 'source': 'MODEL', 'type': 'GENERIC', 'status': 'DONE', 'created_at': '2026-11-30T00:01:06Z', 'content': 'private file contents'},
        ]
        mid = self.conversation(events, 'antigravity')
        self.assertEqual([(m['role'], m['text']) for m in mid['messages']], [('user', '태그 </USER_REQUEST> 포함 질문'), ('assistant', '파일을 먼저 읽습니다.')])
        self.assertEqual(mid['activity'], {'label': 'activity_command', 'state': 'running', 'timestamp': '2026-11-30T00:01:05Z'})
        self.assertNotIn('private', json.dumps(mid))
        events.append({'step_index': 4, 'source': 'MODEL', 'type': 'GENERIC', 'status': 'DONE', 'created_at': '2026-11-30T00:01:08Z', 'content': 'private command output'})
        self.assertEqual(self.conversation(events, 'antigravity')['activity']['state'], 'completed')
        events.append({'step_index': 5, 'source': 'MODEL', 'type': 'PLANNER_RESPONSE', 'status': 'DONE', 'created_at': '2026-11-30T00:01:10Z', 'thinking': 'private', 'content': '수정 완료했습니다.'})
        done = self.conversation(events, 'antigravity')
        self.assertIsNone(done['activity'])
        self.assertEqual([m['text'] for m in done['messages']], ['태그 </USER_REQUEST> 포함 질문', '파일을 먼저 읽습니다.', '수정 완료했습니다.'])
        self.assertEqual(self.metadata(events, 'antigravity'), {'lastResponseAt': '2026-11-30T00:01:10Z', 'lastResponseText': '수정 완료했습니다.', 'turnStartedAt': '2026-11-30T00:01:00Z'})

    def test_collect_reads_antigravity_full_transcript_and_summary_db(self):
        import sqlite3
        with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as folder:
            home = pathlib.Path(folder)
            root = home / '.gemini/antigravity-cli'
            logs = root / 'brain/conv-1/.system_generated/logs'
            logs.mkdir(parents=True)
            (root / 'quad-usage').mkdir(parents=True)
            (root / 'quad-usage/t9.json').write_text(json.dumps({'conversation_id': 'conv-1', 'mtime': 200}), encoding='utf-8')
            with sqlite3.connect(root / 'conversation_summaries.db') as db:
                db.execute('create table conversation_summaries (conversation_id text, title text, workspace_uris text, parent_conversation_id text)')
                db.execute("insert into conversation_summaries values ('conv-1', 'Antigravity 지원', '[\"file:///C:/work/herdr-pocket\"]', '')")
            db.close()
            (logs / 'transcript.jsonl').write_text(json.dumps({'step_index': 0, 'source': 'MODEL', 'type': 'PLANNER_RESPONSE', 'status': 'DONE', 'created_at': '2026-11-30T00:02:00Z', 'content': '짧게 잘림', 'truncated_fields': ['content']}), encoding='utf-8')
            (logs / 'transcript_full.jsonl').write_text(json.dumps({'step_index': 0, 'source': 'MODEL', 'type': 'PLANNER_RESPONSE', 'status': 'DONE', 'created_at': '2026-11-30T00:02:00Z', 'content': '전체 답변 원문'}), encoding='utf-8')
            terminal = {'address': 'office/t9', 'pid': 999999, 'created_ms': 100, 'state': 'live', 'cwd': 'C:\\workspace', 'status': {'app': 'antigravity', 'state': 'done'}}
            item = collect({'terminals': [terminal], 'conversationFor': 'office/t9'}, home)[0]
            self.assertEqual((item['sessionId'], item['project'], item['sessionTitle']), ('conv-1', 'herdr-pocket', 'Antigravity 지원'))
            self.assertEqual(item['conversation']['messages'][0]['text'], '전체 답변 원문')


if __name__ == '__main__':
    unittest.main()
