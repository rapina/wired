//! Matches terminals to agent sessions and shapes them for the app.
//!
//! This machine's sessions are read in this process. Other machines run
//! `wired-reader` through `hc`'s `machine.exec`; the bridge copies the right
//! binary there the first time it needs one.

use crate::hc::{exec, exec_line, BoxFuture, HcApi, HcError};
use crate::util::{get, get_str, iso_from_ms, last_segment, machine_of, object, or, sha256_hex, status_field, truthy};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use wired_reader::collect::{collect, Request};
use wired_reader::conversation::Cache;

const AGENTS: [&str; 12] =
    ["codex", "claude", "claude-code", "antigravity", "agy", "pi", "gemini", "gemini-cli", "opencode", "aider", "cursor", "cursor-agent"];

pub fn is_agent(terminal: &Value) -> bool {
    let app = or(get(terminal, "status").and_then(|s| get(s, "app")), get(terminal, "agent"));
    app.and_then(Value::as_str).is_some_and(|a| AGENTS.contains(&a))
}

/// `hc ls` names the program: the status app, else the command's file name.
pub fn with_agent(mut terminal: Value) -> Value {
    if get(&terminal, "agent").is_none() {
        let app = status_field(&terminal, "app")
            .filter(|a| !a.is_empty())
            .map(str::to_string)
            .or_else(|| get(&terminal, "argv").and_then(|a| a.get(0)).and_then(Value::as_str).and_then(|program| last_segment(program)));
        if let Some(app) = app {
            object(&mut terminal).insert("agent".into(), json!(app));
        }
    }
    terminal
}

static ACTION_REQUIRED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\[\s*!\s*\]\s*Action Required\s*\|\s*").unwrap());
static SPINNER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\s\u{feff}\x{2800}-\x{28ff}]+").unwrap());

fn set(fields: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    match value {
        Some(value) => {
            fields.insert(key.to_string(), value);
        }
        None => {
            fields.shift_remove(key);
        }
    }
}

/// The terminal as the app shows it, with what its session adds.
pub fn display_terminal(terminal: &Value, session: Option<&Value>) -> Value {
    let empty = json!({});
    let session = session.unwrap_or(&empty);
    let field = |key: &str| get(session, key);
    let app = or(or(field("agent"), get(terminal, "status").and_then(|s| get(s, "app"))), get(terminal, "agent")).cloned();
    let status_state = status_field(terminal, "state");
    let claude_status = get_str(session, "claudeStatus");
    // Claude Code ends its turn while a background command runs; Herdr then reports
    // done or idle even though work continues until the command finishes. A session
    // sent to the background has no Herdr status at all, only Claude's own.
    let background = if truthy(get(terminal, "status")) {
        claude_status == Some("shell") && matches!(status_state, Some("done" | "idle"))
    } else {
        matches!(claude_status, Some("busy" | "shell"))
    };
    let title = get_str(terminal, "title").unwrap_or("");
    let title = ACTION_REQUIRED.replace(title, "");
    let parts: Vec<&str> = if app.as_ref().and_then(Value::as_str) == Some("codex") { title.split(" | ").collect() } else { vec![] };
    let folder = (parts.len() > 1).then(|| parts[parts.len() - 1].to_string());
    let mut shown = terminal.clone();
    let fields = object(&mut shown);
    set(fields, "agent", app);
    if get_str(session, "agent") == Some("cursor") {
        let state = or(field("cursorState"), None).cloned().unwrap_or(json!("unknown"));
        fields.insert("status".into(), json!({"app": "cursor", "state": state}));
    }
    let project = or(field("project"), None)
        .cloned()
        .or_else(|| folder.filter(|f| !f.is_empty()).map(Value::from))
        .or_else(|| get_str(terminal, "cwd").and_then(last_segment).map(Value::from));
    set(fields, "project", project);
    let session_title = or(field("sessionTitle"), None).cloned().unwrap_or_else(|| {
        if parts.len() > 1 {
            json!(SPINNER.replace(&parts[..parts.len() - 1].join(" | "), "").to_string())
        } else {
            json!("")
        }
    });
    fields.insert("sessionTitle".into(), session_title);
    if truthy(field("workingCwd")) {
        fields.insert("cwd".into(), field("workingCwd").unwrap().clone());
    }
    fields.insert("sessionId".into(), or(field("sessionId"), None).cloned().unwrap_or(Value::Null));
    fields.insert("lastResponseAt".into(), or(field("lastResponseAt"), None).cloned().unwrap_or(Value::Null));
    fields.insert("lastResponseText".into(), or(field("lastResponseText"), None).cloned().unwrap_or(json!("")));
    fields.insert("background".into(), json!(background));
    let working_since = if background {
        match field("claudeStatusAt") {
            Some(at) if truthy(Some(at)) => at.as_f64().map(|ms| json!(iso_from_ms(ms as i64))).unwrap_or(Value::Null),
            _ => Value::Null,
        }
    } else {
        let state = or(field("cursorState"), get(terminal, "status").and_then(|s| get(s, "state")));
        if state.and_then(Value::as_str) == Some("working") {
            or(or(field("turnStartedAt"), get(terminal, "status_ms")), None).cloned().unwrap_or(Value::Null)
        } else {
            Value::Null
        }
    };
    fields.insert("workingSince".into(), working_since);
    shown
}

