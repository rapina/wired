//! API tests with a fake Herdr, ported from the Node bridge's tests.

use crate::hc::{BoxFuture, HcApi, HcError};
use crate::media::{Asset, FileInfo, Source};
use crate::push::Hub;
use crate::server::{Bridge, Options};
use crate::sessions::Sessions;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::Request;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Handler = dyn Fn(&str, &Value) -> Result<Value, HcError> + Send + Sync;

struct FakeHc {
    calls: Mutex<Vec<(String, Value)>>,
    answer: Box<Handler>,
}

impl HcApi for FakeHc {
    fn call<'a>(&'a self, method: &'a str, params: Value) -> BoxFuture<'a, Result<Value, HcError>> {
        self.calls.lock().unwrap().push((method.to_string(), params.clone()));
        let result = (self.answer)(method, &params);
        Box::pin(async move { result })
    }
}

impl FakeHc {
    fn count(&self, method: &str) -> usize {
        self.calls.lock().unwrap().iter().filter(|(m, _)| m == method).count()
    }
    fn calls(&self, method: &str) -> Vec<Value> {
        self.calls.lock().unwrap().iter().filter(|(m, _)| m == method).map(|(_, p)| p.clone()).collect()
    }
}

type SessionFn = dyn Fn(&[Value]) -> Vec<Value> + Send + Sync;

struct FakeSessions(Box<SessionFn>);

impl Sessions for FakeSessions {
    fn sessions(&self, terminals: Vec<Value>, _: Option<String>, _: Option<u64>) -> BoxFuture<'_, Vec<Value>> {
        let result = (self.0)(&terminals);
        Box::pin(async move { result })
    }
}

struct NoMedia;

impl Source for NoMedia {
    fn read<'a>(&'a self, _: &'a Asset, _: u64, _: u64) -> BoxFuture<'a, Result<(FileInfo, Bytes), crate::media::Failure>> {
        Box::pin(async { Err(crate::media::Failure::new(502, "media_failed")) })
    }
}

const TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

struct Fixture {
    bridge: Arc<Bridge>,
    hc: Arc<FakeHc>,
}

fn fixture(
    answer: impl Fn(&str, &Value) -> Result<Value, HcError> + Send + Sync + 'static,
    sessions: impl Fn(&[Value]) -> Vec<Value> + Send + Sync + 'static,
    folder: Option<&Path>,
    source: Arc<dyn Source>,
) -> Fixture {
    let hc = Arc::new(FakeHc { calls: Mutex::new(vec![]), answer: Box::new(answer) });
    let bridge = Bridge::new(Options {
        token: TOKEN.into(),
        hc: hc.clone(),
        sessions: Arc::new(FakeSessions(Box::new(sessions))),
        push: Arc::new(Hub::new(folder, None, None, None)),
        media: crate::media::Store::new(source),
        folder: folder.map(Path::to_path_buf),
        machine_name: "desk".into(),
    })
    .unwrap();
    Fixture { bridge, hc }
}

