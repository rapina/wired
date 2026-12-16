//! The `/v1` HTTP API the Android app calls.

use crate::hc::{HcApi, HcError};
use crate::interaction::{choice_keys, read_interaction};
use crate::media::{self, Served};
use crate::push::Hub;
use crate::sessions::{display_terminal, is_agent, with_agent, Sessions};
use crate::util::{get, get_str, iso_now, js_len, js_number, js_trim, safe_integer, sha256_hex, status_field, truthy};
use bytes::Bytes;
use http_body_util::{combinators::BoxBody, BodyExt, Full, Limited};
use hyper::{Request, Response};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

pub type Body = BoxBody<Bytes, std::io::Error>;

#[derive(Debug)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
    pub headers: Vec<(&'static str, String)>,
}

fn api(status: u16, message: &str) -> ApiError {
    ApiError { status, message: message.to_string(), headers: vec![] }
}

impl From<HcError> for ApiError {
    fn from(error: HcError) -> ApiError {
        match error {
            HcError::Timeout => api(504, "hc_timeout"),
            HcError::Unavailable => api(503, "herdr_unavailable"),
            HcError::Failed(_) | HcError::Closed => api(502, "hc_failed"),
        }
    }
}

impl From<crate::push::Fault> for ApiError {
    fn from(fault: crate::push::Fault) -> ApiError {
        api(fault.status, fault.message)
    }
}

static ADDRESS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:[a-zA-Z0-9._-]+/)?t[a-z0-9]+$").unwrap());
static REQUEST_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9-]{16,80}$").unwrap());
static CONTROL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\x00-\x08\x0b-\x1f\x7f]").unwrap());
static JSON_TYPE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^application/json(?:;|$)").unwrap());

fn validate_address(address: Option<&str>) -> Result<String, ApiError> {
    match address {
        Some(a) if ADDRESS.is_match(a) => Ok(a.to_string()),
        _ => Err(api(400, "invalid_address")),
    }
}

/// Facts a media request is checked against: the session must be the one
/// whose message named the file.
struct Known {
    created_ms: Value,
    cwd: Value,
    session_id: Value,
    unavailable: bool,
    at: Instant,
}

pub struct Bridge {
    token: String,
    hc: Arc<dyn HcApi>,
    sessions: Arc<dyn Sessions>,
    pub push: Arc<Hub>,
    pub media: Arc<media::Store>,
    machine_name: String,
    receipts_path: Option<PathBuf>,
    receipts: Mutex<Map<String, Value>>,
    snapshot: tokio::sync::Mutex<Option<(Instant, Value)>>,
    known: Mutex<HashMap<String, Known>>,
}

pub struct Options {
    pub token: String,
    pub hc: Arc<dyn HcApi>,
    pub sessions: Arc<dyn Sessions>,
    pub push: Arc<Hub>,
    pub media: Arc<media::Store>,
    pub folder: Option<PathBuf>,
    pub machine_name: String,
}

impl Bridge {
    pub fn new(options: Options) -> Result<Arc<Bridge>, String> {
        if options.token.len() < 32 {
            return Err("A token of at least 32 characters is required".into());
        }
        let receipts_path = options.folder.as_ref().map(|f| f.join("receipts.json"));
        let mut receipts = Map::new();
        if let Some(path) = &receipts_path {
            if let Value::Array(entries) = crate::state::load_json_state(path, json!([])) {
                for entry in entries {
                    if let (Some(id), Some(receipt)) = (entry.get(0).and_then(Value::as_str), entry.get(1)) {
                        receipts.insert(id.to_string(), receipt.clone());
                    }
                }
            }
        }
        for r in receipts.values_mut() {
            let started_false = r.pointer("/result/started") == Some(&Value::Bool(false));
            let sending = get_str(r, "state") == Some("sending");
            let doubtful = get_str(r, "state") == Some("sent")
                && !truthy(get(r, "interactionId"))
                && !truthy(get(r, "cursorAcknowledged"))
                && started_false;
            if sending || doubtful {
                r["state"] = json!("unknown");
                r["message"] = json!(if started_false { "delivery_uncertain" } else { "restart_unknown" });
            }
        }
        let bridge = Arc::new(Bridge {
            token: options.token,
            hc: options.hc,
            sessions: options.sessions,
            push: options.push,
            media: options.media,
            machine_name: options.machine_name,
            receipts_path,
            receipts: Mutex::new(receipts),
            snapshot: tokio::sync::Mutex::new(None),
            known: Mutex::new(HashMap::new()),
        });
        bridge.persist(&bridge.receipts.lock().unwrap());
        Ok(bridge)
    }

