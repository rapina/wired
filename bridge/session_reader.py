"""Read conversation messages on their owning machine; never return tool output."""
import contextlib
import json
import os
import pathlib
import re
import sqlite3
import subprocess
import sys
import urllib.parse
from cursor_bridge import read_bindings, process_table, matching_binding


def clean_path(value):
    return (value or '').removeprefix('\\\\?\\')


def basename(value):
    return clean_path(value).replace('\\', '/').rstrip('/').split('/')[-1]


def uri_path(uri):
    if not isinstance(uri, str) or not uri.startswith('file://'):
        return ''
    parsed = urllib.parse.urlparse(uri)
    if parsed.netloc and parsed.netloc != 'localhost':
        return ''
    raw = urllib.parse.unquote(parsed.path)
    if re.match(r'^/[A-Za-z]:/', raw):
        raw = raw[1:]
    if os.name == 'nt' and re.match(r'^[A-Za-z]:/', raw):
        raw = raw.replace('/', '\\')
    return clean_path(raw)


def title_parts(title):
    normalized = re.sub(r'^\[\s*!\s*\]\s*Action Required\s*\|\s*', '', title or '')
    parts = normalized.rsplit(' | ', 1)
    if len(parts) != 2:
        return '', ''
    return re.sub(r'^[\s\u2800-\u28ff✳✻✽·●○▶✓]+', '', parts[0]), parts[1].strip()


def codex_sessions(home):
    rows = []
    names = {}
    index = home / '.codex/session_index.jsonl'
    if index.exists():
        for line in index.read_text(encoding='utf-8').splitlines():
            try:
                item = json.loads(line)
                names[item['id']] = item.get('thread_name')
            except (ValueError, KeyError):
                pass
    databases = sorted((home / '.codex').glob('state_*.sqlite'), key=lambda p: p.stat().st_mtime, reverse=True)
    if databases:
        with sqlite3.connect(databases[0].as_uri() + '?mode=ro', uri=True, timeout=2) as db:
            db.row_factory = sqlite3.Row
            rows = [dict(r) for r in db.execute("select id,name,title,cwd,rollout_path from threads where thread_source='user' and source!='exec' and archived=0")]
    for row in rows:
        row['cwd'] = clean_path(row['cwd'])
        row['rollout_path'] = clean_path(row['rollout_path'])
        row['names'] = {v for v in [row.get('name'), names.get(row['id']), row.get('title')] if v}
    return rows


def choose_codex(terminal, sessions):
    name, project = title_parts(terminal.get('title'))
    labels = terminal.get('labels') or {}
    candidates = []
    # quad labels survive terminal reuse; require the current title to corroborate them.
    if labels.get('quad.agent') == 'codex' and name:
        candidates = [s for s in sessions if s['id'] == labels.get('quad.session') and name in s['names'] and (not project or basename(s['cwd']).casefold() == project.casefold())]
    if not candidates and name:
        candidates = [s for s in sessions if name in s['names'] and (not project or basename(s['cwd']).casefold() == project.casefold())]
    # Never choose a transcript just because it is the newest in the same folder.
    return candidates[0] if len(candidates) == 1 else None


