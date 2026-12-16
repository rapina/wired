//! Ported from tests/test_session_reader.py.

use serde_json::{json, Value};
use std::path::Path;
use wired_reader::collect::{choose_codex, codex_sessions, collect, Request};
use wired_reader::conversation::{read_conversation, Cache, Meta};

fn write_jsonl(path: &Path, events: &[Value]) {
    let lines: Vec<String> = events.iter().map(|e| e.to_string()).collect();
    std::fs::write(path, lines.join("\n")).unwrap();
}

fn conversation(events: &[Value], agent: &str, before: Option<u64>) -> Value {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("session.jsonl");
    write_jsonl(&path, events);
    read_conversation(&path, agent, before).unwrap()
}

fn metadata(events: &[Value], agent: &str) -> Meta {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("session.jsonl");
    write_jsonl(&path, events);
    Cache::default().metadata(&path, agent).unwrap()
}

fn message(role: &str, text: &str, extra: Value) -> Value {
    let kind = if role == "user" { "input_text" } else { "output_text" };
    let mut payload = json!({"type": "message", "role": role, "content": [{"type": kind, "text": text}]});
    for (k, v) in extra.as_object().unwrap() {
        payload[k] = v.clone();
    }
    json!({"type": "response_item", "payload": payload})
}

fn stamped(mut event: Value, at: &str) -> Value {
    event["timestamp"] = json!(at);
    event
}

fn texts(page: &Value) -> Vec<String> {
    page["messages"].as_array().unwrap().iter().map(|m| m["text"].as_str().unwrap().to_string()).collect()
}

#[test]
fn response_time_ignores_newer_user_tools_and_reasoning() {
    let events = [
        stamped(message("assistant", "answer", json!({})), "2026-01-01T10:00:00Z"),
        json!({"type": "event_msg", "timestamp": "2026-01-01T11:00:00Z", "payload": {"type": "task_started"}}),
        stamped(message("user", "next", json!({})), "2026-01-01T11:00:01Z"),
        stamped(message("assistant", "private", json!({"phase": "analysis"})), "2026-01-01T11:00:02Z"),
    ];
    let meta = metadata(&events, "codex");
    assert_eq!(meta.response_at, Some(json!("2026-01-01T10:00:00Z")));
    assert_eq!(meta.response_text, "answer");
    assert_eq!(meta.started_at, Some(json!("2026-01-01T11:00:00Z")));
}

#[test]
fn claude_turn_time_ignores_tool_result_user_records() {
    let events = [
        json!({"type": "user", "timestamp": "2026-01-01T10:00:00Z", "message": {"content": "question"}}),
        json!({"type": "assistant", "timestamp": "2026-01-01T10:00:10Z", "message": {"content": [{"type": "text", "text": "answer"}]}}),
        json!({"type": "user", "timestamp": "2026-01-01T10:00:20Z", "message": {"content": [{"type": "tool_result", "content": "debug"}]}}),
    ];
    let meta = metadata(&events, "claude-code");
    assert_eq!(meta.response_at, Some(json!("2026-01-01T10:00:10Z")));
    assert_eq!(meta.started_at, Some(json!("2026-01-01T10:00:00Z")));
}

#[test]
fn notification_preview_uses_latest_visible_answer_and_is_bounded() {
    let answer = "한글😀".repeat(1000);
    let events = [
        stamped(message("assistant", "old", json!({})), "2026-01-01T10:00:00Z"),
        json!({"type": "event_msg", "timestamp": "2026-01-01T10:01:00Z", "payload": {"type": "agent_message", "message": answer}}),
        stamped(message("assistant", "hidden", json!({"channel": "analysis"})), "2026-01-01T10:02:00Z"),
    ];
    let meta = metadata(&events, "codex");
    assert_eq!(meta.response_text, answer.chars().take(2000).collect::<String>());
    assert_eq!(meta.response_at, Some(json!("2026-01-01T10:01:00Z")));
    assert_eq!(metadata(&[], "codex").response_text, "");
}

