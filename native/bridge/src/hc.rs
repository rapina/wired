//! Herdr's JSON-RPC API over `hc connect`.
//!
//! One connection answers its requests in order, so a slow `machine.exec`
//! would hold up everything behind it. The pool gives each request its own
//! connection and keeps finished connections for reuse.

use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Semaphore;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, PartialEq)]
pub enum HcError {
    /// No answer in time.
    Timeout,
    /// Herdr's core cannot be reached, for example a core started over SSH
    /// before anyone signed in on the Windows desktop.
    Unavailable,
    /// Herdr answered with an error of this kind (`not_found`, ...).
    Failed(String),
    /// `hc` could not be started or its connection ended.
    Closed,
}

/// The calls the bridge makes. Tests replace it with a fake.
pub trait HcApi: Send + Sync {
    fn call<'a>(&'a self, method: &'a str, params: Value) -> BoxFuture<'a, Result<Value, HcError>>;
}

struct Connection {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    stderr: Arc<Mutex<Vec<u8>>>,
    next_id: u64,
}

impl Connection {
    async fn open(binary: &str) -> Result<Connection, HcError> {
        let mut command = Command::new(binary);
        command
            .arg("connect")
            .env_remove("HC_TERMINAL_ID")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let mut child = command.spawn().map_err(|_| HcError::Closed)?;
        let stdin = child.stdin.take().ok_or(HcError::Closed)?;
        let stdout = BufReader::new(child.stdout.take().ok_or(HcError::Closed)?);
        let stderr = Arc::new(Mutex::new(Vec::new()));
        if let Some(mut pipe) = child.stderr.take() {
            let kept = stderr.clone();
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                while let Ok(n) = pipe.read(&mut buffer).await {
                    if n == 0 {
                        break;
                    }
                    let mut kept = kept.lock().unwrap();
                    kept.extend_from_slice(&buffer[..n]);
                    let excess = kept.len().saturating_sub(8192);
                    kept.drain(..excess);
                }
            });
        }
        let mut connection = Connection { child, stdin, stdout, stderr, next_id: 0 };
        connection.request("hello", json!({})).await?;
        Ok(connection)
    }

    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, HcError> {
        self.next_id += 1;
        let id = self.next_id;
        let mut line =
            serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).map_err(|_| HcError::Closed)?;
        line.push(b'\n');
        if self.stdin.write_all(&line).await.is_err() || self.stdin.flush().await.is_err() {
            return Err(self.closed().await);
        }
        let mut text = String::new();
        loop {
            text.clear();
            match self.stdout.read_line(&mut text).await {
                Ok(0) | Err(_) => return Err(self.closed().await),
                Ok(_) => {}
            }
            let Ok(message) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else { continue };
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                continue; // a notification
            }
            if let Some(error) = message.get("error") {
                let kind = error.pointer("/data/kind").and_then(Value::as_str).unwrap_or("error");
                return Err(if kind == "unavailable" { HcError::Unavailable } else { HcError::Failed(kind.to_string()) });
            }
            return Ok(message.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    /// Why the connection ended: `hc` prints a JSON error on its way out.
    async fn closed(&mut self) -> HcError {
        let _ = tokio::time::timeout(Duration::from_millis(500), self.child.wait()).await;
        let stderr = String::from_utf8_lossy(&self.stderr.lock().unwrap()).to_string();
        for line in stderr.lines() {
            if let Ok(value) = serde_json::from_str::<Value>(line.trim()) {
                if value.pointer("/error/kind").and_then(Value::as_str) == Some("unavailable") {
                    return HcError::Unavailable;
                }
            }
        }
        HcError::Closed
    }
}

pub struct Pool {
    binary: String,
    idle: Mutex<Vec<Connection>>,
    permits: Semaphore,
}

/// How long a call may take before the bridge gives up on it.
fn deadline(method: &str, params: &Value) -> Duration {
    match method {
        "machine.exec" => {
            let seconds = params.get("timeout").and_then(Value::as_f64).unwrap_or(60.0);
            Duration::from_secs_f64(seconds + 10.0)
        }
        "file.write" => Duration::from_secs(120),
        // Text goes in after a few seconds of quiet, then hc waits to see the program start.
        "terminal.send" | "terminal.keys" => Duration::from_secs(60),
        _ => Duration::from_secs(18),
    }
}