def windows_parents():
    import ctypes
    from ctypes import wintypes

    class Entry(ctypes.Structure):
        _fields_ = [('dwSize', wintypes.DWORD), ('cntUsage', wintypes.DWORD), ('th32ProcessID', wintypes.DWORD),
                    ('th32DefaultHeapID', ctypes.c_size_t), ('th32ModuleID', wintypes.DWORD), ('cntThreads', wintypes.DWORD),
                    ('th32ParentProcessID', wintypes.DWORD), ('pcPriClassBase', ctypes.c_long), ('dwFlags', wintypes.DWORD),
                    ('szExeFile', ctypes.c_wchar * 260)]

    kernel = ctypes.WinDLL('kernel32', use_last_error=True)
    kernel.CreateToolhelp32Snapshot.restype = wintypes.HANDLE
    kernel.CreateToolhelp32Snapshot.argtypes = [wintypes.DWORD, wintypes.DWORD]
    kernel.Process32FirstW.argtypes = kernel.Process32NextW.argtypes = [wintypes.HANDLE, ctypes.POINTER(Entry)]
    kernel.CloseHandle.argtypes = [wintypes.HANDLE]
    snapshot = kernel.CreateToolhelp32Snapshot(0x2, 0)  # TH32CS_SNAPPROCESS
    if snapshot in (None, wintypes.HANDLE(-1).value):
        raise OSError(ctypes.get_last_error())
    try:
        entry = Entry()
        entry.dwSize = ctypes.sizeof(Entry)
        tree = {}
        ok = kernel.Process32FirstW(snapshot, ctypes.byref(entry))
        while ok:
            tree[entry.th32ProcessID] = entry.th32ParentProcessID
            ok = kernel.Process32NextW(snapshot, ctypes.byref(entry))
        return tree
    finally:
        kernel.CloseHandle(snapshot)


def parents():
    if os.name == 'nt':
        try:
            tree = windows_parents()
            if tree:
                return tree
        except Exception:
            pass
    try:
        if os.name == 'nt':
            command = ['powershell', '-NoProfile', '-Command', 'Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId | ConvertTo-Json -Compress']
            result = subprocess.run(command, capture_output=True, text=True, timeout=6, creationflags=0x08000000)
            return {int(p['ProcessId']): int(p['ParentProcessId']) for p in json.loads(result.stdout)}
        result = subprocess.run(['ps', '-axo', 'pid=,ppid='], capture_output=True, text=True, timeout=6)
        return {int(a): int(b) for a, b in (line.split() for line in result.stdout.splitlines())}
    except Exception:
        return {}


def distance(pid, root, tree):
    seen = set()
    while pid and pid not in seen:
        if pid == root:
            return len(seen)
        seen.add(pid)
        pid = tree.get(pid)
    return None


def choose_claude(terminal, sessions, tree):
    matches = []
    for session in sessions:
        depth = distance(session.get('pid'), terminal.get('pid'), tree)
        if depth is not None:
            matches.append((depth, session))
    chosen = None
    if matches:
        matches.sort(key=lambda pair: pair[0])
        if len(matches) == 1 or matches[0][0] < matches[1][0]:
            chosen = matches[0][1]
    labels = terminal.get('labels') or {}
    if not chosen and labels.get('quad.agent') == 'claude':
        candidates = [s for s in sessions if s.get('sessionId') == labels.get('quad.session')]
        if len(candidates) == 1:
            chosen = candidates[0]
    # A session sent to the background leaves the terminal client parked while a
    # separate job process, outside the terminal's process tree, does the work.
    if chosen and chosen.get('parkedJobId'):
        jobs = [s for s in sessions if s.get('jobId') == chosen['parkedJobId'] and s.get('pid') in tree]
        if len(jobs) == 1:
            return {**jobs[0], 'parked': True}
    return chosen


def is_claude(terminal):
    return (terminal.get('status') or {}).get('app') in ('claude', 'claude-code') or (terminal.get('labels') or {}).get('quad.agent') == 'claude'


def is_antigravity(terminal):
    app = (terminal.get('status') or {}).get('app') or terminal.get('agent')
    return app in ('antigravity', 'agy') or (terminal.get('labels') or {}).get('quad.agent') in ('antigravity', 'agy')