    fn persist(&self, receipts: &Map<String, Value>) {
        if let Some(path) = &self.receipts_path {
            let entries: Vec<Value> = receipts.iter().map(|(id, r)| json!([id, r])).collect();
            let text = serde_json::to_string_pretty(&entries).unwrap_or_default();
            if let Err(error) = crate::state::save_json_file(path, &text) {
                eprintln!("Could not save {}: {error}", path.display());
            }
        }
    }

    fn remember(&self, terminal: &Value) {
        let Some(address) = get_str(terminal, "address") else { return };
        let known = Known {
            created_ms: get(terminal, "created_ms").cloned().unwrap_or(Value::Null),
            cwd: get(terminal, "cwd").cloned().unwrap_or(Value::Null),
            session_id: get(terminal, "sessionId").cloned().unwrap_or(Value::Null),
            unavailable: truthy(get(terminal, "unavailable")),
            at: Instant::now(),
        };
        self.known.lock().unwrap().insert(address.to_string(), known);
    }

    /// Every terminal with its session, cached for 1.5 s and shared by concurrent callers.
    pub async fn snapshot(&self) -> Result<Value, ApiError> {
        let mut cached = self.snapshot.lock().await;
        if let Some((at, data)) = &*cached {
            if at.elapsed() < Duration::from_millis(1500) {
                return Ok(data.clone());
            }
        }
        let listing = self.hc.call("terminal.list", json!({})).await?;
        let terminals: Vec<Value> =
            listing.get("terminals").and_then(Value::as_array).cloned().unwrap_or_default().into_iter().map(with_agent).collect();
        let matches = self.sessions.sessions(terminals.clone(), None, None).await;
        let by_address: HashMap<&str, &Value> = matches.iter().filter_map(|m| Some((get_str(m, "address")?, m))).collect();
        let shown: Vec<Value> = terminals
            .iter()
            .map(|t| {
                let session = get_str(t, "address").and_then(|a| by_address.get(a).copied());
                self.push.decorate(display_terminal(t, session))
            })
            .collect();
        for t in &shown {
            self.remember(t);
        }
        let machines: Vec<Value> = listing
            .get("machines")
            .and_then(Value::as_array)
            .map(|list| list.iter().map(|m| json!({"name": m.get("name"), "state": m.get("state")})).collect())
            .unwrap_or_default();
        let result = json!({
            "hidden_finished": listing.get("hidden_finished").cloned().unwrap_or(json!(0)),
            "machines": machines,
            "terminals": shown,
            "localMachine": self.machine_name,
            "observedAt": iso_now(),
        });
        *cached = Some((Instant::now(), result.clone()));
        Ok(result)
    }

    async fn verify(&self, asset: &media::Asset) -> Result<bool, ApiError> {
        let fresh = |known: &HashMap<String, Known>| {
            known.get(&asset.address).filter(|k| k.at.elapsed() < Duration::from_secs(30)).map(|k| {
                !k.unavailable && k.session_id == asset.session_id && k.created_ms == asset.created_ms && k.cwd == json!(asset.root)
            })
        };
        if let Some(answer) = fresh(&self.known.lock().unwrap()) {
            return Ok(answer);
        }
        self.snapshot().await?;
        Ok(fresh(&self.known.lock().unwrap()).unwrap_or(false))
    }

