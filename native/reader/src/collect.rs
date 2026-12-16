//! Matches Herdr terminals to agent sessions on this machine and reads them.

use crate::conversation::Cache;
use crate::process::{self, as_pid, distance, Tree};
use crate::text::*;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub fn home() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

fn open_read_only(path: &Path) -> rusqlite::Result<Connection> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    connection.busy_timeout(std::time::Duration::from_secs(2))?;
    Ok(connection)
}

/// Resolves symlinks in the longest existing part of a path, like Python's
/// non-strict `Path.resolve`.
fn resolve(path: &Path) -> PathBuf {
    if let Ok(resolved) = path.canonicalize() {
        return resolved;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) if parent != path => resolve(parent).join(name),
        _ => path.to_path_buf(),
    }
}

fn inside(path: &Path, folder: &Path) -> bool {
    resolve(path).starts_with(resolve(folder))
}

pub struct Codex {
    id: String,
    name: Value,
    title: Value,
    cwd: String,
    rollout_path: String,
    names: HashSet<String>,
}

pub fn codex_sessions(home: &Path) -> Vec<Codex> {
    let mut names: HashMap<String, Value> = HashMap::new();
    if let Ok(text) = std::fs::read_to_string(home.join(".codex/session_index.jsonl")) {
        for line in text.lines() {
            if let Ok(item) = serde_json::from_str::<Value>(line) {
                if let Some(id) = item.get("id").and_then(Value::as_str) {
                    names.insert(id.to_string(), item.get("thread_name").cloned().unwrap_or(Value::Null));
                }
            }
        }
    }
    let mut databases: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(home.join(".codex"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            (name.starts_with("state_") && name.ends_with(".sqlite"))
                .then(|| Some((e.metadata().ok()?.modified().ok()?, e.path())))
                .flatten()
        })
        .collect();
    databases.sort_by(|a, b| b.0.cmp(&a.0));
    let Some((_, database)) = databases.first() else { return Vec::new() };
    let Ok(db) = open_read_only(database) else { return Vec::new() };
    let Ok(mut statement) =
        db.prepare("select id,name,title,cwd,rollout_path from threads where thread_source='user' and source!='exec' and archived=0")
    else {
        return Vec::new();
    };
    let text = |row: &rusqlite::Row, i: usize| -> Value {
        match row.get_ref(i) {
            Ok(rusqlite::types::ValueRef::Text(t)) => Value::String(String::from_utf8_lossy(t).into_owned()),
            _ => Value::Null,
        }
    };
    let rows = statement.query_map([], |row| Ok((text(row, 0), text(row, 1), text(row, 2), text(row, 3), text(row, 4))));
    let Ok(rows) = rows else { return Vec::new() };
    rows.flatten()
        .filter_map(|(id, name, title, cwd, rollout)| {
            let id = id.as_str()?.to_string();
            let mut set = HashSet::new();
            for value in [Some(&name), names.get(&id), Some(&title)].into_iter().flatten() {
                if let Some(s) = value.as_str().filter(|s| !s.is_empty()) {
                    set.insert(s.to_string());
                }
            }
            Some(Codex {
                cwd: clean_path(cwd.as_str().unwrap_or("")),
                rollout_path: clean_path(rollout.as_str().unwrap_or("")),
                id,
                name,
                title,
                names: set,
            })
        })
        .collect()
}

pub fn choose_codex<'a>(terminal: &Value, sessions: &'a [Codex]) -> Option<&'a Codex> {
    let (name, project) = title_parts(get_str(terminal, "title").unwrap_or(""));
    let labels = get(terminal, "labels");
    let label = |key: &str| labels.and_then(|l| get_str(l, key));
    let matches_project = |s: &Codex| project.is_empty() || basename(&s.cwd).to_lowercase() == project.to_lowercase();
    let mut candidates: Vec<&Codex> = Vec::new();
    // quad labels survive terminal reuse; require the current title to corroborate them.
    if label("quad.agent") == Some("codex") && !name.is_empty() {
        candidates = sessions
            .iter()
            .filter(|s| Some(s.id.as_str()) == label("quad.session") && s.names.contains(&name) && matches_project(s))
            .collect();
    }
    if candidates.is_empty() && !name.is_empty() {
        candidates = sessions.iter().filter(|s| s.names.contains(&name) && matches_project(s)).collect();
    }
    // Never choose a transcript just because it is the newest in the same folder.
    (candidates.len() == 1).then(|| candidates[0])
}