/// Finds the session of each terminal; `conversation_for` also gets one page of chat.
pub trait Sessions: Send + Sync {
    fn sessions(&self, terminals: Vec<Value>, conversation_for: Option<String>, before: Option<u64>) -> BoxFuture<'_, Vec<Value>>;
}

/// Machine families a reader binary is built for, named like `.local/readers/<os>-<arch>`.
fn platform(os: &str, arch: &str) -> Option<&'static str> {
    Some(match (os, arch) {
        ("windows", "AMD64") => "windows-x86_64",
        ("windows", "ARM64") => "windows-aarch64",
        ("Darwin", "arm64") => "macos-aarch64",
        ("Darwin", "x86_64") => "macos-x86_64",
        ("Linux", "x86_64") => "linux-x86_64",
        ("Linux", "aarch64" | "arm64") => "linux-aarch64",
        _ => return None,
    })
}

async fn reader_version(hc: &dyn HcApi, machine: &str, path: &str) -> Option<String> {
    let result = exec(hc, machine, &[path, "version"], None, 30.0).await.ok().filter(|e| e.ok())?;
    Some(String::from_utf8_lossy(&result.stdout).trim().to_string())
}

async fn copy_reader(hc: &dyn HcApi, machine: &str, copy: Copy) -> Result<Installed, String> {
    use base64::Engine;
    let data = base64::engine::general_purpose::STANDARD.encode(&copy.bytes);
    let mut params = json!({"path": copy.path, "data": data, "on": machine});
    if machine.is_empty() {
        params.as_object_mut().unwrap().remove("on");
    }
    // hc has reported a write as unavailable although the whole file arrived,
    // so the copy is checked before the write counts as failed.
    let written = hc.call("file.write", params).await.map_err(|e| format!("copy failed: {e:?}"));
    if !copy.windows {
        let chmod = exec(hc, machine, &["chmod", "755", &copy.path], None, 30.0).await.map_err(|e| format!("{e:?}"));
        if written.is_ok() {
            chmod?;
        }
    }
    match reader_version(hc, machine, &copy.path).await {
        Some(found) if found == wired_reader::version() => Ok(Installed { path: copy.path }),
        found => Err(written.err().unwrap_or_else(|| format!("installed reader answered {found:?}"))),
    }
}

const OWN_PLATFORM: &str = if cfg!(all(windows, target_arch = "x86_64")) {
    "windows-x86_64"
} else if cfg!(all(windows, target_arch = "aarch64")) {
    "windows-aarch64"
} else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    "macos-aarch64"
} else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
    "macos-x86_64"
} else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    "linux-x86_64"
} else {
    "linux-aarch64"
};

/// A reader installed on another machine.
#[derive(Debug, Clone)]
pub struct Installed {
    pub path: String,
}

enum Install {
    Ready(Installed),
    Copying,
    Failed(Instant, String),
}

/// A reader that has to be copied to its machine first.
struct Copy {
    path: String,
    bytes: Vec<u8>,
    windows: bool,
}

enum Found {
    Ready(Installed),
    Copy(Copy),
}

const COPYING: &str = "copying wired-reader";

pub struct Provider {
    hc: Arc<dyn HcApi>,
    home: PathBuf,
    /// Separate caches so a long chat read does not hold up the session list.
    list_cache: Arc<Mutex<Cache>>,
    page_cache: Arc<Mutex<Cache>>,
    readers: Vec<PathBuf>,
    installs: Mutex<HashMap<String, Arc<tokio::sync::Mutex<Option<Install>>>>>,
}