def antigravity_locks(root):
    presence = root / 'presence'
    if not presence.exists():
        return {}
    locks = {}
    try:
        if os.name == 'nt':
            import ctypes
            from ctypes import wintypes

            class IoStatusBlock(ctypes.Structure):
                _fields_ = [('Status', ctypes.c_void_p), ('Information', ctypes.c_size_t)]

            class FilePids(ctypes.Structure):
                _fields_ = [('count', wintypes.ULONG), ('pids', ctypes.c_size_t * 64)]

            kernel = ctypes.WinDLL('kernel32', use_last_error=True)
            ntdll = ctypes.WinDLL('ntdll')
            kernel.CreateFileW.restype = wintypes.HANDLE
            kernel.CreateFileW.argtypes = [wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, ctypes.c_void_p, wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE]
            kernel.CloseHandle.argtypes = [wintypes.HANDLE]
            invalid = wintypes.HANDLE(-1).value
            iosb = IoStatusBlock()
            info = FilePids()
            for lock in presence.glob('*.lock'):
                if not re.fullmatch(r'[a-zA-Z0-9-]+', lock.stem):
                    continue
                try:
                    # Antigravity locks a byte range on its active conversation lock file;
                    # reading one byte skips historical unlocked files without querying ntdll.
                    with lock.open('rb') as stream:
                        stream.read(1)
                    continue
                except PermissionError:
                    pass
                except OSError:
                    continue
                handle = kernel.CreateFileW(str(lock), 0x80, 7, None, 3, 0, None)
                if handle in (None, invalid):
                    continue
                try:
                    if ntdll.NtQueryInformationFile(wintypes.HANDLE(handle), ctypes.byref(iosb), ctypes.byref(info), ctypes.sizeof(info), 47) == 0 and info.count:
                        locks[lock.stem] = [int(info.pids[i]) for i in range(min(int(info.count), 64))]
                finally:
                    kernel.CloseHandle(handle)
            return locks
        result = subprocess.run(['lsof', '-F', 'pn', '--', str(presence)], capture_output=True, text=True, timeout=4)
        pid = None
        resolved = presence.resolve()
        for line in result.stdout.splitlines():
            if line.startswith('p') and line[1:].isdigit():
                pid = int(line[1:])
            elif pid and line.startswith('n'):
                candidate = pathlib.Path(line[1:])
                if candidate.suffix == '.lock' and re.fullmatch(r'[a-zA-Z0-9-]+', candidate.stem):
                    try:
                        if candidate.parent.resolve() == resolved:
                            locks.setdefault(candidate.stem, []).append(pid)
                    except OSError:
                        pass
    except Exception:
        return {}
    return locks


def antigravity_sessions(home):
    root = home / '.gemini/antigravity-cli'
    summaries = {}
    database = root / 'conversation_summaries.db'
    if database.exists():
        try:
            with contextlib.closing(sqlite3.connect(database.as_uri() + '?mode=ro', uri=True, timeout=2)) as db:
                db.row_factory = sqlite3.Row
                for row in db.execute('select conversation_id, title, workspace_uris, parent_conversation_id from conversation_summaries'):
                    cid = row['conversation_id'] or ''
                    if not re.fullmatch(r'[a-zA-Z0-9-]+', cid):
                        continue
                    try:
                        uris = json.loads(row['workspace_uris'] or '[]')
                    except ValueError:
                        uris = []
                    cwd = next((uri_path(u) for u in uris if isinstance(uris, list) and uri_path(u)), '')
                    summaries[cid] = {'id': cid, 'title': row['title'] or '', 'cwd': cwd, 'subagent': bool(row['parent_conversation_id'])}
        except sqlite3.Error:
            pass
    usage = {}
    usage_dir = root / 'quad-usage'
    if usage_dir.exists():
        for path in usage_dir.glob('*.json'):
            try:
                usage[path.stem] = json.loads(path.read_text(encoding='utf-8'))
            except (OSError, ValueError):
                pass
    return {'summaries': summaries, 'locks': antigravity_locks(root), 'usage': usage}