pub fn claude_sessions(home: &Path) -> Vec<Value> {
    let mut sessions = Vec::new();
    let Ok(entries) = std::fs::read_dir(home.join(".claude/sessions")) else { return sessions };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        // Claude Code can rewrite this file in place with shorter JSON and leave
        // the old tail behind, so read only the first object.
        let mut stream = serde_json::Deserializer::from_str(py_lstrip(&text)).into_iter::<Value>();
        if let Some(Ok(value)) = stream.next() {
            sessions.push(value);
        }
    }
    sessions
}

pub fn choose_claude(terminal: &Value, sessions: &[Value], tree: &Tree) -> Option<Value> {
    let root = as_pid(get(terminal, "pid"));
    let mut matches: Vec<(usize, &Value)> =
        sessions.iter().filter_map(|s| distance(as_pid(get(s, "pid")), root, tree).map(|d| (d, s))).collect();
    matches.sort_by_key(|(d, _)| *d);
    let mut chosen = match matches.as_slice() {
        [only] => Some(only.1),
        [first, second, ..] if first.0 < second.0 => Some(first.1),
        _ => None,
    };
    let labels = get(terminal, "labels");
    if chosen.is_none() && labels.and_then(|l| get_str(l, "quad.agent")) == Some("claude") {
        let wanted = labels.and_then(|l| get(l, "quad.session"));
        let candidates: Vec<&Value> = sessions.iter().filter(|s| get(s, "sessionId") == wanted).collect();
        if candidates.len() == 1 {
            chosen = Some(candidates[0]);
        }
    }
    let chosen = chosen?;
    // A session sent to the background leaves the terminal client parked while a
    // separate job process, outside the terminal's process tree, does the work.
    if truthy(get(chosen, "parkedJobId")) {
        let jobs: Vec<&Value> = sessions
            .iter()
            .filter(|s| get(s, "jobId") == get(chosen, "parkedJobId") && as_pid(get(s, "pid")).is_some_and(|p| tree.contains_key(&p)))
            .collect();
        if jobs.len() == 1 {
            let mut job = jobs[0].clone();
            job.as_object_mut().map(|o| o.insert("parked".into(), json!(true)));
            return Some(job);
        }
    }
    Some(chosen.clone())
}

fn status_app(terminal: &Value) -> Option<&str> {
    get(terminal, "status").and_then(|s| get_str(s, "app"))
}

fn quad_agent(terminal: &Value) -> Option<&str> {
    get(terminal, "labels").and_then(|l| get_str(l, "quad.agent"))
}

pub fn is_claude(terminal: &Value) -> bool {
    matches!(status_app(terminal), Some("claude" | "claude-code")) || quad_agent(terminal) == Some("claude")
}