impl Provider {
    /// `readers` are folders holding `<os>-<arch>/wired-reader[.exe]`; the
    /// reader next to the bridge serves the bridge's own platform.
    pub fn new(hc: Arc<dyn HcApi>, readers: Vec<PathBuf>) -> Provider {
        Provider {
            hc,
            home: wired_reader::collect::home(),
            list_cache: Default::default(),
            page_cache: Default::default(),
            readers,
            installs: Mutex::new(HashMap::new()),
        }
    }

    fn binary_for(&self, platform: &str) -> Option<PathBuf> {
        let name = if platform.starts_with("windows") { "wired-reader.exe" } else { "wired-reader" };
        if platform == OWN_PLATFORM {
            if let Some(beside) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join(name))) {
                if beside.is_file() {
                    return Some(beside);
                }
            }
        }
        self.readers.iter().map(|folder| folder.join(platform).join(name)).find(|p| p.is_file())
    }

    /// Finds or installs the reader on `machine`. Failures are remembered for a minute.
    pub async fn reader(&self, machine: &str) -> Result<Installed, String> {
        let slot = self.installs.lock().unwrap().entry(machine.to_string()).or_default().clone();
        let mut state = slot.lock().await;
        match &*state {
            Some(Install::Ready(installed)) => return Ok(installed.clone()),
            Some(Install::Copying) => return Err(COPYING.into()),
            Some(Install::Failed(at, why)) if at.elapsed() < Duration::from_secs(60) => return Err(why.clone()),
            _ => {}
        }
        let failed = |why: String| {
            eprintln!("wired-reader is unavailable on {machine}: {why}");
            Install::Failed(Instant::now(), why)
        };
        match self.find(machine).await {
            Ok(Found::Ready(installed)) => {
                *state = Some(Install::Ready(installed.clone()));
                Ok(installed)
            }
            // A slow link can take longer to copy the reader than the phone waits
            // for a reply, so the copy runs on its own. Until it finishes, the
            // machine's conversations show as unavailable.
            Ok(Found::Copy(copy)) => {
                *state = Some(Install::Copying);
                let (hc, slot, machine) = (self.hc.clone(), slot.clone(), machine.to_string());
                tokio::spawn(async move {
                    let result = copy_reader(hc.as_ref(), &machine, copy).await;
                    *slot.lock().await = Some(match result {
                        Ok(installed) => Install::Ready(installed),
                        Err(why) => {
                            eprintln!("wired-reader is unavailable on {machine}: {why}");
                            Install::Failed(Instant::now(), why)
                        }
                    });
                });
                Err(COPYING.into())
            }
            Err(why) => {
                *state = Some(failed(why.clone()));
                Err(why)
            }
        }
    }

    /// Forgets an installed reader that stopped working, so the next call reinstalls it.
    pub async fn forget(&self, machine: &str) {
        let slot = self.installs.lock().unwrap().get(machine).cloned();
        if let Some(slot) = slot {
            *slot.lock().await = None;
        }
    }

    /// Checks whether the machine already has this bridge's reader.
    async fn find(&self, machine: &str) -> Result<Found, String> {
        let hc = self.hc.as_ref();
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_string();
        let probe = exec_line(hc, machine, "echo %PROCESSOR_ARCHITECTURE% %USERPROFILE%").await.map_err(|e| format!("{e:?}"))?;
        let probe = text(&probe.stdout);
        let (platform, home, windows) = if !probe.starts_with('%') && !probe.is_empty() {
            let (arch, home) = probe.split_once(' ').unwrap_or((&probe, ""));
            (platform("windows", arch), home.to_string(), true)
        } else {
            let unix = exec_line(hc, machine, "uname -sm; printf %s \"$HOME\"").await.map_err(|e| format!("{e:?}"))?;
            let unix = String::from_utf8_lossy(&unix.stdout).to_string();
            let mut lines = unix.lines();
            let system = lines.next().unwrap_or("").trim().to_string();
            let home = lines.next().unwrap_or("").trim().to_string();
            let (os, arch) = system.split_once(' ').unwrap_or((&system, ""));
            (platform(os, arch), home, false)
        };
        let platform = platform.ok_or_else(|| format!("unsupported machine ({probe})"))?;
        if home.is_empty() {
            return Err("home folder unknown".into());
        }
        let local = self.binary_for(platform).ok_or_else(|| format!("no wired-reader built for {platform}"))?;
        let bytes = std::fs::read(&local).map_err(|e| e.to_string())?;
        let hash = &sha256_hex(&bytes)[..12];
        let (separator, suffix) = if windows { ("\\", ".exe") } else { ("/", "") };
        let path = format!("{home}{separator}.wired{separator}bin{separator}wired-reader-{hash}{suffix}");
        if reader_version(hc, machine, &path).await.as_deref() == Some(wired_reader::version().as_str()) {
            return Ok(Found::Ready(Installed { path }));
        }
        Ok(Found::Copy(Copy { path, bytes, windows }))
    }

    fn local(&self, terminals: Vec<Value>, conversation_for: Option<String>, before: Option<u64>) -> BoxFuture<'_, Vec<Value>> {
        let cache = if conversation_for.is_some() { self.page_cache.clone() } else { self.list_cache.clone() };
        let home = self.home.clone();
        Box::pin(async move {
            let addresses: Vec<Value> = terminals.iter().map(|t| get(t, "address").cloned().unwrap_or(Value::Null)).collect();
            let work = tokio::task::spawn_blocking(move || {
                let request = Request { terminals, conversation_for, before };
                let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
                let result = collect(&request, &home, &mut cache);
                cache.prune(2000, 24);
                result
            });
            work.await.unwrap_or_else(|_| failed(&addresses))
        })
    }

    async fn remote(&self, machine: &str, terminals: Vec<Value>, conversation_for: Option<String>, before: Option<u64>) -> Vec<Value> {
        let addresses: Vec<Value> = terminals.iter().map(|t| get(t, "address").cloned().unwrap_or(Value::Null)).collect();
        let Ok(reader) = self.reader(machine).await else { return failed(&addresses) };
        let request = json!({"terminals": terminals, "conversationFor": conversation_for, "before": before});
        let input = serde_json::to_vec(&request).unwrap_or_default();
        match exec(self.hc.as_ref(), machine, &[&reader.path, "collect"], Some(&input), 25.0).await {
            Ok(result) if result.ok() => match serde_json::from_slice::<Vec<Value>>(&result.stdout) {
                Ok(items) => items,
                Err(_) => failed(&addresses),
            },
            Ok(result) => {
                if result.code.is_none() && !result.timed_out {
                    self.forget(machine).await;
                }
                failed(&addresses)
            }
            Err(HcError::Failed(_)) => {
                self.forget(machine).await;
                failed(&addresses)
            }
            Err(_) => failed(&addresses),
        }
    }
}