#[test]
fn metadata_resumes_where_the_last_scan_stopped() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("session.jsonl");
    let first = [
        json!({"type": "event_msg", "timestamp": "t1", "payload": {"type": "task_started"}}),
        stamped(message("assistant", "one", json!({})), "t2"),
    ];
    write_jsonl(&path, &first);
    let mut cache = Cache::default();
    assert_eq!(cache.metadata(&path, "codex").unwrap().response_text, "one");
    // Append a reply without a new turn start: the turn time must come from the cache.
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push('\n');
    text.push_str(&stamped(message("assistant", "two", json!({})), "t3").to_string());
    std::fs::write(&path, text).unwrap();
    let meta = cache.metadata(&path, "codex").unwrap();
    assert_eq!((meta.response_text.as_str(), meta.started_at), ("two", Some(json!("t1"))));
}

#[test]
fn chat_keeps_only_visible_user_and_assistant_messages() {
    let events = [
        message("user", "# AGENTS.md instructions\nprivate context", json!({})),
        message("developer", "internal", json!({})),
        message("user", "한글 질문", json!({"internal_chat_message_metadata_passthrough": {"content_item_kinds": ["user.text"]}})),
        json!({"type": "response_item", "payload": {"type": "custom_tool_call_output", "output": "debug output"}}),
        message("assistant", "internal reasoning", json!({"phase": "analysis"})),
        message("assistant", "진행 설명", json!({"phase": "commentary", "id": "progress"})),
        message("assistant", "답변", json!({"phase": "final_answer", "id": "answer"})),
        message("assistant", "답변", json!({"phase": "final_answer", "id": "answer"})),
    ];
    let page = conversation(&events, "codex", None);
    let pairs: Vec<(String, String)> = page["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["role"].as_str().unwrap().into(), m["text"].as_str().unwrap().into()))
        .collect();
    assert_eq!(
        pairs,
        vec![("user".into(), "한글 질문".into()), ("assistant".into(), "진행 설명".into()), ("assistant".into(), "답변".into())]
    );
}

#[test]
fn history_pagination_does_not_duplicate_or_omit_messages() {
    let events: Vec<Value> = (0..100).map(|i| message("user", &i.to_string(), json!({"id": i.to_string()}))).collect();
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("session.jsonl");
    write_jsonl(&path, &events);
    let latest = read_conversation(&path, "codex", None).unwrap();
    let earlier = read_conversation(&path, "codex", latest["before"].as_u64()).unwrap();
    assert_eq!(latest["hasMore"], true);
    assert_eq!(earlier["hasMore"], false);
    let all: Vec<String> = texts(&earlier).into_iter().chain(texts(&latest)).collect();
    assert_eq!(all, (0..100).map(|i| i.to_string()).collect::<Vec<_>>());
}

#[test]
fn claude_ignores_tools_thinking_and_background_agent_messages() {
    let events = [
        json!({"type": "user", "uuid": "u", "message": {"role": "user", "content": "질문"}}),
        json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "content": "debug"}]}}),
        json!({"type": "assistant", "uuid": "a", "message": {"role": "assistant", "content": [{"type": "thinking", "thinking": "private"}, {"type": "text", "text": "답변"}, {"type": "tool_use", "input": {}}]}}),
        json!({"type": "assistant", "isSidechain": true, "message": {"content": "other agent"}}),
    ];
    assert_eq!(texts(&conversation(&events, "claude-code", None)), vec!["질문", "답변"]);
}

#[test]
fn codex_live_message_event_is_visible_once() {
    let item = json!({"type": "AgentMessage", "id": "progress", "phase": "commentary", "content": [{"type": "text", "text": "파일을 확인하고 있습니다."}]});
    let events = [
        message("user", "확인해줘", json!({})),
        json!({"type": "event_msg", "payload": {"type": "item_completed", "item": item}}),
        message("assistant", "파일을 확인하고 있습니다.", json!({"id": "progress", "phase": "commentary"})),
    ];
    assert_eq!(texts(&conversation(&events, "codex", None)), vec!["확인해줘", "파일을 확인하고 있습니다."]);
}

#[test]
fn activity_tracks_tools_without_returning_commands_or_reasoning() {
    let call = json!({"type": "response_item", "timestamp": "2026-01-01T00:00:00Z", "payload": {"type": "function_call", "name": "exec_command", "call_id": "tool1", "arguments": "private command"}});
    let mut events = vec![
        message("user", "확인", json!({})),
        call,
        json!({"type": "response_item", "payload": {"type": "reasoning", "text": "private reasoning"}}),
    ];
    let live = conversation(&events, "codex", None);
    assert_eq!(live["activity"]["label"], "activity_command");
    assert_eq!(live["activity"]["state"], "running");
    assert!(!live.to_string().contains("private"));
    events.push(
        json!({"type": "response_item", "payload": {"type": "function_call_output", "call_id": "tool1", "output": "private output"}}),
    );
    assert_eq!(conversation(&events, "codex", None)["activity"]["state"], "completed");
    events.push(message("assistant", "끝", json!({"phase": "final_answer"})));
    assert!(conversation(&events, "codex", None)["activity"].is_null());
}