    async fn terminal(&self, query: &Query) -> Result<Value, ApiError> {
        let address = validate_address(query.get("address"))?;
        let before = match query.get("before") {
            None => None,
            Some(text) => {
                let text = js_trim(text);
                let number = if text.is_empty() { Some(0.0) } else { text.parse::<f64>().ok() };
                match number {
                    Some(n) if n.fract() == 0.0 && (0.0..=9007199254740991.0).contains(&n) => Some(n as u64),
                    _ => return Err(api(400, "invalid_cursor")),
                }
            }
        };
        let terminal = self.hc.call("terminal.get", json!({"terminal": address})).await?;
        let found = self.sessions.sessions(vec![terminal.clone()], Some(address.clone()), before).await;
        let found = found.into_iter().next();
        let conversation = found
            .as_ref()
            .and_then(|m| get(m, "conversation"))
            .filter(|c| truthy(Some(c)))
            .cloned()
            .unwrap_or_else(|| json!({"messages": [], "hasMore": false, "unavailable": "session_unavailable"}));
        let session_id = found.as_ref().and_then(|m| get_str(m, "sessionId"));
        let interaction = read_interaction(self.hc.as_ref(), &terminal, session_id).await.ok().flatten();
        let shown = self.push.decorate(display_terminal(&terminal, found.as_ref()));
        self.remember(&shown);
        let found = found.unwrap_or(Value::Null);
        let cursor = get_str(&found, "agent") == Some("cursor");
        let can_send = truthy(get(&found, "sessionId"))
            && !truthy(get(&found, "parked"))
            && get_str(&terminal, "state") == Some("live")
            && is_agent(&shown)
            && if cursor {
                matches!(get_str(&found, "cursorState"), Some("idle" | "done"))
            } else {
                status_field(&terminal, "state") != Some("blocked")
            };
        Ok(json!({
            "terminal": shown,
            "conversation": self.media.decorate(conversation, &shown),
            "interaction": interaction,
            "canSend": can_send,
            "observedAt": iso_now(),
        }))
    }

    fn public_receipt(r: &Value) -> Value {
        let mut out = Map::new();
        for key in ["id", "address", "state", "message", "updatedAt"] {
            if let Some(v) = r.get(key) {
                out.insert(key.into(), v.clone());
            }
        }
        Value::Object(out)
    }

    fn sending(receipts: &Map<String, Value>, address: &str) -> bool {
        receipts.values().any(|r| get_str(r, "address") == Some(address) && get_str(r, "state") == Some("sending"))
    }

    fn answered(receipts: &Map<String, Value>, address: &str, interaction: Option<&Value>) -> bool {
        receipts
            .values()
            .any(|r| get_str(r, "address") == Some(address) && r.get("interactionId").is_some() && r.get("interactionId") == interaction)
    }