def choose_antigravity(terminal, data, tree):
    summaries = (data or {}).get('summaries') or {}
    locks = (data or {}).get('locks') or {}
    usage = (data or {}).get('usage') or {}
    matches = []
    for cid, pids in locks.items():
        if (summaries.get(cid) or {}).get('subagent'):
            continue
        depths = [d for pid in pids if (d := distance(pid, terminal.get('pid'), tree)) is not None]
        if depths:
            matches.append((min(depths), cid))
    chosen = None
    if matches:
        matches.sort(key=lambda pair: pair[0])
        if len(matches) == 1 or matches[0][0] < matches[1][0]:
            chosen = matches[0][1]
    if not chosen and terminal.get('state', 'live') == 'live' and is_antigravity(terminal):
        local_id = (terminal.get('address') or '').rsplit('/', 1)[-1]
        snap = usage.get(local_id) or {}
        cid = snap.get('conversation_id') or ''
        if (
            isinstance(cid, str)
            and re.fullmatch(r'[a-zA-Z0-9-]+', cid)
            and not locks.get(cid)
            and not (summaries.get(cid) or {}).get('subagent')
            and (snap.get('mtime') or 0) >= (terminal.get('created_ms') or 0)
        ):
            chosen = cid
    if not chosen or not re.fullmatch(r'[a-zA-Z0-9-]+', chosen):
        return None
    info = summaries.get(chosen) or {}
    cwd = clean_path(info.get('cwd') or (terminal.get('foreground') or {}).get('cwd') or terminal.get('cwd'))
    return {'id': chosen, 'title': info.get('title') or '', 'cwd': cwd}


def records(path):
    if not path.exists():
        zipped = pathlib.Path(str(path) + '.zst')
        if not zipped.exists():
            raise FileNotFoundError(path)
        from compression import zstd
        stream = zstd.open(zipped, 'rt', encoding='utf-8')
    else:
        stream = path.open(encoding='utf-8')
    with stream:
        for line in stream:
            try:
                yield json.loads(line)
            except ValueError:
                continue


def recent_records(path):
    with path.open('rb') as stream:
        position = stream.seek(0, 2)
        remainder = b''
        while position:
            size = min(position, 65536)
            position -= size
            stream.seek(position)
            lines = (stream.read(size) + remainder).split(b'\n')
            remainder = lines[0]
            for line in reversed(lines[1:]):
                try:
                    yield json.loads(line)
                except ValueError:
                    pass
        if remainder:
            try:
                yield json.loads(remainder)
            except ValueError:
                pass


def conversation_metadata(path, agent):
    response_at = started_at = None
    response_text = ''
    reverse = path.exists()
    for event in recent_records(path) if reverse else records(path):
        timestamp = event.get('timestamp') or (event.get('created_at') if agent == 'antigravity' else None)
        if not timestamp:
            continue
        if agent == 'antigravity':
            if event.get('source') == 'MODEL' and event.get('type') == 'PLANNER_RESPONSE' and event.get('status') == 'DONE':
                text = (event.get('content') or '').strip()
                if text and (response_at is None or not reverse):
                    response_at = timestamp
                    response_text = text[:2000]
            elif event.get('source') == 'USER_EXPLICIT' and event.get('type') == 'USER_INPUT':
                text = antigravity_user_text(event.get('content'))
                if visible_user(text) and (started_at is None or not reverse):
                    started_at = timestamp
            if reverse and response_at and started_at:
                break
            continue
        data = (event.get('payload') if agent == 'codex' else event.get('message')) or {}
        if agent == 'codex':
            if event.get('type') == 'event_msg' and data.get('type') == 'task_started' and (started_at is None or not reverse):
                started_at = timestamp
            if event.get('type') == 'event_msg' and data.get('type') == 'item_completed':
                data = data.get('item') or {}
                if data.get('type') != 'AgentMessage':
                    continue
                role = 'assistant'
            elif event.get('type') == 'event_msg' and data.get('type') == 'agent_message':
                data = {**data, 'content': data.get('message', '')}
                role = 'assistant'
            elif event.get('type') == 'response_item' and data.get('type') == 'message':
                role = data.get('role')
            else:
                continue
        else:
            if event.get('isSidechain') or event.get('isMeta') or event.get('type') not in ('user', 'assistant'):
                continue
            role = data.get('role') or event['type']
        text = text_blocks(data.get('content'))
        if role == 'assistant' and (response_at is None or not reverse) and text.strip() and data.get('phase') not in ('analysis', 'reasoning') and data.get('channel') not in ('analysis', 'reasoning'):
            response_at = timestamp
            response_text = text.strip()[:2000]
        if agent != 'codex' and role == 'user' and (started_at is None or not reverse) and visible_user(text):
            started_at = timestamp
        if reverse and response_at and started_at:
            break
    return {'lastResponseAt': response_at, 'lastResponseText': response_text, 'turnStartedAt': started_at}