#[test]
fn claude_tools_expose_activity_not_debug_output() {
    let mut events = vec![
        json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "t", "name": "Edit", "input": {"path": "private"}}]}}),
    ];
    let live = conversation(&events, "claude-code", None);
    assert_eq!(live["messages"], json!([]));
    assert_eq!(live["activity"]["label"], "activity_edit");
    events.push(json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t", "content": "private debug"}]}}));
    assert_eq!(conversation(&events, "claude-code", None)["activity"]["state"], "completed");
}

#[test]
fn long_transcript_reads_tail_window_like_full_scan() {
    // Large filler records push early turns outside the first tail window.
    let filler = json!({"type": "response_item", "payload": {"type": "reasoning", "text": "x".repeat(100000)}});
    let mut events = Vec::new();
    for turn in 0..80 {
        events.push(json!({"type": "event_msg", "payload": {"type": "task_started"}}));
        events.push(message("user", &format!("q{turn}"), json!({"id": format!("q{turn}")})));
        events.push(filler.clone());
        events.push(message("assistant", &format!("a{turn}"), json!({"id": format!("a{turn}")})));
    }
    events.push(json!({"type": "event_msg", "payload": {"type": "task_started"}}));
    events.push(message("user", "last", json!({"id": "last"})));
    events.push(
        json!({"type": "response_item", "timestamp": "t", "payload": {"type": "function_call", "name": "apply_patch", "call_id": "c"}}),
    );
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("session.jsonl");
    write_jsonl(&path, &events);
    let latest = read_conversation(&path, "codex", None).unwrap();
    assert_eq!(latest["hasMore"], true);
    assert_eq!(latest["activity"]["label"], "activity_edit");
    let mut all = texts(&latest);
    assert_eq!(all.last().unwrap(), "last");
    let mut before = latest["before"].as_u64();
    while let Some(cursor) = before {
        let page = read_conversation(&path, "codex", Some(cursor)).unwrap();
        all = texts(&page).into_iter().chain(all).collect();
        before = if page["hasMore"] == true { page["before"].as_u64() } else { None };
    }
    let mut expected: Vec<String> = (0..80).flat_map(|t| [format!("q{t}"), format!("a{t}")]).collect();
    expected.push("last".into());
    assert_eq!(all, expected);
}

#[test]
fn current_title_overrides_old_launch_folder_and_ambiguity_rejects() {
    let folder = tempfile::tempdir().unwrap();
    let home = folder.path();
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    let db = rusqlite::Connection::open(home.join(".codex/state_5.sqlite")).unwrap();
    db.execute_batch(
        "create table threads (id, name, title, cwd, rollout_path, thread_source, source, archived);
         insert into threads values ('atlas', '', 'Windows에서 재현 확인', 'D:\\work\\atlas-core', 'a', 'user', 'cli', 0);
         insert into threads values ('orbit', '', '패키지 업로드', 'D:\\work\\orbit-api', 'b', 'user', 'cli', 0);
         insert into threads values ('same1', '', 'same', 'D:\\work\\x', 'c', 'user', 'cli', 0);
         insert into threads values ('same2', '', 'same', 'D:\\work\\x', 'd', 'user', 'cli', 0);",
    )
    .unwrap();
    drop(db);
    let sessions = codex_sessions(home);
    let terminal = json!({"title": "⠧ Windows에서 재현 확인 | atlas-core", "cwd": "D:\\work\\orbit-api", "labels": {"quad.agent": "codex", "quad.session": "orbit"}});
    assert!(choose_codex(&terminal, &sessions).is_some());
    assert!(choose_codex(&json!({"title": "same | x"}), &sessions).is_none());
    assert!(choose_codex(&json!({"title": "", "cwd": "D:\\work\\x"}), &sessions).is_none());
}