impl Pool {
    pub fn new(binary: String, connections: usize) -> Pool {
        Pool { binary, idle: Mutex::new(Vec::new()), permits: Semaphore::new(connections) }
    }

    async fn attempt(&self, method: &str, params: Value) -> Result<Value, HcError> {
        let reused = loop {
            let candidate = self.idle.lock().unwrap().pop();
            match candidate {
                Some(mut connection) => {
                    if connection.alive() {
                        break Some(connection);
                    }
                }
                None => break None,
            }
        };
        let fresh = reused.is_none();
        let mut connection = match reused {
            Some(connection) => connection,
            None => tokio::time::timeout(Duration::from_secs(15), Connection::open(&self.binary)).await.map_err(|_| HcError::Timeout)??,
        };
        let limit = deadline(method, &params);
        match tokio::time::timeout(limit, connection.request(method, params)).await {
            Ok(Ok(value)) => {
                self.idle.lock().unwrap().push(connection);
                Ok(value)
            }
            Ok(Err(error @ (HcError::Failed(_) | HcError::Unavailable))) if connection.alive() => {
                self.idle.lock().unwrap().push(connection);
                Err(error)
            }
            // A reused connection may have died with an old core; say so to the caller.
            Ok(Err(HcError::Closed)) if !fresh => Err(HcError::Closed),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(HcError::Timeout),
        }
    }
}

impl HcApi for Pool {
    fn call<'a>(&'a self, method: &'a str, params: Value) -> BoxFuture<'a, Result<Value, HcError>> {
        Box::pin(async move {
            let _permit = self.permits.acquire().await.map_err(|_| HcError::Closed)?;
            let result = self.attempt(method, params.clone()).await;
            // Typing is never repeated: whether the first attempt arrived is unknown.
            let repeatable = !matches!(method, "terminal.send" | "terminal.keys");
            match result {
                Err(HcError::Closed) if repeatable => self.attempt(method, params).await,
                other => other,
            }
        })
    }
}

/// Runs a program on a machine (`""` for this one) and returns its stdout.
pub async fn exec(hc: &dyn HcApi, machine: &str, argv: &[&str], input: Option<&[u8]>, timeout: f64) -> Result<Exec, HcError> {
    use base64::Engine;
    let engine = base64::engine::general_purpose::STANDARD;
    let mut params = json!({"argv": argv, "timeout": timeout});
    if !machine.is_empty() {
        params["on"] = json!(machine);
    }
    if let Some(input) = input {
        params["input"] = json!(engine.encode(input));
    }
    let result = hc.call("machine.exec", params).await?;
    let decode = |key: &str| result.get(key).and_then(Value::as_str).and_then(|s| engine.decode(s).ok()).unwrap_or_default();
    Ok(Exec {
        stdout: decode("stdout"),
        stderr: decode("stderr"),
        code: result.get("code").and_then(Value::as_i64),
        truncated: result.get("truncated").and_then(Value::as_bool).unwrap_or(false),
        timed_out: result.get("timed_out").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// A shell line instead of a program, for probing a machine.
pub async fn exec_line(hc: &dyn HcApi, machine: &str, line: &str) -> Result<Exec, HcError> {
    let mut params = json!({"line": line, "timeout": 20});
    if !machine.is_empty() {
        params["on"] = json!(machine);
    }
    let result = hc.call("machine.exec", params).await?;
    use base64::Engine;
    let engine = base64::engine::general_purpose::STANDARD;
    let decode = |key: &str| result.get(key).and_then(Value::as_str).and_then(|s| engine.decode(s).ok()).unwrap_or_default();
    Ok(Exec {
        stdout: decode("stdout"),
        stderr: decode("stderr"),
        code: result.get("code").and_then(Value::as_i64),
        truncated: false,
        timed_out: result.get("timed_out").and_then(Value::as_bool).unwrap_or(false),
    })
}

pub struct Exec {
    pub stdout: Vec<u8>,
    #[allow(dead_code)]
    pub stderr: Vec<u8>,
    pub code: Option<i64>,
    pub truncated: bool,
    pub timed_out: bool,
}

impl Exec {
    pub fn ok(&self) -> bool {
        self.code == Some(0) && !self.truncated && !self.timed_out
    }
}
