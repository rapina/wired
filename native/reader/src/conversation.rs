//! Visible chat messages, tool activity and response times from transcripts.
//!
//! The rules match the Python reader this replaces: only user text and visible
//! assistant messages become messages, and tool calls only produce activity labels.

use crate::lines::{compressed_records, Backward};
use crate::text::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub const PAGE: usize = 60;
const PAGE_BUDGET: i64 = 360_000;
const MESSAGE_CHARS: usize = 100_000;

fn pick(source: &Value, keys: &[&str]) -> Value {
    let mut map = Map::new();
    if let Some(object) = source.as_object() {
        for key in keys {
            if let Some(value) = object.get(*key) {
                map.insert((*key).to_string(), value.clone());
            }
        }
    }
    Value::Object(map)
}

/// Keeps the parts of message content that can become chat text.
fn compact_content(content: Option<&Value>, claude: bool) -> Option<Value> {
    match content {
        Some(Value::Array(parts)) => Some(Value::Array(
            parts
                .iter()
                .filter_map(|part| match get_str(part, "type") {
                    Some("text" | "input_text" | "output_text") => Some(pick(part, &["type", "text"])),
                    Some("image" | "input_image") => Some(pick(part, &["type"])),
                    Some("tool_use") if claude => Some(pick(part, &["type", "id", "name"])),
                    Some("tool_result") if claude => Some(pick(part, &["type", "tool_use_id"])),
                    _ => None,
                })
                .collect(),
        )),
        Some(other) => Some(other.clone()),
        None => None,
    }
}

fn with_content(mut value: Value, source: &Value, claude: bool) -> Value {
    if let Some(content) = compact_content(get(source, "content"), claude) {
        value.as_object_mut().unwrap().insert("content".into(), content);
    }
    value
}

fn analysis(data: &Value) -> bool {
    is_one_of(get(data, "phase"), &["analysis", "reasoning"]) || is_one_of(get(data, "channel"), &["analysis", "reasoning"])
}

/// Drops records that cannot change the chat and trims the rest, so a long
/// window of tool output stays small in memory.
pub fn compact(agent: &str, event: Value) -> Option<Value> {
    match agent {
        "codex" => {
            let kind = get_str(&event, "type")?;
            let payload = get(&event, "payload").filter(|p| p.is_object()).cloned().unwrap_or(json!({}));
            let payload = match (kind, get_str(&payload, "type")) {
                ("event_msg", Some("task_started" | "task_complete" | "turn_aborted")) => pick(&payload, &["type"]),
                ("event_msg", Some("agent_message")) => pick(&payload, &["type", "message", "id", "phase"]),
                ("event_msg", Some("item_completed")) => {
                    let item = get(&payload, "item").cloned().unwrap_or(Value::Null);
                    let mut kept = with_content(
                        pick(&item, &["type", "id", "phase", "channel", "internal_chat_message_metadata_passthrough"]),
                        &item,
                        false,
                    );
                    if !item.is_object() {
                        kept = item;
                    }
                    json!({"type": "item_completed", "item": kept})
                }
                ("response_item", Some("function_call" | "custom_tool_call")) => pick(&payload, &["type", "call_id", "id", "name"]),
                ("response_item", Some("function_call_output" | "custom_tool_call_output")) => pick(&payload, &["type", "call_id"]),
                ("response_item", Some("message")) => with_content(
                    pick(&payload, &["type", "role", "phase", "channel", "id", "internal_chat_message_metadata_passthrough"]),
                    &payload,
                    false,
                ),
                _ => return None,
            };
            let mut kept = pick(&event, &["type", "timestamp"]);
            kept.as_object_mut().unwrap().insert("payload".into(), payload);
            Some(kept)
        }
        "cursor" => {
            let data = or(get(&event, "message"), None).cloned().unwrap_or(json!({}));
            if truthy(get(&event, "isSidechain")) || truthy(get(&event, "isMeta")) || analysis(&data) {
                return None;
            }
            let mut kept = pick(&event, &["timestamp", "role", "id"]);
            let message = with_content(pick(&data, &["role"]), &data, false);
            kept.as_object_mut().unwrap().insert("message".into(), message);
            Some(kept)
        }
        "antigravity" => {
            let source = get_str(&event, "source");
            let kind = get_str(&event, "type");
            let status = get_str(&event, "status");
            let relevant = matches!(
                (source, kind, status),
                (Some("MODEL"), Some("GENERIC"), _)
                    | (Some("USER_EXPLICIT"), Some("USER_INPUT"), _)
                    | (Some("MODEL"), Some("PLANNER_RESPONSE"), Some("DONE"))
            );
            if !relevant {
                return None;
            }
            let mut kept = pick(&event, &["timestamp", "created_at", "source", "type", "status", "content", "step_index"]);
            if let Some(Value::Array(calls)) = get(&event, "tool_calls") {
                let calls: Vec<Value> = calls.iter().filter(|c| c.is_object()).map(|c| pick(c, &["name"])).collect();
                kept.as_object_mut().unwrap().insert("tool_calls".into(), Value::Array(calls));
            }
            Some(kept)
        }
        _ => {
            if truthy(get(&event, "isSidechain")) || truthy(get(&event, "isMeta")) {
                return None;
            }
            if !is_one_of(get(&event, "type"), &["user", "assistant"]) {
                return None;
            }
            let mut kept = pick(&event, &["type", "timestamp", "uuid"]);
            let data = or(get(&event, "message"), None).cloned().unwrap_or(json!({}));
            let message = with_content(pick(&data, &["role"]), &data, true);
            kept.as_object_mut().unwrap().insert("message".into(), message);
            Some(kept)
        }
    }
}