#[test]
fn claude_session_file_with_leftover_tail_still_matches() {
    let folder = tempfile::tempdir().unwrap();
    let home = folder.path();
    std::fs::create_dir_all(home.join(".claude/sessions")).unwrap();
    std::fs::create_dir_all(home.join(".claude/projects/p")).unwrap();
    let session = json!({"pid": 4242, "sessionId": "sid", "cwd": "/work/p", "status": "shell", "statusUpdatedAt": 5});
    std::fs::write(home.join(".claude/sessions/4242.json"), format!("{session}}}")).unwrap();
    std::fs::write(home.join(".claude/projects/p/sid.jsonl"), "").unwrap();
    for status in [json!({"app": "claude-code"}), Value::Null] {
        let terminal = json!({"address": "t1", "pid": 1, "status": status, "labels": {"quad.agent": "claude", "quad.session": "sid"}});
        let request = Request { terminals: vec![terminal], conversation_for: None, before: None };
        let item = &collect(&request, home, &mut Cache::default())[0];
        assert_eq!(
            (item["sessionId"].as_str(), item["claudeStatus"].as_str(), item["claudeStatusAt"].as_i64()),
            (Some("sid"), Some("shell"), Some(5))
        );
        assert_eq!(item["agent"].is_null(), !status.is_null());
    }
}