def text_blocks(content):
    if isinstance(content, str):
        return content
    chunks = []
    for part in content or []:
        if part.get('type') in ('text', 'input_text', 'output_text'):
            chunks.append(part.get('text', ''))
        elif part.get('type') in ('image', 'input_image'):
            chunks.append('[Image]')
    return '\n'.join(chunks)


def visible_user(text, metadata=None):
    kinds = (metadata or {}).get('content_item_kinds')
    if kinds and not any(k.startswith('user.') for k in kinds):
        return False
    hidden = ('# AGENTS.md instructions', '<environment_context>', '<turn_aborted>', '<user_instructions>', '<system-reminder>', '<local-command', '<command-name>', '<task-notification>', '<reason-message', '[Request interrupted', 'This session is being continued from a previous conversation')
    return bool(text.strip()) and not text.lstrip().startswith(hidden)


def cursor_user_text(text):
    query = re.search(r'<user_query>\s*([\s\S]*?)\s*</user_query>', text)
    if query: text = query.group(1)
    wrapped = re.fullmatch(r'\s*<hc\b[^>]*>([\s\S]*)</hc>\s*', text)
    return wrapped.group(1).strip() if wrapped else text.strip()


def antigravity_user_text(text):
    text = text or ''
    request = re.match(
        r'^\s*<USER_REQUEST>\r?\n?([\s\S]*?)\r?\n?</USER_REQUEST>(?:\s*<(?:ADDITIONAL_METADATA|USER_SETTINGS_CHANGE)>[\s\S]*)?\s*$',
        text,
    )
    if request:
        text = request.group(1)
    wrapped = re.fullmatch(r'\s*<hc\b[^>]*>([\s\S]*)</hc>\s*', text)
    return wrapped.group(1).strip() if wrapped else text.strip()


def tool_label(name):
    name = (name or '').lower()
    if any(word in name for word in ('exec_command', 'shell', 'bash', 'commandexecution', 'run_command')):
        return 'activity_command'
    if any(word in name for word in ('apply_patch', 'filechange', 'edit', 'write')):
        return 'activity_edit'
    if any(word in name for word in ('search', 'web', 'browse')):
        return 'search'
    if any(word in name for word in ('read', 'view', 'get_file')):
        return 'activity_read'
    return 'activity_tool'


def line_records(path, start, end):
    """Yield (byte offset, record) for lines that start in [start, end)."""
    with path.open('rb') as stream:
        offset = start
        if start:
            # Skip the rest of the line that contains start - 1.
            stream.seek(start - 1)
            offset = start - 1 + len(stream.readline())
        else:
            stream.seek(0)
        while offset < end:
            line = stream.readline()
            if not line:
                break
            position = offset
            offset += len(line)
            try:
                yield position, json.loads(line)
            except ValueError:
                continue


def read_conversation(path, agent, before=None):
    if not path.exists():
        # Compressed rollouts cannot be read backwards.
        return conversation_page(*parse_conversation(enumerate(records(path)), agent)[:2], before, False)
    # Only the newest page is shown, so parse a tail window and grow it until it
    # holds enough messages and a point where tool activity resets.
    end = path.stat().st_size if before is None else min(before, path.stat().st_size)
    window = 1 << 20
    while True:
        start = max(0, end - window)
        messages, activity, reset = parse_conversation(line_records(path, start, end), agent)
        if start == 0:
            return conversation_page(messages, activity, None, False)
        if len(messages) > 61 and (reset or before is not None):
            # The first message may repeat one just outside the window.
            return conversation_page(messages[1:], activity, None, True)
        window *= 4