#[derive(Clone, Debug)]
pub struct Message {
    pub id: Value,
    pub ordinal: u64,
    pub role: String,
    pub text: String,
    pub phase: Value,
    pub timestamp: Value,
}

impl Message {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "ordinal": self.ordinal,
            "role": self.role,
            "text": self.text,
            "phase": self.phase,
            "timestamp": self.timestamp,
        })
    }
}

/// An insertion-ordered map of running tools, like a Python dict.
#[derive(Default)]
struct Tools(Vec<(String, Value)>);

impl Tools {
    fn key(value: Option<&Value>) -> String {
        serde_json::to_string(value.unwrap_or(&Value::Null)).unwrap()
    }
    fn set(&mut self, key: String, activity: Value) {
        match self.0.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = activity,
            None => self.0.push((key, activity)),
        }
    }
    fn pop(&mut self, key: &str) -> Option<Value> {
        let index = self.0.iter().position(|(k, _)| k == key)?;
        Some(self.0.remove(index).1)
    }
    fn pop_first(&mut self) -> Option<Value> {
        if self.0.is_empty() {
            None
        } else {
            Some(self.0.remove(0).1)
        }
    }
    fn first(&self) -> Option<Value> {
        self.0.first().map(|(_, v)| v.clone())
    }
    fn last(&self) -> Option<Value> {
        self.0.last().map(|(_, v)| v.clone())
    }
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    fn clear(&mut self) {
        self.0.clear()
    }
}

fn activity(label: &str, state: &str, timestamp: &Value) -> Value {
    json!({"label": label, "state": state, "timestamp": timestamp})
}

fn completed(previous: &Value, timestamp: &Value) -> Value {
    let mut next = previous.clone();
    if let Some(object) = next.as_object_mut() {
        object.insert("state".into(), json!("completed"));
        object.insert("timestamp".into(), timestamp.clone());
    }
    next
}

fn key_or(value: Option<&Value>, fallback: String) -> Value {
    if truthy(value) {
        value.unwrap().clone()
    } else {
        Value::String(fallback)
    }
}

pub struct Parsed {
    pub messages: Vec<Message>,
    pub activity: Option<Value>,
    pub reset: bool,
}