    /// Accepts a message, records a receipt and types it in the background.
    async fn message(self: &Arc<Self>, data: Value) -> Result<(u16, Value), ApiError> {
        if !data.is_object() && !data.is_array() {
            return Err(api(400, "invalid_request"));
        }
        let address = validate_address(get_str(&data, "address"))?;
        let id = get_str(&data, "id").filter(|id| REQUEST_ID.is_match(id)).ok_or_else(|| api(400, "invalid_id"))?.to_string();
        let text = get_str(&data, "text")
            .filter(|t| !js_trim(t).is_empty() && js_len(t) <= 4000 && !CONTROL.is_match(t))
            .ok_or_else(|| api(400, "invalid_text"))?
            .to_string();
        let created_ms = safe_integer(get(&data, "createdMs")).ok_or_else(|| api(400, "reopen"))?;
        let session_id = get(&data, "sessionId");
        let interaction = get(&data, "interaction").filter(|i| truthy(Some(i)));
        let mut parts = vec![json!(address), json!(text), js_number(&data["createdMs"])];
        parts.push(if truthy(session_id) { session_id.unwrap().clone() } else { Value::Null });
        if let Some(interaction) = interaction {
            parts.push(interaction.clone());
        }
        let fingerprint = sha256_hex(Value::Array(parts).to_string().as_bytes());
        {
            let receipts = self.receipts.lock().unwrap();
            if let Some(previous) = receipts.get(&id) {
                if get_str(previous, "fingerprint") != Some(fingerprint.as_str()) {
                    return Err(api(409, "id_reused"));
                }
                return Ok((200, Self::public_receipt(previous)));
            }
            if Self::sending(&receipts, &address) {
                return Err(api(409, "send_in_progress"));
            }
        }
        let terminal = self.hc.call("terminal.get", json!({"terminal": address})).await?;
        if get(&terminal, "created_ms").and_then(Value::as_i64) != Some(created_ms) || get_str(&terminal, "state") != Some("live") {
            return Err(api(409, "target_changed"));
        }
        let app = crate::util::or(get(&terminal, "status").and_then(|s| get(s, "app")), get(&terminal, "agent"));
        let raw_cursor = matches!(app.and_then(Value::as_str), Some("cursor" | "cursor-agent"));
        let mut found = Value::Null;
        if truthy(session_id) || !is_agent(&terminal) || raw_cursor {
            found = self.sessions.sessions(vec![terminal.clone()], None, None).await.into_iter().next().unwrap_or(Value::Null);
            if get(&found, "sessionId") != session_id {
                return Err(api(409, "session_changed"));
            }
        }
        let cursor = get_str(&found, "agent") == Some("cursor");
        if raw_cursor && !cursor {
            return Err(api(409, "session_changed"));
        }
        if !is_agent(&terminal) && !cursor {
            return Err(api(409, "target_changed"));
        }
        if cursor && (!truthy(session_id) || !matches!(get_str(&found, "cursorState"), Some("idle" | "done")) || interaction.is_some()) {
            return Err(api(409, "approval_required"));
        }
        let mut keys = None;
        if let Some(wanted) = interaction {
            let (Some(wanted_id), Some(choice)) = (get_str(wanted, "id"), get_str(wanted, "choiceId")) else {
                return Err(api(400, "invalid_choice"));
            };
            if !truthy(session_id) {
                return Err(api(400, "invalid_choice"));
            }
            let current = read_interaction(self.hc.as_ref(), &terminal, session_id.and_then(Value::as_str)).await?;
            let current = current.filter(|c| get_str(c, "id") == Some(wanted_id)).ok_or_else(|| api(409, "question_changed"))?;
            keys = Some(choice_keys(&current, choice).ok_or_else(|| api(400, "invalid_choice"))?);
            // A distinct request ID must not submit the same dialog twice.
            if Self::answered(&self.receipts.lock().unwrap(), &address, current.get("id")) {
                return Err(api(409, "question_answered"));
            }
            let latest = self.hc.call("terminal.get", json!({"terminal": address})).await?;
            if get(&latest, "created_ms").and_then(Value::as_i64) != Some(created_ms)
                || status_field(&latest, "state") != Some("blocked")
                || get(&latest, "status_ms") != get(&terminal, "status_ms")
            {
                return Err(api(409, "question_changed"));
            }
        } else if status_field(&terminal, "state") == Some("blocked") {
            return Err(api(409, "approval_required"));
        }
        // Check again after the lookups so concurrent retries share one receipt.
        let receipt = {
            let mut receipts = self.receipts.lock().unwrap();
            if let Some(r) = receipts.get(&id) {
                if get_str(r, "fingerprint") != Some(fingerprint.as_str()) {
                    return Err(api(409, "id_conflict"));
                }
                return Ok((200, Self::public_receipt(r)));
            }
            if Self::sending(&receipts, &address) {
                return Err(api(409, "sending_conflict"));
            }
            if let Some(wanted) = interaction {
                if Self::answered(&receipts, &address, wanted.get("id")) {
                    return Err(api(409, "question_answered"));
                }
            }
            let mut r = json!({
                "id": id, "address": address, "fingerprint": fingerprint,
                "state": "sending", "message": "delivery_sending", "updatedAt": iso_now(),
            });
            if let Some(wanted) = interaction {
                r["interactionId"] = wanted.get("id").cloned().unwrap_or(Value::Null);
            }
            receipts.insert(id.clone(), r.clone());
            // Saved before typing anything: an unclear result must never cause an automatic resend.
            self.persist(&receipts);
            r
        };
        let bridge = self.clone();
        let session_id = session_id.cloned();
        tokio::spawn(async move { bridge.deliver(id, address, text, created_ms, session_id, terminal, found, keys).await });
        Ok((202, Self::public_receipt(&receipt)))
    }