pub fn is_antigravity(terminal: &Value) -> bool {
    let app = status_app(terminal).filter(|a| !a.is_empty()).or_else(|| get_str(terminal, "agent"));
    matches!(app, Some("antigravity" | "agy")) || matches!(quad_agent(terminal), Some("antigravity" | "agy"))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

#[derive(Default)]
pub struct Antigravity {
    summaries: HashMap<String, (String, String, bool)>,
    locks: HashMap<String, Vec<i64>>,
    usage: HashMap<String, Value>,
}

pub fn antigravity_sessions(home: &Path) -> Antigravity {
    let root = home.join(".gemini/antigravity-cli");
    let mut data = Antigravity::default();
    let database = root.join("conversation_summaries.db");
    if database.exists() {
        if let Ok(db) = open_read_only(&database) {
            if let Ok(mut statement) =
                db.prepare("select conversation_id, title, workspace_uris, parent_conversation_id from conversation_summaries")
            {
                let rows = statement.query_map([], |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                });
                for (cid, title, uris, parent) in rows.into_iter().flatten().flatten() {
                    let cid = cid.unwrap_or_default();
                    if !valid_id(&cid) {
                        continue;
                    }
                    let uris: Value = serde_json::from_str(uris.as_deref().unwrap_or("[]")).unwrap_or(json!([]));
                    let cwd = uris
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(uri_path)
                        .find(|p| !p.is_empty())
                        .unwrap_or_default();
                    let subagent = parent.is_some_and(|p| !p.is_empty());
                    data.summaries.insert(cid, (title.unwrap_or_default(), cwd, subagent));
                }
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(root.join("quad-usage")) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else { continue };
            if let Ok(value) = std::fs::read_to_string(&path).map_err(|_| ()).and_then(|t| serde_json::from_str(&t).map_err(|_| ())) {
                data.usage.insert(stem.to_string(), value);
            }
        }
    }
    data.locks = process::antigravity_locks(&root);
    data
}

pub struct Chosen {
    id: String,
    title: String,
    cwd: String,
}

pub fn choose_antigravity(terminal: &Value, data: &Antigravity, tree: &Tree) -> Option<Chosen> {
    let root = as_pid(get(terminal, "pid"));
    let subagent = |cid: &str| data.summaries.get(cid).is_some_and(|s| s.2);
    let mut matches: Vec<(usize, &String)> = data
        .locks
        .iter()
        .filter(|(cid, _)| !subagent(cid))
        .filter_map(|(cid, pids)| pids.iter().filter_map(|p| distance(Some(*p), root, tree)).min().map(|d| (d, cid)))
        .collect();
    matches.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    let mut chosen: Option<String> = match matches.as_slice() {
        [only] => Some(only.1.clone()),
        [first, second, ..] if first.0 < second.0 => Some(first.1.clone()),
        _ => None,
    };
    let live = get(terminal, "state").map_or(true, |s| s.as_str() == Some("live"));
    if chosen.is_none() && live && is_antigravity(terminal) {
        let address = get_str(terminal, "address").unwrap_or("");
        let local_id = address.rsplit('/').next().unwrap_or("");
        if let Some(snapshot) = data.usage.get(local_id) {
            let cid = get_str(snapshot, "conversation_id").unwrap_or("");
            let mtime = get(snapshot, "mtime").and_then(Value::as_f64).unwrap_or(0.0);
            let created = get(terminal, "created_ms").and_then(Value::as_f64).unwrap_or(0.0);
            if valid_id(cid) && data.locks.get(cid).is_none_or(|p| p.is_empty()) && !subagent(cid) && mtime >= created {
                chosen = Some(cid.to_string());
            }
        }
    }
    let chosen = chosen.filter(|c| valid_id(c))?;
    let (title, cwd) = match data.summaries.get(&chosen) {
        Some((title, cwd, _)) => (title.clone(), cwd.clone()),
        None => (String::new(), String::new()),
    };
    let fallback = [get(terminal, "foreground").and_then(|f| get(f, "cwd")), get(terminal, "cwd")];
    let cwd = if cwd.is_empty() {
        fallback.into_iter().flatten().filter_map(Value::as_str).find(|s| !s.is_empty()).unwrap_or("").to_string()
    } else {
        cwd
    };
    Some(Chosen { id: chosen, title, cwd: clean_path(&cwd) })
}

fn cursor_bindings(home: &Path) -> HashMap<String, Value> {
    let path = home.join(".cursor/herdr-pocket/sessions.sqlite");
    if !path.exists() {
        return HashMap::new();
    }
    let Ok(db) = open_read_only(&path) else { return HashMap::new() };
    let Ok(mut statement) = db.prepare("select terminal,data from bindings") else { return HashMap::new() };
    let rows = statement.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)));
    let Ok(rows) = rows else { return HashMap::new() };
    let mut bindings = HashMap::new();
    for (terminal, data) in rows.flatten() {
        match serde_json::from_str(&data) {
            Ok(value) => {
                bindings.insert(terminal, value);
            }
            Err(_) => return HashMap::new(),
        }
    }
    bindings
}