#[test]
fn antigravity_transcript_extracts_visible_messages_and_tool_activity() {
    let mut events = vec![
        json!({"step_index": 0, "source": "SYSTEM_SDK", "type": "USER_INPUT", "status": "DONE", "created_at": "2026-11-30T00:00:00Z", "content": "<USER_REQUEST>\nhook banner\n</USER_REQUEST>"}),
        json!({"step_index": 1, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE", "created_at": "2026-11-30T00:01:00Z", "content": "<USER_REQUEST>\n태그 </USER_REQUEST> 포함 질문\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nlocal time\n</ADDITIONAL_METADATA>"}),
        json!({"step_index": 2, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": "2026-11-30T00:01:05Z", "thinking": "private reasoning", "content": "파일을 먼저 읽습니다.", "tool_calls": [{"name": "read_file"}, {"name": "run_command"}]}),
        json!({"step_index": 3, "source": "MODEL", "type": "GENERIC", "status": "DONE", "created_at": "2026-11-30T00:01:06Z", "content": "private file contents"}),
    ];
    let mid = conversation(&events, "antigravity", None);
    assert_eq!(texts(&mid), vec!["태그 </USER_REQUEST> 포함 질문", "파일을 먼저 읽습니다."]);
    assert_eq!(mid["activity"], json!({"label": "activity_command", "state": "running", "timestamp": "2026-11-30T00:01:05Z"}));
    assert!(!mid.to_string().contains("private"));
    events.push(json!({"step_index": 4, "source": "MODEL", "type": "GENERIC", "status": "DONE", "created_at": "2026-11-30T00:01:08Z", "content": "private command output"}));
    assert_eq!(conversation(&events, "antigravity", None)["activity"]["state"], "completed");
    events.push(json!({"step_index": 5, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": "2026-11-30T00:01:10Z", "thinking": "private", "content": "수정 완료했습니다."}));
    let done = conversation(&events, "antigravity", None);
    assert!(done["activity"].is_null());
    assert_eq!(texts(&done), vec!["태그 </USER_REQUEST> 포함 질문", "파일을 먼저 읽습니다.", "수정 완료했습니다."]);
    let meta = metadata(&events, "antigravity");
    assert_eq!(meta.response_at, Some(json!("2026-11-30T00:01:10Z")));
    assert_eq!(meta.response_text, "수정 완료했습니다.");
    assert_eq!(meta.started_at, Some(json!("2026-11-30T00:01:00Z")));
}

#[test]
fn collect_reads_antigravity_full_transcript_and_summary_db() {
    let folder = tempfile::tempdir().unwrap();
    let home = folder.path();
    let root = home.join(".gemini/antigravity-cli");
    let logs = root.join("brain/conv-1/.system_generated/logs");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::create_dir_all(root.join("quad-usage")).unwrap();
    std::fs::write(root.join("quad-usage/t9.json"), json!({"conversation_id": "conv-1", "mtime": 200}).to_string()).unwrap();
    let db = rusqlite::Connection::open(root.join("conversation_summaries.db")).unwrap();
    db.execute_batch(
        "create table conversation_summaries (conversation_id text, title text, workspace_uris text, parent_conversation_id text);
         insert into conversation_summaries values ('conv-1', 'Antigravity 지원', '[\"file:///C:/work/herdr-pocket\"]', '');",
    )
    .unwrap();
    drop(db);
    let step = |content: &str| json!({"step_index": 0, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": "2026-11-30T00:02:00Z", "content": content});
    std::fs::write(logs.join("transcript.jsonl"), step("짧게 잘림").to_string()).unwrap();
    std::fs::write(logs.join("transcript_full.jsonl"), step("전체 답변 원문").to_string()).unwrap();
    let terminal = json!({"address": "office/t9", "pid": 999999, "created_ms": 100, "state": "live", "cwd": "C:\\workspace", "status": {"app": "antigravity", "state": "done"}});
    let request = Request { terminals: vec![terminal], conversation_for: Some("office/t9".into()), before: None };
    let item = &collect(&request, home, &mut Cache::default())[0];
    assert_eq!(item["sessionId"], "conv-1");
    assert_eq!(item["project"], "herdr-pocket");
    assert_eq!(item["sessionTitle"], "Antigravity 지원");
    assert_eq!(item["conversation"]["messages"][0]["text"], "전체 답변 원문");
}

#[cfg(windows)]
#[test]
fn codex_rollout_with_extended_length_prefix_is_readable() {
    let folder = tempfile::tempdir().unwrap();
    let home = folder.path().canonicalize().unwrap();
    let home = Path::new(home.to_str().unwrap().trim_start_matches(r"\\?\"));
    let rollout = home.join(".codex/sessions/2026/01/01/rollout-a.jsonl");
    std::fs::create_dir_all(rollout.parent().unwrap()).unwrap();
    std::fs::write(&rollout, message("assistant", "완료", json!({})).to_string()).unwrap();
    let db = rusqlite::Connection::open(home.join(".codex/state_5.sqlite")).unwrap();
    db.execute("create table threads (id, name, title, cwd, rollout_path, thread_source, source, archived)", []).unwrap();
    db.execute(
        "insert into threads values ('a', '', 'demo', ?1, ?2, 'user', 'cli', 0)",
        [r"\\?\D:\work\demo".to_string(), format!(r"\\?\{}", rollout.display())],
    )
    .unwrap();
    drop(db);
    let terminal = json!({"address": "t1", "title": "demo | demo", "status": {"app": "codex"}});
    let request = Request { terminals: vec![terminal], conversation_for: Some("t1".into()), before: None };
    let item = &collect(&request, home, &mut Cache::default())[0];
    assert_eq!(item["conversation"]["messages"][0]["text"], "완료");
}

// Ported from tests/test_cursor_bridge.py.

#[test]
fn cursor_transcript_hides_wrappers_tools_and_reasoning_and_paginates() {
    let event = |role: &str, text: &str, extra: Value| {
        let mut message = json!({"content": [{"type": "text", "text": text}]});
        for (k, v) in extra.as_object().unwrap() {
            message[k] = v.clone();
        }
        json!({"role": role, "message": message})
    };
    let rows = vec![
        event("user", "<timestamp>private</timestamp><user_query>hello</user_query>", json!({})),
        event("assistant", "private", json!({"channel": "analysis"})),
        event("tool", "debug", json!({})),
        event("assistant", "answer", json!({})),
        event("user", "# AGENTS.md instructions", json!({})),
        json!({"role": "assistant", "message": {"content": [{"type": "thinking", "text": "secret"}]}}),
    ];
    let messages = conversation(&rows, "cursor", None)["messages"].clone();
    let texts: Vec<&str> = messages.as_array().unwrap().iter().map(|m| m["text"].as_str().unwrap()).collect();
    assert_eq!(texts, ["hello", "answer"]);
    // Ordinals are byte offsets of the line in the transcript.
    let answer: usize = rows[..3].iter().map(|r| r.to_string().len() + 1).sum();
    assert_eq!(messages[1]["id"], format!("cursor-{answer}"));
    let earlier = conversation(&rows, "cursor", Some(answer as u64));
    assert_eq!(earlier["messages"].as_array().unwrap().iter().map(|m| m["text"].clone()).collect::<Vec<_>>(), [json!("hello")]);
}