    #[allow(clippy::too_many_arguments)]
    async fn deliver(
        &self,
        id: String,
        address: String,
        text: String,
        created_ms: i64,
        session_id: Option<Value>,
        terminal: Value,
        found: Value,
        keys: Option<Vec<String>>,
    ) {
        let cursor = get_str(&found, "agent") == Some("cursor");
        let outcome: Result<(String, Value, bool), HcError> = async {
            let result = match &keys {
                Some(keys) => self.hc.call("terminal.keys", json!({"terminal": address, "keys": keys})).await?,
                None => {
                    let mut params = json!({"terminal": address, "text": text});
                    if let Some(state @ ("idle" | "working")) = status_field(&terminal, "state") {
                        params["if"] = json!(state);
                    }
                    self.hc.call("terminal.send", params).await?
                }
            };
            let mut acknowledged = false;
            let state = if cursor {
                for attempt in 0..3 {
                    let current = self.hc.call("terminal.get", json!({"terminal": address})).await?;
                    let next = self.sessions.sessions(vec![current.clone()], None, None).await.into_iter().next().unwrap_or(Value::Null);
                    if get(&current, "created_ms").and_then(Value::as_i64) != Some(created_ms)
                        || get(&next, "sessionId") != session_id.as_ref()
                    {
                        break;
                    }
                    let generation = get(&next, "cursorGeneration");
                    let prompt = get_str(&next, "cursorPrompt").map(js_trim);
                    if truthy(generation) && generation != get(&found, "cursorGeneration") && prompt == Some(js_trim(&text)) {
                        acknowledged = true;
                        break;
                    }
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                }
                if acknowledged {
                    "sent"
                } else {
                    "unknown"
                }
            } else if keys.is_none() && result.get("started") == Some(&Value::Bool(false)) {
                "unknown"
            } else {
                "sent"
            };
            Ok((state.to_string(), result, acknowledged))
        }
        .await;
        let mut receipts = self.receipts.lock().unwrap();
        let Some(r) = receipts.get_mut(&id) else { return };
        match outcome {
            Ok((state, result, acknowledged)) => {
                if acknowledged {
                    r["cursorAcknowledged"] = json!(true);
                }
                r["message"] = json!(if state == "unknown" { "delivery_uncertain" } else { "delivery_sent" });
                r["state"] = json!(state);
                r["result"] = result;
            }
            Err(_) => {
                r["state"] = json!("unknown");
                r["message"] = json!("delivery_uncertain");
            }
        }
        r["updatedAt"] = json!(iso_now());
        self.persist(&receipts);
    }

    fn authorized<B>(&self, req: &Request<B>) -> bool {
        let candidate = req.headers().get("authorization").map(|v| v.as_bytes()).unwrap_or(b"");
        let expected = format!("Bearer {}", self.token);
        let expected = expected.as_bytes();
        candidate.len() == expected.len() && candidate.iter().zip(expected).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
    }

    pub async fn handle<B>(self: Arc<Self>, req: Request<B>) -> Response<Body>
    where
        B: hyper::body::Body<Data = Bytes> + Send + 'static,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        match self.route(req).await {
            Ok(response) => response,
            Err(error) => {
                let mut response = reply(error.status, &json!({"error": error.message}));
                for (name, value) in error.headers {
                    response.headers_mut().insert(name, value.parse().unwrap());
                }
                response
            }
        }
    }

    async fn route<B>(self: &Arc<Self>, req: Request<B>) -> Result<Response<Body>, ApiError>
    where
        B: hyper::body::Body<Data = Bytes> + Send + 'static,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        if !self.authorized(&req) {
            return Err(api(401, "unauthorized"));
        }
        if req.headers().contains_key("origin") {
            return Err(api(403, "browser_forbidden"));
        }
        let query = Query::parse(req.uri().query());
        let method = req.method().as_str().to_string();
        let path = req.uri().path().to_string();
        match (method.as_str(), path.as_str()) {
            ("GET" | "HEAD", "/v1/media") => {
                let range = req.headers().get("range").map(|v| v.to_str().unwrap_or("invalid").to_string());
                self.serve_media(query.get("id").unwrap_or(""), range.as_deref(), method == "HEAD").await
            }
            ("GET", "/v1/push/options") => Ok(reply(200, &self.push.options())),
            ("POST", "/v1/push/device") => {
                let data = body(req).await?;
                Ok(reply(200, &self.push.register(&data)?))
            }
            ("POST", "/v1/push/remove") => {
                let data = body(req).await?;
                Ok(reply(200, &self.push.remove(get_str(&data, "id"))?))
            }
            ("GET", "/v1/push/resolve") => {
                let snapshot = self.snapshot().await?;
                let terminals = snapshot["terminals"].as_array().cloned().unwrap_or_default();
                Ok(reply(200, &self.push.resolve_key(query.get("key"), &terminals)?))
            }
            ("GET", "/v1/snapshot") => Ok(reply(200, &self.snapshot().await?)),
            ("GET", "/v1/terminal") => Ok(reply(200, &self.terminal(&query).await?)),
            ("GET", "/v1/receipt") => {
                let receipts = self.receipts.lock().unwrap();
                let receipt = query.get("id").and_then(|id| receipts.get(id)).ok_or_else(|| api(404, "receipt_missing"))?;
                Ok(reply(200, &Self::public_receipt(receipt)))
            }
            ("POST", "/v1/message") => {
                let data = body(req).await?;
                let (status, receipt) = self.message(data).await?;
                Ok(reply(status, &receipt))
            }
            _ => Err(api(404, "unsupported_request")),
        }
    }

    async fn serve_media(&self, id: &str, range: Option<&str>, head: bool) -> Result<Response<Body>, ApiError> {
        let asset = self.media.asset(id).ok_or_else(|| api(404, "media_expired"))?;
        if !self.verify(&asset).await? {
            return Err(api(410, "media_expired"));
        }
        let served = self.media.serve(asset, range, head).await.map_err(|(failure, content_range)| ApiError {
            status: failure.status,
            message: failure.code,
            headers: content_range.map(|v| vec![("Content-Range", v)]).unwrap_or_default(),
        })?;
        Ok(media_response(served))
    }
}