fn matching_binding<'a>(terminal: &Value, bindings: &'a HashMap<String, Value>, table: &HashMap<i64, Value>) -> Option<&'a Value> {
    let address = get_str(terminal, "address").unwrap_or("");
    let binding = bindings.get(address.rsplit('/').next().unwrap_or(""))?;
    if truthy(get(binding, "ended")) || get_str(terminal, "state") != Some("live") {
        return None;
    }
    if get(binding, "terminalCreated") != get(terminal, "created_ms") || get(binding, "terminalPid") != get(terminal, "pid") {
        return None;
    }
    let agent = as_pid(get(binding, "agentPid"));
    let row = agent.and_then(|p| table.get(&p));
    if !truthy(row.and_then(|r| get(r, "cursor"))) || row.and_then(|r| get(r, "started")) != get(binding, "agentStarted") {
        return None;
    }
    if !process::cursor_ancestor(agent, as_pid(get(terminal, "pid")), table) {
        return None;
    }
    Some(binding)
}

fn unavailable(code: &str) -> Value {
    json!({"messages": [], "hasMore": false, "unavailable": code})
}

fn obj(value: &mut Value) -> &mut Map<String, Value> {
    value.as_object_mut().expect("object")
}

fn transcript(home: &Path, app: &str, sid: &str, codex: Option<&Codex>) -> Option<PathBuf> {
    let (path, allowed) = match app {
        "codex" => (PathBuf::from(&codex?.rollout_path), home.join(".codex/sessions")),
        "antigravity" => {
            let logs = home.join(".gemini/antigravity-cli/brain").join(sid).join(".system_generated/logs");
            let full = logs.join("transcript_full.jsonl");
            let path = if full.exists() { full } else { logs.join("transcript.jsonl") };
            (path, home.join(".gemini/antigravity-cli/brain"))
        }
        _ => {
            let projects = home.join(".claude/projects");
            let name = format!("{sid}.jsonl");
            let path = std::fs::read_dir(&projects).ok()?.flatten().map(|e| e.path().join(&name)).find(|p| p.is_file())?;
            (path, projects)
        }
    };
    inside(&path, &allowed).then_some(path)
}

pub struct Request {
    pub terminals: Vec<Value>,
    pub conversation_for: Option<String>,
    pub before: Option<u64>,
}

impl Request {
    pub fn from_json(value: &Value) -> Request {
        Request {
            terminals: get(value, "terminals").and_then(Value::as_array).cloned().unwrap_or_default(),
            conversation_for: get_str(value, "conversationFor").map(str::to_string),
            before: get(value, "before").and_then(Value::as_u64),
        }
    }
}

/// Prints how long each step took when `WIRED_TRACE` is set.
struct Trace(Option<std::time::Instant>);

impl Trace {
    fn new() -> Trace {
        Trace(std::env::var_os("WIRED_TRACE").map(|_| std::time::Instant::now()))
    }
    fn mark(&mut self, step: &str) {
        if let Some(start) = self.0 {
            eprintln!("{step}: {:.1} ms", start.elapsed().as_secs_f64() * 1000.0);
            self.0 = Some(std::time::Instant::now());
        }
    }
}