def conversation_page(messages, activity, before, truncated):
    eligible = [m for m in messages if before is None or m['ordinal'] < before]
    page = eligible[-60:]
    budget = 360000
    result = []
    for message in reversed(page):
        message['text'] = message['text'][:100000]
        if result and len(message['text']) > budget:
            break
        result.append(message)
        budget -= len(message['text'])
    result.reverse()
    return {'messages': result, 'hasMore': truncated or len(eligible) > len(result), 'before': result[0]['ordinal'] if result else None, 'activity': activity}


def parse_conversation(events, agent):
    messages = []
    seen = set()
    active_tools = {}
    activity = None
    reset = agent == 'cursor'
    for ordinal, event in events:
        timestamp = event.get('timestamp')
        if agent == 'antigravity':
            timestamp = timestamp or event.get('created_at')
            source, kind, status = event.get('source'), event.get('type'), event.get('status')
            if source == 'MODEL' and kind == 'GENERIC':
                if active_tools:
                    completed = active_tools.pop(next(iter(active_tools)))
                    activity = next(iter(active_tools.values())) if active_tools else {**completed, 'state': 'completed', 'timestamp': timestamp}
                continue
            if source == 'USER_EXPLICIT' and kind == 'USER_INPUT':
                role = 'user'
                text = antigravity_user_text(event.get('content'))
                if not visible_user(text):
                    continue
                phase = None
            elif source == 'MODEL' and kind == 'PLANNER_RESPONSE' and status == 'DONE':
                role = 'assistant'
                calls = [c for c in (event.get('tool_calls') or []) if isinstance(c, dict)]
                for index, call in enumerate(calls):
                    active_tools[f'{ordinal}:{index}'] = {'label': tool_label(call.get('name')), 'state': 'running', 'timestamp': timestamp}
                if active_tools:
                    activity = next(iter(active_tools.values()))
                text = event.get('content') or ''
                phase = 'commentary' if calls else 'final_answer'
            else:
                continue
            step = event.get('step_index')
            key = f'agy-{step}' if step is not None else f'agy-{ordinal}'
        elif agent == 'cursor':
            data = event.get('message') or {}
            role = event.get('role') or data.get('role')
            if event.get('isSidechain') or event.get('isMeta') or data.get('phase') in ('analysis', 'reasoning') or data.get('channel') in ('analysis', 'reasoning'):
                continue
            text = text_blocks(data.get('content'))
            if role == 'user':
                text = cursor_user_text(text)
                if not visible_user(text): continue
            key = event.get('id') or 'cursor-' + str(ordinal)
            phase = None
        elif agent == 'codex':
            data = event.get('payload') or {}
            kind = data.get('type')
            if event.get('type') == 'event_msg':
                item = data.get('item') or {}
                if kind in ('task_started', 'task_complete', 'turn_aborted'):
                    active_tools.clear()
                    activity = None
                    reset = True
                if kind == 'item_completed' and item.get('type') == 'CommandExecution':
                    activity = {'label': 'activity_command', 'state': 'completed', 'timestamp': timestamp}
                if kind == 'item_completed' and item.get('type') == 'AgentMessage':
                    data = {**item, 'type': 'message', 'role': 'assistant'}
                elif kind == 'agent_message':
                    data = {'type': 'message', 'role': 'assistant', 'content': data.get('message', ''), 'id': data.get('id'), 'phase': data.get('phase')}
                else:
                    continue
            elif event.get('type') != 'response_item':
                continue
            kind = data.get('type')
            if kind in ('function_call', 'custom_tool_call'):
                call_id = data.get('call_id') or data.get('id') or str(ordinal)
                activity = {'label': tool_label(data.get('name')), 'state': 'running', 'timestamp': timestamp}
                active_tools[call_id] = activity
                continue
            if kind in ('function_call_output', 'custom_tool_call_output'):
                completed = active_tools.pop(data.get('call_id'), None)
                if active_tools:
                    activity = next(reversed(active_tools.values()))
                elif completed:
                    activity = {**completed, 'state': 'completed', 'timestamp': timestamp}
                continue
            if kind != 'message':
                continue
            role = data.get('role')
            if data.get('phase') in ('analysis', 'reasoning') or data.get('channel') in ('analysis', 'reasoning'):
                continue
            text = text_blocks(data.get('content'))
            if role == 'user' and not visible_user(text, data.get('internal_chat_message_metadata_passthrough')):
                continue
            key = data.get('id') or str(ordinal)
            phase = data.get('phase')
        else:
            if event.get('isSidechain') or event.get('isMeta') or event.get('type') not in ('user', 'assistant'):
                continue
            data = event.get('message') or {}
            role = data.get('role') or event['type']
            content = data.get('content')
            for part in content if isinstance(content, list) else []:
                if part.get('type') == 'tool_use':
                    activity = {'label': tool_label(part.get('name')), 'state': 'running', 'timestamp': timestamp}
                    active_tools[part.get('id')] = activity
                elif part.get('type') == 'tool_result':
                    completed = active_tools.pop(part.get('tool_use_id'), None)
                    if active_tools:
                        activity = next(reversed(active_tools.values()))
                    elif completed:
                        activity = {**completed, 'state': 'completed', 'timestamp': timestamp}
            text = text_blocks(content)
            if role == 'user' and not visible_user(text):
                continue
            key = event.get('uuid') or str(ordinal)
            phase = None
        if role not in ('user', 'assistant') or not text.strip() or key in seen:
            continue
        seen.add(key)
        if role == 'user' or phase in ('final', 'final_answer'):
            active_tools.clear()
            activity = None
            reset = True
        # Some Codex versions persist both an event and a response item without a shared ID.
        if messages and role == 'assistant' and messages[-1]['role'] == role and messages[-1]['text'] == text:
            continue
        messages.append({'id': key, 'ordinal': ordinal, 'role': role, 'text': text, 'phase': phase, 'timestamp': timestamp})
    return messages, activity, reset