fn media_response(served: Served) -> Response<Body> {
    let body: Body = match served.body {
        Some(receiver) => ChannelBody(receiver).boxed(),
        None => Full::new(Bytes::new()).map_err(|never| match never {}).boxed(),
    };
    let mut response = Response::new(body);
    *response.status_mut() = hyper::StatusCode::from_u16(served.status).unwrap();
    for (name, value) in served.headers {
        response.headers_mut().insert(name, value.parse().unwrap());
    }
    response
}

struct ChannelBody(tokio::sync::mpsc::Receiver<Result<Bytes, std::io::Error>>);

impl hyper::body::Body for ChannelBody {
    type Data = Bytes;
    type Error = std::io::Error;
    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, std::io::Error>>> {
        self.0.poll_recv(cx).map(|item| item.map(|r| r.map(hyper::body::Frame::data)))
    }
}

pub fn reply(status: u16, data: &Value) -> Response<Body> {
    let mut response = Response::new(Full::new(Bytes::from(data.to_string())).map_err(|never| match never {}).boxed());
    *response.status_mut() = hyper::StatusCode::from_u16(status).unwrap_or(hyper::StatusCode::INTERNAL_SERVER_ERROR);
    let headers = response.headers_mut();
    headers.insert("Content-Type", "application/json; charset=utf-8".parse().unwrap());
    headers.insert("Cache-Control", "no-store".parse().unwrap());
    headers.insert("X-Content-Type-Options", "nosniff".parse().unwrap());
    response
}

async fn body<B>(req: Request<B>) -> Result<Value, ApiError>
where
    B: hyper::body::Body<Data = Bytes> + Send + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let content_type = req.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("");
    if !JSON_TYPE.is_match(content_type) {
        return Err(api(415, "json_required"));
    }
    let collected = tokio::time::timeout(Duration::from_secs(20), Limited::new(req.into_body(), 20000).collect())
        .await
        .map_err(|_| api(408, "request_timeout"))?;
    let bytes = match collected {
        Ok(collected) => collected.to_bytes(),
        Err(error) if error.downcast_ref::<http_body_util::LengthLimitError>().is_some() => return Err(api(413, "too_long")),
        Err(_) => return Err(api(400, "invalid_json")),
    };
    serde_json::from_str(&String::from_utf8_lossy(&bytes)).map_err(|_| api(400, "invalid_json"))
}

/// Query parameters; like `URLSearchParams.get`, the first value wins.
pub struct Query(Vec<(String, String)>);

impl Query {
    fn parse(query: Option<&str>) -> Query {
        Query(url::form_urlencoded::parse(query.unwrap_or("").as_bytes()).map(|(k, v)| (k.into_owned(), v.into_owned())).collect())
    }
    fn get(&self, key: &str) -> Option<&str> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
}