pub fn parse_conversation<'a>(events: impl IntoIterator<Item = (u64, &'a Value)>, agent: &str) -> Parsed {
    let mut messages: Vec<Message> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut tools = Tools::default();
    let mut current: Option<Value> = None;
    let mut reset = agent == "cursor";
    let empty = json!({});
    for (ordinal, event) in events {
        let mut timestamp = get(event, "timestamp").cloned().unwrap_or(Value::Null);
        let role: String;
        let text: String;
        let key: Value;
        let phase: Value;
        if agent == "antigravity" {
            if !truthy(Some(&timestamp)) {
                timestamp = get(event, "created_at").cloned().unwrap_or(Value::Null);
            }
            let (source, kind, status) = (get_str(event, "source"), get_str(event, "type"), get_str(event, "status"));
            if source == Some("MODEL") && kind == Some("GENERIC") {
                if !tools.is_empty() {
                    let done = tools.pop_first().unwrap();
                    current = Some(match tools.first() {
                        Some(next) => next,
                        None => completed(&done, &timestamp),
                    });
                }
                continue;
            }
            if source == Some("USER_EXPLICIT") && kind == Some("USER_INPUT") {
                role = "user".into();
                text = antigravity_user_text(get(event, "content"));
                if !visible_user(&text, None) {
                    continue;
                }
                phase = Value::Null;
            } else if source == Some("MODEL") && kind == Some("PLANNER_RESPONSE") && status == Some("DONE") {
                role = "assistant".into();
                let calls: Vec<&Value> = get(event, "tool_calls")
                    .and_then(Value::as_array)
                    .map(|c| c.iter().filter(|c| c.is_object()).collect())
                    .unwrap_or_default();
                for (index, call) in calls.iter().enumerate() {
                    tools.set(format!("\"{ordinal}:{index}\""), activity(tool_label(get(call, "name")), "running", &timestamp));
                }
                if let Some(first) = tools.first() {
                    current = Some(first);
                }
                text = or(get(event, "content"), None).and_then(Value::as_str).unwrap_or("").to_string();
                phase = json!(if calls.is_empty() { "final_answer" } else { "commentary" });
            } else {
                continue;
            }
            key = match get(event, "step_index") {
                Some(step) if !step.is_null() => Value::String(format!("agy-{}", py_repr(step))),
                _ => Value::String(format!("agy-{ordinal}")),
            };
        } else if agent == "cursor" {
            let data = or(get(event, "message"), None).unwrap_or(&empty);
            let role_value = or(get(event, "role"), get(data, "role"));
            if truthy(get(event, "isSidechain")) || truthy(get(event, "isMeta")) || analysis(data) {
                continue;
            }
            let mut body = text_blocks(get(data, "content"));
            let role_name = role_value.and_then(Value::as_str).unwrap_or("");
            if role_name == "user" {
                body = cursor_user_text(&body);
                if !visible_user(&body, None) {
                    continue;
                }
            }
            role = role_name.to_string();
            text = body;
            key = key_or(get(event, "id"), format!("cursor-{ordinal}"));
            phase = Value::Null;
        } else if agent == "codex" {
            let mut data = or(get(event, "payload"), None).cloned().unwrap_or(json!({}));
            if !data.is_object() {
                data = json!({});
            }
            let kind = get_str(&data, "type").map(str::to_string);
            match get_str(event, "type") {
                Some("event_msg") => {
                    let item = or(get(&data, "item"), None).cloned().unwrap_or(json!({}));
                    let kind = kind.as_deref();
                    if matches!(kind, Some("task_started" | "task_complete" | "turn_aborted")) {
                        tools.clear();
                        current = None;
                        reset = true;
                    }
                    if kind == Some("item_completed") && get_str(&item, "type") == Some("CommandExecution") {
                        current = Some(activity("activity_command", "completed", &timestamp));
                    }
                    if kind == Some("item_completed") && get_str(&item, "type") == Some("AgentMessage") {
                        let mut merged = item.as_object().cloned().unwrap_or_default();
                        merged.insert("type".into(), json!("message"));
                        merged.insert("role".into(), json!("assistant"));
                        data = Value::Object(merged);
                    } else if kind == Some("agent_message") {
                        data = json!({
                            "type": "message",
                            "role": "assistant",
                            "content": get(&data, "message").cloned().unwrap_or(json!("")),
                            "id": get(&data, "id").cloned().unwrap_or(Value::Null),
                            "phase": get(&data, "phase").cloned().unwrap_or(Value::Null),
                        });
                    } else {
                        continue;
                    }
                }
                Some("response_item") => {}
                _ => continue,
            }
            match get_str(&data, "type") {
                Some("function_call" | "custom_tool_call") => {
                    let call_id = or(or(get(&data, "call_id"), get(&data, "id")), None)
                        .cloned()
                        .unwrap_or_else(|| Value::String(ordinal.to_string()));
                    let running = activity(tool_label(get(&data, "name")), "running", &timestamp);
                    current = Some(running.clone());
                    tools.set(Tools::key(Some(&call_id)), running);
                    continue;
                }
                Some("function_call_output" | "custom_tool_call_output") => {
                    let done = tools.pop(&Tools::key(get(&data, "call_id")));
                    if let Some(last) = tools.last() {
                        current = Some(last);
                    } else if let Some(done) = done {
                        current = Some(completed(&done, &timestamp));
                    }
                    continue;
                }
                Some("message") => {}
                _ => continue,
            }
            if analysis(&data) {
                continue;
            }
            role = get_str(&data, "role").unwrap_or("").to_string();
            text = text_blocks(get(&data, "content"));
            if role == "user" && !visible_user(&text, get(&data, "internal_chat_message_metadata_passthrough")) {
                continue;
            }
            key = key_or(get(&data, "id"), ordinal.to_string());
            phase = get(&data, "phase").cloned().unwrap_or(Value::Null);
        } else {
            if truthy(get(event, "isSidechain")) || truthy(get(event, "isMeta")) {
                continue;
            }
            let kind = get_str(event, "type");
            if !matches!(kind, Some("user" | "assistant")) {
                continue;
            }
            let data = or(get(event, "message"), None).unwrap_or(&empty);
            role = or(get(data, "role"), get(event, "type")).and_then(Value::as_str).unwrap_or("").to_string();
            let content = get(data, "content");
            if let Some(Value::Array(parts)) = content {
                for part in parts {
                    match get_str(part, "type") {
                        Some("tool_use") => {
                            let running = activity(tool_label(get(part, "name")), "running", &timestamp);
                            current = Some(running.clone());
                            tools.set(Tools::key(get(part, "id")), running);
                        }
                        Some("tool_result") => {
                            let done = tools.pop(&Tools::key(get(part, "tool_use_id")));
                            if let Some(last) = tools.last() {
                                current = Some(last);
                            } else if let Some(done) = done {
                                current = Some(completed(&done, &timestamp));
                            }
                        }
                        _ => {}
                    }
                }
            }
            text = text_blocks(content);
            if role == "user" && !visible_user(&text, None) {
                continue;
            }
            key = key_or(get(event, "uuid"), ordinal.to_string());
            phase = Value::Null;
        }
        let seen_key = serde_json::to_string(&key).unwrap();
        if !matches!(role.as_str(), "user" | "assistant") || py_strip(&text).is_empty() || seen.contains(&seen_key) {
            continue;
        }
        seen.insert(seen_key);
        if role == "user" || is_one_of(Some(&phase), &["final", "final_answer"]) {
            tools.clear();
            current = None;
            reset = true;
        }
        if let Some(last) = messages.last() {
            if role == "assistant" && last.role == role && last.text == text {
                continue;
            }
        }
        messages.push(Message { id: key, ordinal, role, text, phase, timestamp });
    }
    Parsed { messages, activity: current, reset }
}