/// Session identity, response times and, for `conversation_for`, one page of chat.
pub fn collect(request: &Request, home: &Path, cache: &mut Cache) -> Vec<Value> {
    let mut trace = Trace::new();
    let terminals = &request.terminals;
    let bindings = cursor_bindings(home);
    let cursor_table = if bindings.is_empty() { None } else { process::cursor_process_table() };
    let empty_table = HashMap::new();
    let cursor_table = cursor_table.as_ref().unwrap_or(&empty_table);
    trace.mark("cursor");
    let codex = if terminals.iter().any(|t| status_app(t) == Some("codex")) { codex_sessions(home) } else { Vec::new() };
    trace.mark("codex sessions");
    let need_claude = terminals.iter().any(is_claude);
    let need_antigravity = terminals.iter().any(is_antigravity);
    let tree = if need_claude || need_antigravity { process::parents() } else { Tree::new() };
    trace.mark("process tree");
    let claude = if need_claude { claude_sessions(home) } else { Vec::new() };
    trace.mark("claude sessions");
    let antigravity = if need_antigravity { antigravity_sessions(home) } else { Antigravity::default() };
    trace.mark("antigravity sessions");
    let mut result = Vec::new();
    for terminal in terminals {
        let address = get_str(terminal, "address").unwrap_or("").to_string();
        let wanted = request.conversation_for.as_deref() == Some(address.as_str());
        if let Some(binding) = matching_binding(terminal, &bindings, cursor_table) {
            result.push(cursor_item(terminal, binding, home, wanted, request.before, cache));
            continue;
        }
        let mut app = status_app(terminal).unwrap_or("").to_string();
        if app.is_empty() && is_claude(terminal) {
            app = "claude-code".into();
        } else if app.is_empty() && is_antigravity(terminal) {
            app = "antigravity".into();
        } else if app == "agy" {
            app = "antigravity".into();
        }
        let (title, project) = if app == "codex" { title_parts(get_str(terminal, "title").unwrap_or("")) } else { Default::default() };
        let mut item = json!({
            "address": address,
            "project": if project.is_empty() { basename(get_str(terminal, "cwd").unwrap_or("")) } else { project },
            "sessionTitle": title,
            "conversation": unavailable("session_unavailable"),
        });
        let mut codex_match = None;
        let session: Option<(String, String, String)> = match app.as_str() {
            "codex" => choose_codex(terminal, &codex).map(|s| {
                codex_match = Some(s);
                let name = [&s.name, &s.title].into_iter().find(|v| truthy(Some(v))).and_then(Value::as_str).unwrap_or("");
                (s.id.clone(), s.cwd.clone(), name.to_string())
            }),
            "antigravity" => choose_antigravity(terminal, &antigravity, &tree).map(|c| (c.id, c.cwd, c.title)),
            "claude" | "claude-code" => choose_claude(terminal, &claude, &tree).map(|s| {
                let sid = or(get(&s, "id"), get(&s, "sessionId")).and_then(Value::as_str).unwrap_or("").to_string();
                let name = or(get(&s, "name"), get(&s, "title")).and_then(Value::as_str).unwrap_or("").to_string();
                let fields = obj(&mut item);
                fields.insert("claudeStatus".into(), get(&s, "status").cloned().unwrap_or(Value::Null));
                fields.insert("claudeStatusAt".into(), get(&s, "statusUpdatedAt").cloned().unwrap_or(Value::Null));
                if status_app(terminal).is_none_or(str::is_empty) {
                    fields.insert("agent".into(), json!("claude-code"));
                }
                if truthy(get(&s, "parked")) {
                    fields.insert("parked".into(), json!(true));
                }
                (sid, clean_path(get_str(&s, "cwd").unwrap_or("")), name)
            }),
            _ => None,
        };
        if let Some((sid, cwd, name)) = session {
            let fields = obj(&mut item);
            let title = fields.get("sessionTitle").and_then(Value::as_str).unwrap_or("").to_string();
            fields.insert("project".into(), json!(basename(&cwd)));
            fields.insert("workingCwd".into(), json!(cwd));
            fields.insert("sessionId".into(), json!(sid));
            fields.insert("sessionTitle".into(), json!(if title.is_empty() { name } else { title }));
            if app == "antigravity" && status_app(terminal).is_none_or(str::is_empty) {
                fields.insert("agent".into(), json!("antigravity"));
            }
            fields.insert("conversation".into(), json!({"messages": [], "hasMore": false}));
            let path = transcript(home, &app, &sid, codex_match);
            let meta = path.as_ref().and_then(|p| cache.metadata(p, &app).ok());
            if let Some(meta) = &meta {
                for (k, v) in meta.to_json().as_object().unwrap() {
                    fields.insert(k.clone(), v.clone());
                }
            }
            let page = match (&path, &meta) {
                (Some(path), Some(_)) if wanted => cache.conversation(path, &app, request.before).ok(),
                (Some(_), Some(_)) => Some(json!({"messages": [], "hasMore": false})),
                _ => None,
            };
            fields.insert("conversation".into(), page.unwrap_or_else(|| unavailable("transcript_unavailable")));
            trace.mark(&address);
        }
        result.push(item);
    }
    result
}