fn failed(addresses: &[Value]) -> Vec<Value> {
    addresses
        .iter()
        .map(|address| {
            json!({"address": address, "conversation": {"messages": [], "hasMore": false, "unavailable": "session_connection_failed"}})
        })
        .collect()
}

impl Sessions for Provider {
    fn sessions(&self, terminals: Vec<Value>, conversation_for: Option<String>, before: Option<u64>) -> BoxFuture<'_, Vec<Value>> {
        Box::pin(async move {
            let mut groups: Vec<(String, Vec<Value>)> = Vec::new();
            for terminal in terminals {
                let machine = machine_of(get_str(&terminal, "address").unwrap_or("")).to_string();
                match groups.iter_mut().find(|(m, _)| *m == machine) {
                    Some((_, group)) => group.push(terminal),
                    None => groups.push((machine, vec![terminal])),
                }
            }
            let work = groups.into_iter().map(|(machine, group)| {
                let wanted = conversation_for.clone();
                async move {
                    if machine.is_empty() {
                        self.local(group, wanted, before).await
                    } else {
                        self.remote(&machine, group, wanted, before).await
                    }
                }
            });
            join_all(work).await.into_iter().flatten().collect()
        })
    }
}

/// Runs futures concurrently and keeps their order.
pub async fn join_all<F: std::future::Future>(futures: impl IntoIterator<Item = F>) -> Vec<F::Output> {
    let mut pending: Vec<Pin<Box<F>>> = futures.into_iter().map(Box::pin).collect();
    let mut results: Vec<Option<F::Output>> = pending.iter().map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut done = true;
        for (i, future) in pending.iter_mut().enumerate() {
            if results[i].is_none() {
                match future.as_mut().poll(cx) {
                    std::task::Poll::Ready(value) => results[i] = Some(value),
                    std::task::Poll::Pending => done = false,
                }
            }
        }
        if done {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    results.into_iter().map(Option::unwrap).collect()
}

use std::pin::Pin;

/// Where reader binaries for other machines live.
pub fn reader_folders(config_folder: &Path) -> Vec<PathBuf> {
    vec![config_folder.join("readers")]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_launch_folder_gives_distinct_projects() {
        let base = json!({"cwd": "D:\\work\\orbit-api", "status": {"app": "codex", "state": "working"}});
        let mut atlas = base.clone();
        atlas["title"] = json!("⠧ Windows에서 재현 확인 | atlas-core");
        let mut orbit = base.clone();
        orbit["title"] = json!("⠏ 패키지 업로드 | orbit-api");
        let atlas = display_terminal(&atlas, None);
        assert_eq!(atlas["project"], "atlas-core");
        assert_eq!(atlas["sessionTitle"], "Windows에서 재현 확인");
        assert_eq!(display_terminal(&orbit, None)["project"], "orbit-api");
        assert_eq!(atlas["status"]["state"], "working");
    }

    #[test]
    fn response_time_and_turn_start_survive_projection() {
        let metadata = json!({"lastResponseAt": "2026-01-01T10:00:00Z", "lastResponseText": "변경한 내용을 확인했습니다.", "turnStartedAt": "2026-01-01T11:00:00Z"});
        let working = display_terminal(&json!({"status": {"state": "working"}, "status_ms": 100}), Some(&metadata));
        assert_eq!(working["lastResponseAt"], metadata["lastResponseAt"]);
        assert_eq!(working["lastResponseText"], metadata["lastResponseText"]);
        assert_eq!(working["workingSince"], metadata["turnStartedAt"]);
        assert_eq!(display_terminal(&json!({"status": {"state": "done"}}), Some(&metadata))["workingSince"], Value::Null);
    }

    #[test]
    fn claude_waiting_on_a_background_command_shows_background_work() {
        let session = json!({"claudeStatus": "shell", "claudeStatusAt": 1767268800000i64});
        let waiting = display_terminal(&json!({"status": {"app": "claude-code", "state": "done"}}), Some(&session));
        assert_eq!(waiting["background"], true);
        assert_eq!(waiting["workingSince"], "2026-01-01T12:00:00.000Z");
        assert_eq!(waiting["status"]["state"], "done");
        let busy = display_terminal(&json!({"status": {"state": "working"}, "status_ms": 5}), Some(&session));
        assert_eq!(busy["background"], false);
        let idle = json!({"claudeStatus": "idle"});
        assert_eq!(display_terminal(&json!({"status": {"state": "done"}}), Some(&idle))["background"], false);
    }

    #[test]
    fn claude_sent_to_the_background_shows_working_from_its_own_status() {
        let job = json!({"agent": "claude-code", "parked": true, "claudeStatus": "busy", "claudeStatusAt": 7});
        let shown = display_terminal(&json!({"agent": "powershell.exe", "status": null}), Some(&job));
        assert_eq!(shown["agent"], "claude-code");
        assert_eq!(shown["background"], true);
        assert_eq!(shown["workingSince"], "1970-01-01T00:00:00.007Z");
        let mut finished = job.clone();
        finished["claudeStatus"] = json!("idle");
        assert_eq!(display_terminal(&json!({"status": null}), Some(&finished))["background"], false);
    }

    #[test]
    fn cursor_binding_supplies_status_and_timer() {
        let session = json!({"agent": "cursor", "cursorState": "working", "turnStartedAt": "2026-01-01T00:00:00Z", "sessionId": "chat"});
        let shown = display_terminal(&json!({"agent": "powershell", "status": null}), Some(&session));
        assert_eq!(shown["agent"], "cursor");
        assert_eq!(shown["status"]["state"], "working");
        assert_eq!(shown["workingSince"], "2026-01-01T00:00:00Z");
    }

    #[test]
    fn missing_values_stay_out_of_the_projection() {
        let shown = display_terminal(&json!({"address": "t1"}), None);
        assert!(shown.get("agent").is_none());
        assert!(shown.get("project").is_none());
        assert_eq!(shown["sessionTitle"], "");
    }

    #[test]
    fn agent_comes_from_status_or_program_name() {
        assert_eq!(with_agent(json!({"status": {"app": "codex"}, "argv": ["node"]}))["agent"], "codex");
        assert_eq!(with_agent(json!({"status": null, "argv": ["C:\\Windows\\powershell.exe"]}))["agent"], "powershell.exe");
        assert!(with_agent(json!({"status": null}))["agent"].is_null());
    }
}