/// Python's `str()` of a JSON scalar, used in Antigravity message IDs.
fn py_repr(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

pub fn conversation_page(messages: &[Message], activity: Option<Value>, before: Option<u64>, truncated: bool) -> Value {
    let eligible: Vec<&Message> = messages.iter().filter(|m| before.is_none_or(|b| m.ordinal < b)).collect();
    let page = &eligible[eligible.len().saturating_sub(PAGE)..];
    let mut budget = PAGE_BUDGET;
    let mut result: Vec<Value> = Vec::new();
    let mut first_ordinal = None;
    for message in page.iter().rev() {
        let text = take_chars(&message.text, MESSAGE_CHARS);
        let length = char_len(text) as i64;
        if !result.is_empty() && length > budget {
            break;
        }
        let mut item = message.to_json();
        item["text"] = Value::String(text.to_string());
        result.push(item);
        first_ordinal = Some(message.ordinal);
        budget -= length;
    }
    result.reverse();
    json!({
        "messages": result,
        "hasMore": truncated || eligible.len() > result.len(),
        "before": first_ordinal,
        "activity": activity,
    })
}

fn zipped(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".zst");
    PathBuf::from(name)
}

/// The newest page of messages before byte offset `before`.
pub fn read_conversation(path: &Path, agent: &str, before: Option<u64>) -> io::Result<Value> {
    if !path.exists() {
        let compressed = zipped(path);
        if !compressed.exists() {
            return Err(io::ErrorKind::NotFound.into());
        }
        let records: Vec<(u64, Value)> =
            compressed_records(&compressed)?.into_iter().filter_map(|(i, v)| compact(agent, v).map(|v| (i, v))).collect();
        let parsed = parse_conversation(records.iter().map(|(i, v)| (*i, v)), agent);
        return Ok(conversation_page(&parsed.messages, parsed.activity, before, false));
    }
    let file = File::open(path)?;
    let size = file.metadata()?.len();
    let end = before.map_or(size, |b| b.min(size));
    // The Python reader grew a tail window 1 MiB, 4 MiB, 16 MiB, ... and decided
    // after each one. This evaluates the same windows but reads each line once.
    let mut window: u64 = 1 << 20;
    let mut collected: Vec<(u64, Value)> = Vec::new();
    let evaluate = |collected: &[(u64, Value)]| -> Option<Value> {
        let parsed = parse_conversation(collected.iter().rev().map(|(i, v)| (*i, v)), agent);
        if parsed.messages.len() > PAGE + 1 && (parsed.reset || before.is_some()) {
            // The first message may repeat one just outside the window.
            Some(conversation_page(&parsed.messages[1..], parsed.activity, None, true))
        } else {
            None
        }
    };
    for line in Backward::new(file, 0, end) {
        while end > window && line.start < end - window {
            if let Some(page) = evaluate(&collected) {
                return Ok(page);
            }
            window *= 4;
        }
        if let Some(value) = line.value.and_then(|v| compact(agent, v)) {
            collected.push((line.start, value));
        }
    }
    let parsed = parse_conversation(collected.iter().rev().map(|(i, v)| (*i, v)), agent);
    Ok(conversation_page(&parsed.messages, parsed.activity, None, false))
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Meta {
    #[serde(rename = "lastResponseAt")]
    pub response_at: Option<Value>,
    #[serde(rename = "lastResponseText")]
    pub response_text: String,
    #[serde(rename = "turnStartedAt")]
    pub started_at: Option<Value>,
}

impl Meta {
    pub fn to_json(&self) -> Value {
        json!({
            "lastResponseAt": self.response_at,
            "lastResponseText": self.response_text,
            "turnStartedAt": self.started_at,
        })
    }
    fn complete(&self) -> bool {
        truthy(self.response_at.as_ref()) && truthy(self.started_at.as_ref())
    }
}

/// Applies one record. With `newest_first`, earlier findings win, because the
/// records arrive from the end of the file.
fn meta_step(agent: &str, event: &Value, meta: &mut Meta, newest_first: bool) {
    let mut timestamp = get(event, "timestamp");
    if !truthy(timestamp) && agent == "antigravity" {
        timestamp = get(event, "created_at");
    }
    if !truthy(timestamp) {
        return;
    }
    let timestamp = timestamp.unwrap().clone();
    let open = |slot: &Option<Value>| slot.is_none() || !newest_first;
    if agent == "antigravity" {
        let (source, kind) = (get_str(event, "source"), get_str(event, "type"));
        if source == Some("MODEL") && kind == Some("PLANNER_RESPONSE") && get_str(event, "status") == Some("DONE") {
            let text = py_strip(or(get(event, "content"), None).and_then(Value::as_str).unwrap_or(""));
            if !text.is_empty() && open(&meta.response_at) {
                meta.response_at = Some(timestamp);
                meta.response_text = take_chars(text, 2000).to_string();
            }
        } else if source == Some("USER_EXPLICIT") && kind == Some("USER_INPUT") {
            let text = antigravity_user_text(get(event, "content"));
            if visible_user(&text, None) && open(&meta.started_at) {
                meta.started_at = Some(timestamp);
            }
        }
        return;
    }
    let empty = json!({});
    let field = if agent == "codex" { "payload" } else { "message" };
    let mut data = or(get(event, field), None).cloned().unwrap_or_else(|| empty.clone());
    let role: String;
    if agent == "codex" {
        let event_type = get_str(event, "type");
        let kind = get_str(&data, "type").map(str::to_string);
        if event_type == Some("event_msg") && kind.as_deref() == Some("task_started") && open(&meta.started_at) {
            meta.started_at = Some(timestamp.clone());
        }
        if event_type == Some("event_msg") && kind.as_deref() == Some("item_completed") {
            data = or(get(&data, "item"), None).cloned().unwrap_or_else(|| empty.clone());
            if get_str(&data, "type") != Some("AgentMessage") {
                return;
            }
            role = "assistant".into();
        } else if event_type == Some("event_msg") && kind.as_deref() == Some("agent_message") {
            let message = get(&data, "message").cloned().unwrap_or(json!(""));
            if let Some(object) = data.as_object_mut() {
                object.insert("content".into(), message);
            }
            role = "assistant".into();
        } else if event_type == Some("response_item") && kind.as_deref() == Some("message") {
            role = get_str(&data, "role").unwrap_or("").to_string();
        } else {
            return;
        }
    } else {
        if truthy(get(event, "isSidechain")) || truthy(get(event, "isMeta")) {
            return;
        }
        if !is_one_of(get(event, "type"), &["user", "assistant"]) {
            return;
        }
        role = or(get(&data, "role"), get(event, "type")).and_then(Value::as_str).unwrap_or("").to_string();
    }
    let text = text_blocks(get(&data, "content"));
    if role == "assistant" && open(&meta.response_at) && !py_strip(&text).is_empty() && !analysis(&data) {
        meta.response_at = Some(timestamp.clone());
        meta.response_text = take_chars(py_strip(&text), 2000).to_string();
    }
    if agent != "codex" && role == "user" && open(&meta.started_at) && visible_user(&text, None) {
        meta.started_at = Some(timestamp);
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MetaEntry {
    len: u64,
    modified: u64,
    /// Everything before this offset was scanned; it is a line start.
    scanned_to: u64,
    /// Bytes just before `scanned_to`, to notice a rewritten file.
    check: Vec<u8>,
    meta: Meta,
    #[serde(default)]
    pub used: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct PageEntry {
    len: u64,
    modified: u64,
    page: Value,
    used: u64,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Cache {
    #[serde(default)]
    pub meta: HashMap<String, MetaEntry>,
    #[serde(default)]
    pages: HashMap<String, PageEntry>,
}

fn modified_ns(metadata: &std::fs::Metadata) -> u64 {
    metadata.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos() as u64)
}

fn read_range(file: &mut File, start: u64, length: usize) -> io::Result<Vec<u8>> {
    let mut data = vec![0; length];
    file.seek(SeekFrom::Start(start))?;
    file.read_exact(&mut data)?;
    Ok(data)
}

/// The offset after the last newline in `[floor, end)`, or `floor`.
fn line_boundary(file: &mut File, floor: u64, end: u64) -> io::Result<u64> {
    let mut at = end;
    while at > floor {
        let size = (1u64 << 16).min(at - floor);
        let block = read_range(file, at - size, size as usize)?;
        if let Some(i) = memchr::memrchr(b'\n', &block) {
            return Ok(at - size + i as u64 + 1);
        }
        at -= size;
    }
    Ok(floor)
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl Cache {
    /// Response and turn times. An unchanged transcript costs one `stat`; a
    /// grown one is read only from where the last scan stopped.
    pub fn metadata(&mut self, path: &Path, agent: &str) -> io::Result<Meta> {
        let key = format!("{agent}|{}", path.display());
        if !path.exists() {
            let compressed = zipped(path);
            let info = std::fs::metadata(&compressed)?;
            if let Some(entry) = self.meta.get_mut(&key) {
                if entry.len == info.len() && entry.modified == modified_ns(&info) {
                    entry.used = now_secs();
                    return Ok(entry.meta.clone());
                }
            }
            let mut meta = Meta::default();
            for (_, event) in compressed_records(&compressed)? {
                meta_step(agent, &event, &mut meta, false);
            }
            self.meta.insert(
                key,
                MetaEntry {
                    len: info.len(),
                    modified: modified_ns(&info),
                    scanned_to: 0,
                    check: vec![],
                    meta: meta.clone(),
                    used: now_secs(),
                },
            );
            return Ok(meta);
        }
        let mut file = File::open(path)?;
        let info = file.metadata()?;
        let (len, modified) = (info.len(), modified_ns(&info));
        let previous = self.meta.get(&key).cloned();
        if let Some(entry) = &previous {
            if entry.len == len && entry.modified == modified {
                self.meta.get_mut(&key).unwrap().used = now_secs();
                return Ok(entry.meta.clone());
            }
        }
        let resume = previous.filter(|entry| {
            entry.scanned_to <= len && {
                let size = entry.check.len();
                read_range(&mut file, entry.scanned_to - size as u64, size).is_ok_and(|bytes| bytes == entry.check)
            }
        });
        let floor = resume.as_ref().map_or(0, |e| e.scanned_to);
        let mut meta = Meta::default();
        for line in Backward::new(file.try_clone()?, floor, len) {
            if let Some(event) = line.value {
                meta_step(agent, &event, &mut meta, true);
                if meta.complete() {
                    break;
                }
            }
        }
        if let Some(entry) = resume.as_ref().filter(|_| floor > 0) {
            if meta.response_at.is_none() {
                meta.response_at = entry.meta.response_at.clone();
                meta.response_text = entry.meta.response_text.clone();
            }
            if meta.started_at.is_none() {
                meta.started_at = entry.meta.started_at.clone();
            }
        }
        let scanned_to = line_boundary(&mut file, floor, len)?;
        let check_len = scanned_to.min(64);
        let check = read_range(&mut file, scanned_to - check_len, check_len as usize)?;
        self.meta.insert(key, MetaEntry { len, modified, scanned_to, check, meta: meta.clone(), used: now_secs() });
        Ok(meta)
    }

    /// A page of messages, reused while the transcript is unchanged.
    pub fn conversation(&mut self, path: &Path, agent: &str, before: Option<u64>) -> io::Result<Value> {
        let key = format!("{agent}|{}|{before:?}", path.display());
        let info = std::fs::metadata(path).or_else(|_| std::fs::metadata(zipped(path)))?;
        let (len, modified) = (info.len(), modified_ns(&info));
        if let Some(entry) = self.pages.get_mut(&key) {
            if (entry.len, entry.modified) == (len, modified) {
                entry.used = now_secs();
                return Ok(entry.page.clone());
            }
        }
        let page = read_conversation(path, agent, before)?;
        self.pages.insert(key, PageEntry { len, modified, page: page.clone(), used: now_secs() });
        Ok(page)
    }

    /// Keeps the most recently used entries so a cache file stays small.
    pub fn prune(&mut self, keep_meta: usize, keep_pages: usize) {
        fn newest<T>(map: &mut HashMap<String, T>, keep: usize, used: impl Fn(&T) -> u64) {
            if map.len() <= keep {
                return;
            }
            let mut entries: Vec<(String, u64)> = map.iter().map(|(k, v)| (k.clone(), used(v))).collect();
            entries.sort_by_key(|(_, used)| std::cmp::Reverse(*used));
            for (key, _) in entries.into_iter().skip(keep) {
                map.remove(&key);
            }
        }
        newest(&mut self.meta, keep_meta, |e| e.used);
        newest(&mut self.pages, keep_pages, |e| e.used);
    }
}