fn cursor_item(terminal: &Value, binding: &Value, home: &Path, wanted: bool, before: Option<u64>, cache: &mut Cache) -> Value {
    let sid = get_str(binding, "sessionId").unwrap_or("").to_string();
    let cwd = get_str(binding, "cwd").unwrap_or("").to_string();
    let title = get_str(terminal, "title").filter(|t| !t.is_empty()).unwrap_or("Cursor");
    let prompt = get_str(binding, "prompt").unwrap_or("");
    let reply = get_str(binding, "reply").unwrap_or("");
    let mut item = json!({
        "address": get_str(terminal, "address").unwrap_or(""),
        "agent": "cursor",
        "sessionId": sid,
        "project": basename(&cwd),
        "workingCwd": cwd,
        "sessionTitle": title,
        "cursorState": get(binding, "state").cloned().unwrap_or(Value::Null),
        "cursorGeneration": get(binding, "generation").cloned().unwrap_or(Value::Null),
        "cursorPrompt": cursor_user_text(prompt),
        "lastResponseAt": get(binding, "replyAt").cloned().unwrap_or(Value::Null),
        "turnStartedAt": get(binding, "promptAt").cloned().unwrap_or(Value::Null),
        "lastResponseText": take_chars(py_strip(reply), 2000),
        "conversation": {"messages": [], "hasMore": false},
    });
    if !wanted {
        return item;
    }
    let mut read = || -> Option<Value> {
        let mut chat = json!({"messages": [], "hasMore": false});
        if let Some(path) = get_str(binding, "transcript").filter(|p| !p.is_empty()) {
            let path = resolve(Path::new(path));
            let allowed = resolve(&home.join(".cursor/projects"));
            let name_ok = path.file_name().and_then(|n| n.to_str()) == Some(&format!("{sid}.jsonl"));
            let parts_ok = path.components().any(|c| c.as_os_str() == "agent-transcripts");
            if !path.starts_with(&allowed) || !name_ok || !parts_ok {
                return None;
            }
            chat = cache.conversation(&path, "cursor", before).ok()?;
        }
        if before.is_none() {
            if let Some(messages) = chat.get_mut("messages").and_then(Value::as_array_mut) {
                if let Some(last) = messages.iter_mut().rev().find(|m| m["role"] == "assistant" && !truthy(m.get("timestamp"))) {
                    last["timestamp"] = get(binding, "replyAt").cloned().unwrap_or(Value::Null);
                }
            }
            let activity = get(binding, "activity").filter(|a| truthy(Some(a))).map(|a| {
                json!({
                    "label": tool_label(get(a, "name")),
                    "state": get(a, "state").cloned().unwrap_or(Value::Null),
                    "timestamp": get(a, "timestamp").cloned().unwrap_or(Value::Null),
                })
            });
            chat["activity"] = activity.unwrap_or(Value::Null);
        }
        Some(chat)
    };
    item["conversation"] = read().unwrap_or_else(|| unavailable("transcript_unavailable"));
    item
}

#[cfg(test)]
mod tests {
    use super::*;

    // Ported from tests/test_cursor_bridge.py.
    #[test]
    fn binding_requires_live_process_and_terminal_generation() {
        let terminal = json!({"address": "host/t1", "pid": 10, "created_ms": 100, "state": "live"});
        let binding = json!({"agentPid": 12, "agentStarted": "start", "terminalPid": 10, "terminalCreated": 100});
        let table: HashMap<i64, Value> =
            HashMap::from([(12, json!({"parent": 11, "cursor": true, "started": "start"})), (11, json!({"parent": 10}))]);
        let bindings = |b: &Value| HashMap::from([("t1".to_string(), b.clone())]);
        let merged = |base: &Value, change: Value| {
            let mut out = base.clone();
            for (k, v) in change.as_object().unwrap() {
                out[k] = v.clone();
            }
            out
        };
        assert_eq!(matching_binding(&terminal, &bindings(&binding), &table), Some(&binding));
        for change in [json!({"created_ms": 101}), json!({"pid": 20}), json!({"state": "finished"})] {
            assert!(matching_binding(&merged(&terminal, change), &bindings(&binding), &table).is_none());
        }
        for change in [json!({"started": "new"}), json!({"parent": 20}), json!({"cursor": false})] {
            let mut changed = table.clone();
            changed.insert(12, merged(&table[&12], change));
            assert!(matching_binding(&terminal, &bindings(&binding), &changed).is_none());
        }
        assert!(matching_binding(&terminal, &bindings(&merged(&binding, json!({"ended": true}))), &table).is_none());
    }
}