struct Reply {
    status: u16,
    headers: hyper::HeaderMap,
    body: Bytes,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

async fn call_with(bridge: &Arc<Bridge>, path: &str, body: Option<&Value>, headers: &[(&str, &str)]) -> Reply {
    let mut request = Request::builder().uri(path).method(if body.is_some() { "POST" } else { "GET" });
    request = request.header("Authorization", format!("Bearer {TOKEN}")).header("Content-Type", "application/json");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let body = body.map(|b| Bytes::from(b.to_string())).unwrap_or_default();
    let response = bridge.clone().handle(request.body(Full::new(body)).unwrap()).await;
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.map(|c| c.to_bytes()).unwrap_or_default();
    Reply { status, headers, body }
}

async fn call(bridge: &Arc<Bridge>, path: &str, body: Option<&Value>) -> Reply {
    call_with(bridge, path, body, &[]).await
}

/// Waits for a background delivery to settle.
async fn settled(bridge: &Arc<Bridge>, id: &str) -> Value {
    for _ in 0..100 {
        let receipt = call(bridge, &format!("/v1/receipt?id={id}"), None).await.json();
        if receipt["state"] != "sending" {
            return receipt;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("delivery never finished");
}

fn base_terminal() -> Value {
    json!({"address": "desktop/t1", "state": "live", "created_ms": 123, "status": {"app": "codex", "state": "idle"}})
}

fn message(id: &str) -> Value {
    json!({"id": id, "address": "desktop/t1", "createdMs": 123, "text": "메시지 $(secret) `literal` \"quotes\"\n두 번째 줄"})
}

const ID: &str = "12345678-abcd-1234-abcd-123456789000";

fn plain_hc(terminal: Value, send: Result<Value, HcError>) -> impl Fn(&str, &Value) -> Result<Value, HcError> + Send + Sync {
    move |method, _| match method {
        "terminal.get" => Ok(terminal.clone()),
        "terminal.list" => Ok(json!({"terminals": [], "machines": [], "hidden_finished": 0})),
        "terminal.send" => send.clone(),
        _ => Ok(json!({"text": "<script>alert(1)</script>"})),
    }
}

fn no_sessions(_: &[Value]) -> Vec<Value> {
    vec![]
}

#[tokio::test]
async fn requires_authentication() {
    let f = fixture(plain_hc(base_terminal(), Ok(json!({}))), no_sessions, None, Arc::new(NoMedia));
    let request = Request::builder().uri("/v1/snapshot").header("Authorization", "Bearer wrong").body(Full::new(Bytes::new())).unwrap();
    assert_eq!(f.bridge.clone().handle(request).await.status(), 401);
    assert_eq!(f.hc.calls.lock().unwrap().len(), 0);
    let browser = call_with(&f.bridge, "/v1/snapshot", None, &[("Origin", "https://example.com")]).await;
    assert_eq!(browser.status, 403);
}

#[tokio::test]
async fn passes_text_whole_and_deduplicates_concurrent_retries() {
    let f = fixture(plain_hc(base_terminal(), Ok(json!({"turn": 1, "started": true}))), no_sessions, None, Arc::new(NoMedia));
    let body = message(ID);
    let (a, b) = tokio::join!(call(&f.bridge, "/v1/message", Some(&body)), call(&f.bridge, "/v1/message", Some(&body)));
    assert!(a.status < 300 && b.status < 300, "{} {}", a.status, b.status);
    settled(&f.bridge, ID).await;
    let sends = f.hc.calls("terminal.send");
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0]["text"], body["text"]);
    assert_eq!(sends[0]["if"], "idle");
}

#[tokio::test]
async fn rejects_shell_blocked_and_replaced_terminals() {
    let mut shell = base_terminal();
    shell["status"] = json!({"app": "powershell.exe", "state": "idle"});
    let mut blocked = base_terminal();
    blocked["status"] = json!({"app": "codex", "state": "blocked"});
    let mut replaced = base_terminal();
    replaced["created_ms"] = json!(999);
    for terminal in [shell, blocked, replaced] {
        let f = fixture(plain_hc(terminal, Ok(json!({}))), no_sessions, None, Arc::new(NoMedia));
        assert_eq!(call(&f.bridge, "/v1/message", Some(&message(ID))).await.status, 409);
        assert_eq!(f.hc.count("terminal.send"), 0);
    }
}

#[tokio::test]
async fn rejects_options_disguised_as_terminals_and_control_sequences() {
    let f = fixture(plain_hc(base_terminal(), Ok(json!({}))), no_sessions, None, Arc::new(NoMedia));
    let mut option = message(ID);
    option["address"] = json!("--help");
    let mut escape = message(ID);
    escape["text"] = json!("\u{1b}[31m");
    for body in [option, escape] {
        assert_eq!(call(&f.bridge, "/v1/message", Some(&body)).await.status, 400);
    }
    assert_eq!(f.hc.calls.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn deduplication_survives_restart_and_ids_cannot_be_reused() {
    let folder = tempfile::tempdir().unwrap();
    let f = fixture(plain_hc(base_terminal(), Ok(json!({"turn": 1}))), no_sessions, Some(folder.path()), Arc::new(NoMedia));
    call(&f.bridge, "/v1/message", Some(&message(ID))).await;
    settled(&f.bridge, ID).await;
    let g = fixture(plain_hc(base_terminal(), Ok(json!({"turn": 1}))), no_sessions, Some(folder.path()), Arc::new(NoMedia));
    assert_eq!(call(&g.bridge, "/v1/message", Some(&message(ID))).await.status, 200);
    assert_eq!(g.hc.calls.lock().unwrap().len(), 0);
    let mut different = message(ID);
    different["text"] = json!("different");
    assert_eq!(call(&g.bridge, "/v1/message", Some(&different)).await.status, 409);
}

#[tokio::test]
async fn ambiguous_sends_are_recorded_and_never_retried() {
    let f = fixture(plain_hc(base_terminal(), Err(HcError::Timeout)), no_sessions, None, Arc::new(NoMedia));
    call(&f.bridge, "/v1/message", Some(&message(ID))).await;
    assert_eq!(settled(&f.bridge, ID).await["state"], "unknown");
    call(&f.bridge, "/v1/message", Some(&message(ID))).await;
    assert_eq!(f.hc.count("terminal.send"), 1);
}

#[tokio::test]
async fn unconfirmed_start_stays_uncertain() {
    let f = fixture(
        plain_hc(base_terminal(), Ok(json!({"started": false, "status": "idle", "turn": 1}))),
        no_sessions,
        None,
        Arc::new(NoMedia),
    );
    call(&f.bridge, "/v1/message", Some(&message(ID))).await;
    let receipt = settled(&f.bridge, ID).await;
    assert_eq!((receipt["state"].as_str(), receipt["message"].as_str()), (Some("unknown"), Some("delivery_uncertain")));
    call(&f.bridge, "/v1/message", Some(&message(ID))).await;
    assert_eq!(f.hc.count("terminal.send"), 1);
}

#[tokio::test]
async fn old_receipts_with_started_false_are_corrected_on_startup() {
    let folder = tempfile::tempdir().unwrap();
    let saved = json!([[ID, {"id": ID, "address": "desktop/t1", "state": "sent", "result": {"started": false}}]]);
    std::fs::write(folder.path().join("receipts.json"), saved.to_string()).unwrap();
    let f = fixture(plain_hc(base_terminal(), Ok(json!({}))), no_sessions, Some(folder.path()), Arc::new(NoMedia));
    assert_eq!(call(&f.bridge, &format!("/v1/receipt?id={ID}"), None).await.json()["state"], "unknown");
}

#[tokio::test]
async fn damaged_receipts_are_set_aside() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("receipts.json"), [0u8; 64]).unwrap();
    fixture(plain_hc(base_terminal(), Ok(json!({}))), no_sessions, Some(folder.path()), Arc::new(NoMedia));
    let names: Vec<String> = std::fs::read_dir(folder.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into()).collect();
    assert_eq!(names.iter().filter(|n| n.starts_with("receipts.json.corrupt-")).count(), 1);
}

#[tokio::test]
async fn terminal_without_a_session_cannot_send() {
    let f = fixture(plain_hc(base_terminal(), Ok(json!({}))), no_sessions, None, Arc::new(NoMedia));
    assert_eq!(call(&f.bridge, "/v1/terminal?address=desktop/t1", None).await.json()["canSend"], false);
}

#[tokio::test]
async fn bodies_must_be_small_json() {
    let f = fixture(plain_hc(base_terminal(), Ok(json!({}))), no_sessions, None, Arc::new(NoMedia));
    let request = Request::builder()
        .uri("/v1/message")
        .method("POST")
        .header("Authorization", format!("Bearer {TOKEN}"))
        .header("Content-Type", "text/plain")
        .body(Full::new(Bytes::from("{}")))
        .unwrap();
    assert_eq!(f.bridge.clone().handle(request).await.status(), 415);
    let mut long = message(ID);
    long["text"] = json!("x".repeat(30000));
    assert_eq!(call(&f.bridge, "/v1/message", Some(&long)).await.status, 413);
    assert_eq!(call(&f.bridge, "/v1/nothing", None).await.status, 404);
}

// Interaction dialogs.

fn blocked_terminal() -> Value {
    json!({"address": "desktop/t1", "state": "live", "created_ms": 123, "status_ms": 456,
           "status": {"state": "blocked", "app": "claude-code", "kind": "question"}})
}

const SCREEN: &str = "Old conversation and debug output
─────────────────────────────────
 ☐ Deployment

│ Which environment should be used?

❯ 1. Preview (Recommended)
     Only preview users can access it.
  2. Production
     Available to all users.
  3. Keep the current environment
     Leave the configuration unchanged.
  4. Type something.
─────────────────────────────────
  5. Chat about this

Enter to select · ↑/↓ to navigate · Esc to cancel";

struct Dialog {
    terminal: Value,
    screen: String,
    session: String,
    fail: bool,
}

fn dialog_fixture() -> (Fixture, Arc<Mutex<Dialog>>) {
    let state =
        Arc::new(Mutex::new(Dialog { terminal: blocked_terminal(), screen: SCREEN.into(), session: "session-one".into(), fail: false }));
    let (a, b) = (state.clone(), state.clone());
    let f = fixture(
        move |method, _| {
            let s = a.lock().unwrap();
            match method {
                "terminal.get" => Ok(s.terminal.clone()),
                "terminal.read" => Ok(json!({"complete": true, "how": "screen", "text": s.screen})),
                "terminal.keys" if s.fail => Err(HcError::Timeout),
                "terminal.keys" => Ok(json!({"turn": 1})),
                _ => Err(HcError::Failed("unexpected".into())),
            }
        },
        move |_| vec![json!({"sessionId": b.lock().unwrap().session, "conversation": {"messages": [], "hasMore": false}})],
        None,
        Arc::new(NoMedia),
    );
    (f, state)
}

fn answer(id: &str) -> Value {
    let screen = json!({"complete": true, "how": "screen", "text": SCREEN});
    let prompt = crate::interaction::parse_interaction(&blocked_terminal(), Some("session-one"), &screen).unwrap();
    json!({"id": id, "address": "desktop/t1", "createdMs": 123, "sessionId": "session-one", "text": "Production",
           "interaction": {"id": prompt["id"], "choiceId": "2"}})
}

#[tokio::test]
async fn choices_are_sent_as_keys_once_and_never_pasted() {
    let (f, _) = dialog_fixture();
    let detail = call(&f.bridge, "/v1/terminal?address=desktop/t1", None).await.json();
    assert_eq!(detail["canSend"], false);
    assert_eq!(detail["interaction"]["choices"].as_array().unwrap().len(), 3);
    let body = answer("answer-request-123456");
    let (a, b) = tokio::join!(call(&f.bridge, "/v1/message", Some(&body)), call(&f.bridge, "/v1/message", Some(&body)));
    assert!(a.status < 300 && b.status < 300);
    settled(&f.bridge, "answer-request-123456").await;
    assert_eq!(f.hc.calls("terminal.keys"), vec![json!({"terminal": "desktop/t1", "keys": ["down", "enter"]})]);
    assert_eq!(f.hc.count("terminal.send"), 0);
    assert_eq!(call(&f.bridge, "/v1/message", Some(&answer("another-request-12345"))).await.status, 409);
}

#[tokio::test]
async fn changed_dialogs_and_forged_choices_are_rejected_before_keys() {
    let changes: Vec<Box<dyn Fn(&mut Dialog)>> = vec![
        Box::new(|d| d.screen = SCREEN.replace("Which environment", "Which project")),
        Box::new(|d| d.screen = SCREEN.replace("❯ 1.", "  1.").replacen("  2.", "❯ 2.", 1)),
        Box::new(|d| d.session = "different".into()),
        Box::new(|d| d.terminal["created_ms"] = json!(999)),
        Box::new(|d| d.terminal["status"]["state"] = json!("working")),
    ];
    for change in changes {
        let (f, state) = dialog_fixture();
        change(&mut state.lock().unwrap());
        assert_eq!(call(&f.bridge, "/v1/message", Some(&answer("answer-request-123456"))).await.status, 409);
        assert_eq!(f.hc.count("terminal.keys"), 0);
    }
    let (f, _) = dialog_fixture();
    let mut forged = answer("answer-request-123456");
    forged["interaction"]["choiceId"] = json!("ctrl+c");
    assert_eq!(call(&f.bridge, "/v1/message", Some(&forged)).await.status, 400);
    assert_eq!(f.hc.count("terminal.keys"), 0);
}

#[tokio::test]
async fn unknown_key_delivery_is_never_repeated() {
    let (f, state) = dialog_fixture();
    state.lock().unwrap().fail = true;
    call(&f.bridge, "/v1/message", Some(&answer("answer-request-123456"))).await;
    assert_eq!(settled(&f.bridge, "answer-request-123456").await["state"], "unknown");
    call(&f.bridge, "/v1/message", Some(&answer("answer-request-123456"))).await;
    assert_eq!(call(&f.bridge, "/v1/message", Some(&answer("second-unknown-12345"))).await.status, 409);
    assert_eq!(f.hc.count("terminal.keys"), 1);
}

// Sessions in the terminal view.

#[tokio::test]
async fn antigravity_session_projects_workspace_and_can_send() {
    let terminal = json!({"address": "office/t3k", "created_ms": 456, "state": "live", "cwd": "C:\\workspace", "title": "powershell.exe",
                          "status": {"app": "antigravity", "state": "working"}, "status_ms": 500});
    let found = json!({"address": "office/t3k", "project": "cozy-sandbox", "workingCwd": "D:\\work\\cozy-sandbox", "sessionId": "conv-agy",
                       "sessionTitle": "Antigravity 지원", "turnStartedAt": "2026-11-30T00:10:00Z",
                       "conversation": {"messages": [{"id": "agy-1", "ordinal": 0, "role": "user", "text": "시작"}], "hasMore": false}});
    let t = terminal.clone();
    let f = fixture(move |_, _| Ok(t.clone()), move |_| vec![found.clone()], None, Arc::new(NoMedia));
    let detail = call(&f.bridge, "/v1/terminal?address=office/t3k", None).await.json();
    assert_eq!(detail["canSend"], true);
    assert_eq!(detail["terminal"]["project"], "cozy-sandbox");
    assert_eq!(detail["terminal"]["workingSince"], "2026-11-30T00:10:00Z");
}

#[tokio::test]
async fn terminal_view_uses_the_transcript_not_the_screen() {
    let terminal = json!({"address": "t1", "created_ms": 123, "state": "live", "status": {"app": "codex", "state": "working"},
                          "cwd": "D:\\work\\orbit-api", "title": "⠧ Fix | atlas-core"});
    let found = json!({"address": "t1", "project": "atlas-core", "workingCwd": "D:\\work\\atlas-core", "sessionId": "atlas-id",
                       "conversation": {"messages": [{"role": "user", "text": "질문"}, {"role": "assistant", "text": "답변"}], "hasMore": false}});
    let t = terminal.clone();
    let f = fixture(move |_, _| Ok(t.clone()), move |_| vec![found.clone()], None, Arc::new(NoMedia));
    let detail = call(&f.bridge, "/v1/terminal?address=t1", None).await.json();
    assert_eq!(detail["terminal"]["project"], "atlas-core");
    assert_eq!(detail["conversation"]["messages"].as_array().unwrap().len(), 2);
    assert!(detail.get("output").is_none());
    assert_eq!(f.hc.count("terminal.read"), 0);
    let stale = json!({"id": "1234567890123456", "address": "t1", "text": "test", "createdMs": 123, "sessionId": "old-session"});
    assert_eq!(call(&f.bridge, "/v1/message", Some(&stale)).await.status, 409);
    assert_eq!(f.hc.count("terminal.send"), 0);
}

#[tokio::test]
async fn snapshot_derives_agents_and_keeps_machines_short() {
    let listing = json!({"terminals": [{"address": "t1", "argv": ["C:\\Windows\\powershell.exe"], "status": null, "state": "live", "cwd": "C:\\work\\demo"}],
                         "machines": [{"name": "mac", "state": "connected", "target": "user@host", "id": "x"}], "hidden_finished": 2});
    let f = fixture(move |_, _| Ok(listing.clone()), no_sessions, None, Arc::new(NoMedia));
    let snapshot = call(&f.bridge, "/v1/snapshot", None).await.json();
    assert_eq!(snapshot["terminals"][0]["agent"], "powershell.exe");
    assert_eq!(snapshot["terminals"][0]["project"], "demo");
    assert_eq!(snapshot["machines"], json!([{"name": "mac", "state": "connected"}]));
    assert_eq!(snapshot["localMachine"], "desk");
    assert_eq!(snapshot["hidden_finished"], 2);
    call(&f.bridge, "/v1/snapshot", None).await;
    assert_eq!(f.hc.count("terminal.list"), 1, "a second snapshot within 1.5 s is served from the cache");
}

// Cursor.

#[tokio::test]
async fn cursor_sends_need_the_bound_idle_session_and_a_new_prompt_generation() {
    let terminal = json!({"address": "t1", "agent": "powershell", "state": "live", "created_ms": 123, "status": null});
    let binding = Arc::new(Mutex::new(json!({"agent": "cursor", "sessionId": "chat", "cursorState": "done", "cursorGeneration": "old"})));
    let (writer, reader) = (binding.clone(), binding.clone());
    let sends = Arc::new(AtomicUsize::new(0));
    let counter = sends.clone();
    let f = fixture(
        move |method, params| match method {
            "terminal.get" => Ok(terminal.clone()),
            "terminal.send" => {
                counter.fetch_add(1, Ordering::SeqCst);
                let mut b = writer.lock().unwrap();
                b["cursorGeneration"] = json!("new");
                b["cursorPrompt"] = params["text"].clone();
                Ok(json!({"started": null, "turn": 1}))
            }
            _ => Err(HcError::Failed("unexpected".into())),
        },
        move |_| vec![reader.lock().unwrap().clone()],
        None,
        Arc::new(NoMedia),
    );
    let body = json!({"id": "cursor-request-0001", "address": "t1", "createdMs": 123, "sessionId": "chat", "text": "hello"});
    assert_eq!(call(&f.bridge, "/v1/terminal?address=t1", None).await.json()["canSend"], true);
    let mut old = body.clone();
    old["sessionId"] = json!("old");
    assert_eq!(call(&f.bridge, "/v1/message", Some(&old)).await.status, 409);
    let mut missing = body.clone();
    missing.as_object_mut().unwrap().remove("sessionId");
    assert_eq!(call(&f.bridge, "/v1/message", Some(&missing)).await.status, 409);
    binding.lock().unwrap()["cursorState"] = json!("working");
    assert_eq!(call(&f.bridge, "/v1/terminal?address=t1", None).await.json()["canSend"], false);
    assert_eq!(call(&f.bridge, "/v1/message", Some(&body)).await.status, 409);
    assert_eq!(sends.load(Ordering::SeqCst), 0);
    binding.lock().unwrap()["cursorState"] = json!("done");
    assert_eq!(call(&f.bridge, "/v1/message", Some(&body)).await.status, 202);
    assert_eq!(settled(&f.bridge, "cursor-request-0001").await["state"], "sent");
    assert_eq!(call(&f.bridge, "/v1/message", Some(&body)).await.status, 200);
    assert_eq!(sends.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn unacknowledged_cursor_sends_stay_uncertain() {
    let terminal = json!({"address": "t1", "state": "live", "created_ms": 123, "agent": "powershell"});
    let binding =
        json!({"agent": "cursor", "sessionId": "chat", "cursorState": "done", "cursorGeneration": "same", "cursorPrompt": "hello"});
    let f = fixture(
        move |method, _| match method {
            "terminal.send" => Ok(json!({"started": true, "turn": 1})),
            _ => Ok(terminal.clone()),
        },
        move |_| vec![binding.clone()],
        None,
        Arc::new(NoMedia),
    );
    let body = json!({"id": "cursor-request-0002", "address": "t1", "createdMs": 123, "sessionId": "chat", "text": "hello"});
    call(&f.bridge, "/v1/message", Some(&body)).await;
    assert_eq!(settled(&f.bridge, "cursor-request-0002").await["state"], "unknown");
    assert_eq!(f.hc.count("terminal.send"), 1);
}

// Media.

struct SlowMedia {
    reads: AtomicUsize,
    running: AtomicUsize,
    most: AtomicUsize,
}

impl Source for SlowMedia {
    fn read<'a>(&'a self, asset: &'a Asset, offset: u64, length: u64) -> BoxFuture<'a, Result<(FileInfo, Bytes), crate::media::Failure>> {
        Box::pin(async move {
            assert_eq!((asset.machine.as_str(), asset.root.as_str()), ("remote", "/workspace/demo"));
            self.reads.fetch_add(1, Ordering::SeqCst);
            let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(30)).await;
            self.running.fetch_sub(1, Ordering::SeqCst);
            let data = &b"0123456789"[(offset as usize).min(10)..((offset + length) as usize).min(10)];
            Ok((FileInfo { size: 10, mime: "video/mp4".into(), modified: 1 }, Bytes::copy_from_slice(data)))
        })
    }
}

#[tokio::test]
async fn media_authenticates_coalesces_reads_supports_ranges_and_rejects_replaced_sessions() {
    let terminal = json!({"address": "remote/t1", "created_ms": 1, "cwd": "/workspace/demo", "state": "live", "status": {"app": "codex"}});
    let replaced = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = replaced.clone();
    let listing = json!({"terminals": [terminal.clone()], "machines": []});
    let source = Arc::new(SlowMedia { reads: AtomicUsize::new(0), running: AtomicUsize::new(0), most: AtomicUsize::new(0) });
    let f = fixture(
        move |method, _| Ok(if method == "terminal.list" { listing.clone() } else { terminal.clone() }),
        move |_| {
            let session = if flag.load(Ordering::SeqCst) { "new" } else { "old" };
            vec![json!({"address": "remote/t1", "sessionId": session, "conversation": {"messages": [
                {"id": "one", "text": "[clip](artifacts/clip.mp4) [two](artifacts/two.mp4) [three](artifacts/three.mp4)"}]}})]
        },
        None,
        source.clone(),
    );
    let detail = call(&f.bridge, "/v1/terminal?address=remote/t1", None).await.json();
    let item = &detail["conversation"]["messages"][0]["media"][0];
    let mut keys: Vec<&String> = item.as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["id", "kind", "name", "path"]);
    let path = format!("/v1/media?id={}", item["id"].as_str().unwrap());
    let anonymous = Request::builder().uri(&path).body(Full::new(Bytes::new())).unwrap();
    assert_eq!(f.bridge.clone().handle(anonymous).await.status(), 401);
    assert_eq!(call_with(&f.bridge, &path, None, &[("Origin", "https://example.com")]).await.status, 403);
    let (first, second) = tokio::join!(
        call_with(&f.bridge, &path, None, &[("Range", "bytes=2-5")]),
        call_with(&f.bridge, &path, None, &[("Range", "bytes=-2")])
    );
    assert_eq!(first.status, 206);
    assert_eq!(first.headers["content-range"], "bytes 2-5/10");
    assert_eq!(&first.body[..], b"2345");
    assert_eq!(&second.body[..], b"89");
    assert_eq!(source.reads.load(Ordering::SeqCst), 1, "both ranges share one read");
    let whole = call(&f.bridge, &path, None).await;
    assert_eq!((whole.status, &whole.body[..]), (200, &b"0123456789"[..]));
    let unsatisfiable = call_with(&f.bridge, &path, None, &[("Range", "bytes=11-")]).await;
    assert_eq!(unsatisfiable.status, 416);
    assert_eq!(unsatisfiable.headers["content-range"], "bytes */10");
    assert_eq!(call(&f.bridge, "/v1/media?id=../../secret", None).await.status, 404);
    replaced.store(true, Ordering::SeqCst);
    call(&f.bridge, "/v1/terminal?address=remote/t1", None).await;
    assert_eq!(call(&f.bridge, &path, None).await.status, 410);
}

#[tokio::test]
async fn media_streams_large_files_in_pieces() {
    struct Big;
    impl Source for Big {
        fn read<'a>(&'a self, _: &'a Asset, offset: u64, length: u64) -> BoxFuture<'a, Result<(FileInfo, Bytes), crate::media::Failure>> {
            let size = 3 * crate::media::CHUNK + 5;
            let end = (offset + length).min(size);
            let data: Vec<u8> = (offset..end).map(|i| (i % 251) as u8).collect();
            Box::pin(async move { Ok((FileInfo { size, mime: "video/mp4".into(), modified: 7 }, Bytes::from(data))) })
        }
    }
    let terminal = json!({"address": "remote/t2", "created_ms": 1, "cwd": "/w", "state": "live", "status": {"app": "codex"}});
    let f = fixture(
        move |_, _| Ok(terminal.clone()),
        |_| vec![json!({"address": "remote/t2", "sessionId": "s", "conversation": {"messages": [{"text": "`/w/big.mp4`"}]}})],
        None,
        Arc::new(Big),
    );
    let detail = call(&f.bridge, "/v1/terminal?address=remote/t2", None).await.json();
    let path = format!("/v1/media?id={}", detail["conversation"]["messages"][0]["media"][0]["id"].as_str().unwrap());
    let start = crate::media::CHUNK - 3;
    let reply = call_with(&f.bridge, &path, None, &[("Range", &format!("bytes={start}-"))]).await;
    let size = 3 * crate::media::CHUNK + 5;
    assert_eq!(reply.status, 206);
    assert_eq!(reply.body.len() as u64, size - start);
    assert!(reply.body.iter().enumerate().all(|(i, b)| *b == ((start + i as u64) % 251) as u8));
}

// Push endpoints.

#[tokio::test]
async fn push_endpoints_require_authentication_and_reject_invalid_registration() {
    struct Quiet;
    impl crate::push::Sender for Quiet {
        fn send(&self, _: &str, _: &Value) -> Result<(), crate::push::SendError> {
            Ok(())
        }
    }
    let config = crate::push::PushConfig { options: json!({"projectId": "example-project"}), account: json!({}) };
    let bridge = Bridge::new(Options {
        token: TOKEN.into(),
        hc: Arc::new(FakeHc { calls: Mutex::new(vec![]), answer: Box::new(|_, _| Ok(json!({"terminals": []}))) }),
        sessions: Arc::new(FakeSessions(Box::new(no_sessions))),
        push: Arc::new(Hub::new(None, Some(config), Some(Arc::new(Quiet)), None)),
        media: crate::media::Store::new(Arc::new(NoMedia)),
        folder: None,
        machine_name: "desk".into(),
    })
    .unwrap();
    let anonymous = Request::builder().uri("/v1/push/options").body(Full::new(Bytes::new())).unwrap();
    assert_eq!(bridge.clone().handle(anonymous).await.status(), 401);
    assert_eq!(call(&bridge, "/v1/push/options", None).await.status, 200);
    assert_eq!(call(&bridge, "/v1/push/device", Some(&json!({"id": "bad", "token": "bad"}))).await.status, 400);
    let device = json!({"id": crate::util::uuid_v4(), "token": "test-device-token-".repeat(4)});
    assert!(call(&bridge, "/v1/push/device", Some(&device)).await.status < 300);
}

#[tokio::test]
async fn remote_playback_reads_each_piece_once_and_keeps_it() {
    struct Counted(Mutex<Vec<(u64, u64)>>);
    impl Source for Counted {
        fn read<'a>(&'a self, _: &'a Asset, offset: u64, length: u64) -> BoxFuture<'a, Result<(FileInfo, Bytes), crate::media::Failure>> {
            self.0.lock().unwrap().push((offset / crate::media::CHUNK, length / crate::media::CHUNK));
            let size = 8 * crate::media::CHUNK + 5;
            let end = (offset + length).min(size);
            let data: Vec<u8> = (offset..end).map(|i| (i % 253) as u8).collect();
            Box::pin(async move { Ok((FileInfo { size, mime: "video/mp4".into(), modified: 7 }, Bytes::from(data))) })
        }
    }
    let source = Arc::new(Counted(Mutex::new(vec![])));
    let terminal = json!({"address": "remote/t3", "created_ms": 1, "cwd": "/w", "state": "live", "status": {"app": "codex"}});
    let f = fixture(
        move |_, _| Ok(terminal.clone()),
        |_| vec![json!({"address": "remote/t3", "sessionId": "s", "conversation": {"messages": [{"text": "`/w/long.mp4`"}]}})],
        None,
        source.clone(),
    );
    let detail = call(&f.bridge, "/v1/terminal?address=remote/t3", None).await.json();
    let path = format!("/v1/media?id={}", detail["conversation"]["messages"][0]["media"][0]["id"].as_str().unwrap());
    let whole = call_with(&f.bridge, &path, None, &[("Range", "bytes=0-")]).await;
    assert_eq!(whole.body.len() as u64, 8 * crate::media::CHUNK + 5);
    assert!(whole.body.iter().enumerate().all(|(i, b)| *b == (i % 253) as u8));
    // (first piece, pieces) of each read.
    assert_eq!(*source.0.lock().unwrap(), (0..9).map(|i| (i, 1)).collect::<Vec<_>>());
    let again = call_with(&f.bridge, &path, None, &[("Range", "bytes=3000000-3000009")]).await;
    assert_eq!(again.status, 206);
    assert_eq!(source.0.lock().unwrap().len(), 9, "played pieces come from the cache");
}

// Remote readers.

#[tokio::test]
async fn a_missing_reader_is_copied_without_holding_up_the_reply() {
    use base64::Engine;
    let engine = base64::engine::general_purpose::STANDARD;
    let folder = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(folder.path().join("macos-aarch64")).unwrap();
    std::fs::write(folder.path().join("macos-aarch64/wired-reader"), b"reader binary").unwrap();
    let copied = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = copied.clone();
    let output = move |text: &str| Ok(json!({"stdout": engine.encode(text), "stderr": "", "code": 0}));
    let hc = Arc::new(FakeHc {
        calls: Mutex::new(vec![]),
        answer: Box::new(move |method, params| match method {
            "file.write" => {
                std::thread::sleep(Duration::from_millis(50));
                flag.store(true, Ordering::SeqCst);
                Ok(json!({"bytes": 13}))
            }
            _ if params["line"].as_str().is_some_and(|l| l.starts_with("echo")) => output("%PROCESSOR_ARCHITECTURE% %USERPROFILE%"),
            _ if params["line"].as_str().is_some_and(|l| l.starts_with("uname")) => output("Darwin arm64\n/srv/test"),
            _ if params["argv"][1] == "version" && flag.load(Ordering::SeqCst) => output(&wired_reader::version()),
            _ if params["argv"][1] == "version" => Ok(json!({"stdout": "", "stderr": "", "code": 127})),
            _ => output(""),
        }),
    });
    let provider = crate::sessions::Provider::new(hc.clone(), vec![folder.path().to_path_buf()]);
    let first = provider.reader("mac").await;
    assert!(first.unwrap_err().contains("copying"));
    assert!(provider.reader("mac").await.is_err(), "no second copy while the first runs");
    for _ in 0..100 {
        if provider.reader("mac").await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let installed = provider.reader("mac").await.unwrap();
    assert!(installed.path.starts_with("/srv/test/.wired/bin/wired-reader-"), "{}", installed.path);
    assert_eq!(hc.count("file.write"), 1);
    let chmod = hc.calls("machine.exec").into_iter().filter(|p| p["argv"][0] == "chmod").count();
    assert_eq!(chmod, 1);
}

#[tokio::test]
async fn a_reader_that_arrived_despite_a_failed_write_is_used() {
    use base64::Engine;
    let engine = base64::engine::general_purpose::STANDARD;
    let folder = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(folder.path().join("macos-aarch64")).unwrap();
    std::fs::write(folder.path().join("macos-aarch64/wired-reader"), b"reader binary").unwrap();
    let arrived = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let executable = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (written, chmodded) = (arrived.clone(), executable.clone());
    let output = move |text: &str| Ok(json!({"stdout": engine.encode(text), "stderr": "", "code": 0}));
    let hc = Arc::new(FakeHc {
        calls: Mutex::new(vec![]),
        answer: Box::new(move |method, params| match method {
            "file.write" => {
                written.store(true, Ordering::SeqCst);
                Err(HcError::Unavailable)
            }
            _ if params["line"].as_str().is_some_and(|l| l.starts_with("echo")) => output("%PROCESSOR_ARCHITECTURE% %USERPROFILE%"),
            _ if params["line"].as_str().is_some_and(|l| l.starts_with("uname")) => output("Darwin arm64\n/srv/test"),
            _ if params["argv"][0] == "chmod" => {
                chmodded.store(written.load(Ordering::SeqCst), Ordering::SeqCst);
                output("")
            }
            _ if params["argv"][1] == "version" && chmodded.load(Ordering::SeqCst) => output(&wired_reader::version()),
            _ if params["argv"][1] == "version" => Ok(json!({"stdout": "", "stderr": "", "code": 126})),
            _ => output(""),
        }),
    });
    let provider = crate::sessions::Provider::new(hc.clone(), vec![folder.path().to_path_buf()]);
    assert!(provider.reader("mac").await.unwrap_err().contains("copying"));
    let mut installed = None;
    for _ in 0..100 {
        if let Ok(found) = provider.reader("mac").await {
            installed = Some(found);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(installed.is_some(), "the copy that arrived was not used");
    assert_eq!(hc.count("file.write"), 1);
}

#[tokio::test]
async fn a_remote_file_replaced_after_playback_is_not_served_from_the_cache() {
    struct Changing(std::sync::atomic::AtomicU64, AtomicUsize);
    impl Source for Changing {
        fn read<'a>(&'a self, _: &'a Asset, offset: u64, length: u64) -> BoxFuture<'a, Result<(FileInfo, Bytes), crate::media::Failure>> {
            self.1.fetch_add(1, Ordering::SeqCst);
            let version = self.0.load(Ordering::SeqCst);
            let size = crate::media::CHUNK + 10;
            let end = (offset + length).min(size);
            let data = vec![version as u8; (end.max(offset) - offset) as usize];
            Box::pin(async move { Ok((FileInfo { size, mime: "image/png".into(), modified: version }, Bytes::from(data))) })
        }
    }
    let source = Arc::new(Changing(std::sync::atomic::AtomicU64::new(1), AtomicUsize::new(0)));
    let terminal = json!({"address": "remote/t4", "created_ms": 1, "cwd": "/w", "state": "live", "status": {"app": "codex"}});
    let f = fixture(
        move |_, _| Ok(terminal.clone()),
        |_| vec![json!({"address": "remote/t4", "sessionId": "s", "conversation": {"messages": [{"text": "`/w/render.png`"}]}})],
        None,
        source.clone(),
    );
    let detail = call(&f.bridge, "/v1/terminal?address=remote/t4", None).await.json();
    let path = format!("/v1/media?id={}", detail["conversation"]["messages"][0]["media"][0]["id"].as_str().unwrap());
    let first = call(&f.bridge, &path, None).await;
    assert!(first.body.iter().all(|b| *b == 1));
    let reads = source.1.load(Ordering::SeqCst);
    assert!(call(&f.bridge, &path, None).await.body.iter().all(|b| *b == 1));
    assert_eq!(source.1.load(Ordering::SeqCst), reads, "a second view within the info lifetime uses the cache");
    // The file is rendered again and the bridge's facts about it go stale.
    source.0.store(2, Ordering::SeqCst);
    f.bridge.media.forget_infos();
    let again = call(&f.bridge, &path, None).await;
    assert_eq!(again.status, 200);
    assert!(again.body.iter().all(|b| *b == 2), "the new version is served");
}