def collect(request, home=None):
    home = home or pathlib.Path.home()
    terminals = request.get('terminals', [])
    bindings = read_bindings(home)
    try:
        cursor_processes = process_table() if bindings else {}
    except Exception:
        cursor_processes = {}
    codex = []
    try:
        if any((t.get('status') or {}).get('app') == 'codex' for t in terminals):
            codex = codex_sessions(home)
    except Exception:
        pass
    claude = []
    antigravity = {}
    tree = {}
    need_claude = any(is_claude(t) for t in terminals)
    need_antigravity = any(is_antigravity(t) for t in terminals)
    if need_claude or need_antigravity:
        tree = parents()
    if need_claude:
        for path in (home / '.claude/sessions').glob('*.json'):
            try:
                # Claude Code can rewrite this file in place with shorter JSON and
                # leave the old tail behind, so read only the first object.
                claude.append(json.JSONDecoder().raw_decode(path.read_text(encoding='utf-8').lstrip())[0])
            except (ValueError, OSError):
                pass
    if need_antigravity:
        antigravity = antigravity_sessions(home)
    result = []
    for terminal in terminals:
        cursor = matching_binding(terminal, bindings, cursor_processes)
        if cursor:
            sid = cursor['sessionId']
            item = {'address': terminal['address'], 'agent': 'cursor', 'sessionId': sid,
                    'project': basename(cursor['cwd']), 'workingCwd': cursor['cwd'],
                    'sessionTitle': terminal.get('title') or 'Cursor', 'cursorState': cursor['state'],
                    'cursorGeneration': cursor.get('generation'), 'cursorPrompt': cursor_user_text(cursor.get('prompt', '')),
                    'lastResponseAt': cursor.get('replyAt'), 'turnStartedAt': cursor.get('promptAt'),
                    'lastResponseText': cursor.get('reply', '').strip()[:2000],
                    'conversation': {'messages': [], 'hasMore': False}}
            if request.get('conversationFor') == terminal['address']:
                try:
                    if cursor.get('transcript'):
                        path = pathlib.Path(cursor['transcript']).resolve()
                        if not path.is_relative_to((home / '.cursor/projects').resolve()) or path.name != sid + '.jsonl' or 'agent-transcripts' not in path.parts:
                            raise ValueError('Outside Cursor transcripts')
                        item['conversation'] = read_conversation(path, 'cursor', request.get('before'))
                    chat = item['conversation']
                    if request.get('before') is None:
                        for message in reversed(chat['messages']):
                            if message['role'] == 'assistant' and not message.get('timestamp'):
                                message['timestamp'] = cursor.get('replyAt'); break
                        activity = cursor.get('activity')
                        chat['activity'] = {'label': tool_label(activity['name']), 'state': activity['state'], 'timestamp': activity['timestamp']} if activity else None
                except Exception:
                    item['conversation'] = {'messages': [], 'hasMore': False, 'unavailable': 'transcript_unavailable'}
            result.append(item)
            continue
        app = (terminal.get('status') or {}).get('app', '')
        if not app and is_claude(terminal):
            app = 'claude-code'
        elif not app and is_antigravity(terminal):
            app = 'antigravity'
        elif app == 'agy':
            app = 'antigravity'
        title, project = title_parts(terminal.get('title')) if app == 'codex' else ('', '')
        item = {'address': terminal['address'], 'project': project or basename(terminal.get('cwd')), 'sessionTitle': title, 'conversation': {'messages': [], 'hasMore': False, 'unavailable': 'session_unavailable'}}
        session = (
            choose_codex(terminal, codex) if app == 'codex'
            else choose_antigravity(terminal, antigravity, tree) if app == 'antigravity'
            else choose_claude(terminal, claude, tree) if app in ('claude', 'claude-code')
            else None
        )
        if session:
            sid = session.get('id') or session['sessionId']
            cwd = clean_path(session.get('cwd'))
            item.update(project=basename(cwd), workingCwd=cwd, sessionId=sid, sessionTitle=title or session.get('name') or session.get('title') or '')
            if app in ('claude', 'claude-code'):
                # 'shell' means the turn ended while a background command still runs.
                item.update(claudeStatus=session.get('status'), claudeStatusAt=session.get('statusUpdatedAt'))
                if not (terminal.get('status') or {}).get('app'):
                    item['agent'] = 'claude-code'
                if session.get('parked'):
                    item['parked'] = True
            elif app == 'antigravity' and not (terminal.get('status') or {}).get('app'):
                item['agent'] = 'antigravity'
            item['conversation'] = {'messages': [], 'hasMore': False}
            try:
                if app == 'codex':
                    path = pathlib.Path(session['rollout_path'])
                    allowed = home / '.codex/sessions'
                elif app == 'antigravity':
                    logs = home / '.gemini/antigravity-cli/brain' / sid / '.system_generated/logs'
                    path = logs / 'transcript_full.jsonl'
                    if not path.exists():
                        path = logs / 'transcript.jsonl'
                    allowed = home / '.gemini/antigravity-cli/brain'
                else:
                    path = next((home / '.claude/projects').glob('*/' + sid + '.jsonl'))
                    allowed = home / '.claude/projects'
                if not path.resolve().is_relative_to(allowed.resolve()):
                    raise ValueError('Outside session directory')
                item.update(conversation_metadata(path, app))
                if request.get('conversationFor') == terminal['address']:
                    item['conversation'] = read_conversation(path, app, request.get('before'))
            except Exception:
                item['conversation'] = {'messages': [], 'hasMore': False, 'unavailable': 'transcript_unavailable'}
        result.append(item)
    return result


if __name__ == '__main__':
    sys.stdin.reconfigure(encoding='utf-8')
    request = json.load(sys.stdin)
    print(json.dumps(collect(request), ensure_ascii=True))
