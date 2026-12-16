//! Push notifications through Firebase Cloud Messaging.
//!
//! The bridge watches status transitions and queues data-only messages for
//! each registered phone. Messages carry a random session key, never the
//! address or the conversation; the app resolves the key through the bridge.

use crate::util::{get, get_str, now_ms, or, sha256_hex, status_field, uuid_v4};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

#[derive(Debug, PartialEq)]
pub struct Fault {
    pub status: u16,
    pub message: &'static str,
}

fn fault(status: u16, message: &'static str) -> Fault {
    Fault { status, message }
}

static UUID: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[a-f0-9-]{36}$").unwrap());
static DEVICE_TOKEN: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9_:.-]+$").unwrap());

fn identity(t: &Value) -> String {
    json!([get(t, "address"), get(t, "created_ms"), get(t, "sessionId")]).to_string()
}

/// Fits the FCM data budget, counting each character as JSON-escaped UTF-8.
pub fn notification_preview(value: Option<&Value>) -> String {
    let Some(text) = value.and_then(Value::as_str) else { return String::new() };
    let text = crate::util::js_trim(text);
    let mut preview = String::new();
    let mut bytes = 0;
    for character in text.chars() {
        let size = Value::from(character.to_string()).to_string().len() - 2;
        if bytes + size > 1997 {
            preview.push('…');
            return preview;
        }
        preview.push(character);
        bytes += size;
    }
    preview
}

#[derive(Clone)]
pub struct PushConfig {
    pub options: Value,
    pub account: Value,
}

fn read_json(path: &Path) -> Result<Value, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let bytes = bytes.strip_prefix("\u{feff}".as_bytes()).unwrap_or(&bytes);
    serde_json::from_slice(bytes).map_err(|e| e.to_string())
}

/// Firebase settings from `.local`, or none when push is not set up.
pub fn load_push_config(folder: &Path) -> Result<Option<PushConfig>, String> {
    let client_path =
        std::env::var_os("POCKET_FIREBASE_CLIENT_CONFIG").map(PathBuf::from).unwrap_or_else(|| folder.join("google-services.json"));
    let account_path = std::env::var_os("POCKET_FIREBASE_SERVICE_ACCOUNT")
        .map(PathBuf::from)
        .unwrap_or_else(|| folder.join("firebase-service-account.json"));
    if !client_path.exists() || !account_path.exists() {
        return Ok(None);
    }
    let client = read_json(&client_path)?;
    let account = read_json(&account_path)?;
    let app = client.get("client").and_then(Value::as_array).and_then(|clients| {
        clients
            .iter()
            .find(|c| c.pointer("/client_info/android_client_info/package_name").and_then(Value::as_str) == Some("dev.rapina.herdrpocket"))
    });
    let options = json!({
        "projectId": client.pointer("/project_info/project_id"),
        "senderId": client.pointer("/project_info/project_number"),
        "appId": app.and_then(|a| a.pointer("/client_info/mobilesdk_app_id")),
        "apiKey": app.and_then(|a| a.pointer("/api_key/0/current_key")),
    });
    let complete = options.as_object().unwrap().values().all(|v| v.as_str().is_some_and(|s| !s.is_empty()));
    if !complete
        || account.get("project_id") != options.get("projectId")
        || !crate::util::truthy(account.get("private_key"))
        || !crate::util::truthy(account.get("client_email"))
    {
        return Err("Invalid or mismatched Firebase configuration".into());
    }
    Ok(Some(PushConfig { options, account }))
}

#[derive(Debug)]
pub struct SendError {
    pub invalid_token: bool,
}

/// Delivers one event to one device.
pub trait Sender: Send + Sync {
    fn send(&self, device_token: &str, event: &Value) -> Result<(), SendError>;
}

pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

pub struct Hub {
    path: Option<PathBuf>,
    data: Mutex<Value>,
    config: Option<PushConfig>,
    sender: Option<Arc<dyn Sender>>,
    now: Clock,
}

impl Hub {
    pub fn new(folder: Option<&Path>, config: Option<PushConfig>, sender: Option<Arc<dyn Sender>>, now: Option<Clock>) -> Hub {
        let path = folder.map(|f| f.join("push-state.json"));
        let fallback = json!({"devices": {}, "routes": {}, "pending": []});
        let mut data = match &path {
            Some(path) => crate::state::load_json_state(path, fallback.clone()),
            None => fallback.clone(),
        };
        for (key, empty) in [("devices", json!({})), ("routes", json!({})), ("pending", json!([]))] {
            if data.get(key).is_none_or(|v| v.is_null()) {
                crate::util::object(&mut data).insert(key.into(), empty);
            }
        }
        Hub { path, data: Mutex::new(data), config, sender, now: now.unwrap_or_else(|| Arc::new(now_ms)) }
    }

    pub fn configured(&self) -> bool {
        self.config.is_some()
    }

    fn save(&self, data: &Value) {
        if let Some(path) = &self.path {
            if let Err(error) = crate::state::save_json_file(path, &data.to_string()) {
                eprintln!("Could not save {}: {error}", path.display());
            }
        }
    }

    fn route<'a>(&self, data: &'a mut Value, t: &Value) -> Option<&'a mut Value> {
        if !crate::util::truthy(get(t, "sessionId")) || crate::util::truthy(get(t, "unavailable")) || get_str(t, "state") != Some("live") {
            return None;
        }
        let key = identity(t);
        let routes = data["routes"].as_object_mut()?;
        if !routes.contains_key(&key) {
            routes.insert(
                key.clone(),
                json!({
                    "key": uuid_v4(),
                    "address": get(t, "address"),
                    "sessionId": get(t, "sessionId"),
                    "createdMs": get(t, "created_ms"),
                    "seenAt": (self.now)(),
                }),
            );
            let copy = data.clone();
            self.save(&copy);
        }
        data["routes"].get_mut(&key)
    }

    /// Adds the key a notification for this session will carry.
    pub fn decorate(&self, mut t: Value) -> Value {
        let mut data = self.data.lock().unwrap();
        let key = self.route(&mut data, &t).and_then(|r| r.get("key").cloned()).unwrap_or(Value::Null);
        crate::util::object(&mut t).insert("notificationKey".into(), key);
        t
    }

    pub fn options(&self) -> Value {
        match &self.config {
            Some(config) => json!({"available": true, "firebase": config.options}),
            None => json!({"available": false}),
        }
    }

    pub fn register(&self, body: &Value) -> Result<Value, Fault> {
        if self.config.is_none() {
            return Err(fault(503, "push_not_configured"));
        }
        let id = get_str(body, "id").unwrap_or("");
        let token = get_str(body, "token");
        if !UUID.is_match(id) || !token.is_some_and(|t| (40..=4096).contains(&t.len()) && DEVICE_TOKEN.is_match(t)) {
            return Err(fault(400, "invalid_push_device"));
        }
        let mut data = self.data.lock().unwrap();
        let devices = data["devices"].as_object_mut().unwrap();
        if !devices.contains_key(id) && devices.len() >= 20 {
            return Err(fault(409, "push_device_limit"));
        }
        devices.insert(id.to_string(), json!({"token": token, "seenAt": (self.now)()}));
        self.save(&data);
        Ok(json!({"enabled": true}))
    }

    pub fn remove(&self, id: Option<&str>) -> Result<Value, Fault> {
        let id = id.unwrap_or("");
        if !UUID.is_match(id) {
            return Err(fault(400, "invalid_push_device"));
        }
        let mut data = self.data.lock().unwrap();
        Self::forget_device(&mut data, id);
        self.save(&data);
        Ok(json!({"enabled": false}))
    }

    fn forget_device(data: &mut Value, id: &str) {
        data["devices"].as_object_mut().unwrap().shift_remove(id);
        data["pending"].as_array_mut().unwrap().retain(|p| get_str(p, "device") != Some(id));
    }

    pub fn resolve_key(&self, key: Option<&str>, terminals: &[Value]) -> Result<Value, Fault> {
        let key = key.unwrap_or("");
        if !UUID.is_match(key) {
            return Err(fault(400, "invalid_push_event"));
        }
        let data = self.data.lock().unwrap();
        let found = terminals.iter().find(|t| {
            data["routes"].get(identity(t)).and_then(|r| get_str(r, "key")) == Some(key)
                && get_str(t, "state") == Some("live")
                && !crate::util::truthy(get(t, "unavailable"))
                && crate::util::truthy(get(t, "sessionId"))
        });
        match found {
            Some(t) => Ok(json!({"address": get(t, "address")})),
            None => Err(fault(410, "push_session_expired")),
        }
    }

    /// Records each terminal's state and queues notifications for transitions.
    pub fn observe(&self, terminals: &[Value]) {
        let now = (self.now)();
        let mut data = self.data.lock().unwrap();
        for t in terminals {
            let state = status_field(t, "state").unwrap_or("").to_string();
            if !["working", "blocked", "idle", "done", "error", "failed"].contains(&state.as_str()) {
                // A route is still made for a live session, as `decorate` would.
                self.route(&mut data, t);
                continue;
            }
            let Some(route) = self.route(&mut data, t) else { continue };
            let response = or(get(t, "lastResponseAt"), None).cloned().unwrap_or(Value::Null);
            let prompt = or(get(t, "pushPrompt"), None).cloned().unwrap_or(Value::Null);
            let seen = get(route, "seenAt").and_then(Value::as_u64).unwrap_or(0);
            let before = if now.saturating_sub(seen) < 900000 { get(route, "observed").cloned().filter(|o| !o.is_null()) } else { None };
            let mut kind = None;
            if let Some(before) = &before {
                let before_state = get_str(before, "state").unwrap_or("");
                let before_prompt = get(before, "prompt").filter(|p| crate::util::truthy(Some(p)));
                if state == "blocked" && (before_state != "blocked" || (!prompt.is_null() && before_prompt.is_some_and(|p| *p != prompt))) {
                    kind = Some("input");
                } else if (state == "error" || state == "failed") && before_state != state {
                    kind = Some("error");
                } else if (state == "idle" || state == "done")
                    && !response.is_null()
                    && Some(&response) != get(before, "completed")
                    && (before_state == "working" || before_state == "blocked" || Some(&response) != get(before, "response"))
                {
                    kind = Some("done");
                }
            }
            let kept_prompt = if !prompt.is_null() {
                prompt.clone()
            } else if state == "blocked" {
                before.as_ref().and_then(|b| get(b, "prompt")).cloned().unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            let completed = if kind == Some("done") || before.is_none() {
                response.clone()
            } else {
                before.as_ref().and_then(|b| get(b, "completed")).cloned().unwrap_or(Value::Null)
            };
            let route_key = get(route, "key").cloned().unwrap_or(Value::Null);
            route["observed"] = json!({"state": state, "response": response, "prompt": kept_prompt, "completed": completed});
            route["seenAt"] = json!(now);
            if state == "working" || kind.is_some() {
                data["pending"].as_array_mut().unwrap().retain(|p| p.pointer("/event/key") != Some(&route_key));
            }
            if let Some(kind) = kind {
                let mut event = json!({"id": uuid_v4(), "key": route_key, "kind": kind, "at": now});
                if kind == "done" {
                    event["preview"] = json!(notification_preview(get(t, "lastResponseText")));
                }
                let devices: Vec<String> = data["devices"].as_object().unwrap().keys().cloned().collect();
                let pending = data["pending"].as_array_mut().unwrap();
                for device in devices {
                    pending.push(json!({"device": device, "event": event, "attempts": 0, "next": now}));
                }
            }
        }
        data["routes"]
            .as_object_mut()
            .unwrap()
            .retain(|_, r| now.saturating_sub(get(r, "seenAt").and_then(Value::as_u64).unwrap_or(0)) <= 7 * 86400000);
        data["devices"]
            .as_object_mut()
            .unwrap()
            .retain(|_, d| now.saturating_sub(get(d, "seenAt").and_then(Value::as_u64).unwrap_or(0)) <= 30 * 86400000);
        let devices: Map<String, Value> = data["devices"].as_object().unwrap().clone();
        let pending = data["pending"].as_array_mut().unwrap();
        pending.retain(|p| {
            get_str(p, "device").is_some_and(|d| devices.contains_key(d))
                && now.saturating_sub(p.pointer("/event/at").and_then(Value::as_u64).unwrap_or(0)) < 900000
        });
        let excess = pending.len().saturating_sub(200);
        pending.drain(..excess);
        self.save(&data);
    }

    /// Sends what is due. Failed sends back off; an unregistered token is dropped.
    pub fn flush(&self) {
        let Some(sender) = &self.sender else { return };
        let due: Vec<Value> = {
            let data = self.data.lock().unwrap();
            data["pending"].as_array().unwrap().clone()
        };
        for item in due {
            let now = (self.now)();
            let device = get_str(&item, "device").unwrap_or("").to_string();
            let token = {
                let data = self.data.lock().unwrap();
                let still_pending = data["pending"].as_array().unwrap().iter().any(|p| *p == item);
                if !still_pending || item.get("next").and_then(Value::as_u64).unwrap_or(0) > now {
                    continue;
                }
                match data["devices"].get(&device).and_then(|d| get_str(d, "token")) {
                    Some(token) => token.to_string(),
                    None => continue,
                }
            };
            let result = sender.send(&token, &item["event"]);
            let mut data = self.data.lock().unwrap();
            match result {
                Ok(()) => data["pending"].as_array_mut().unwrap().retain(|p| *p != item),
                Err(SendError { invalid_token: true }) => Self::forget_device(&mut data, &device),
                Err(_) => {
                    let now = (self.now)();
                    if let Some(p) = data["pending"].as_array_mut().unwrap().iter_mut().find(|p| **p == item) {
                        let attempts = p["attempts"].as_u64().unwrap_or(0) + 1;
                        p["attempts"] = json!(attempts);
                        p["next"] = json!(now + 300000u64.min(5000 * 2u64.pow(attempts.min(6) as u32)));
                    }
                }
            }
            self.save(&data);
        }
    }

    pub fn has_devices(&self) -> bool {
        !self.data.lock().unwrap()["devices"].as_object().unwrap().is_empty()
    }
}

/// A digest of a dialog, so a new question on a blocked terminal notifies again.
pub fn prompt_digest(interaction: &Value) -> String {
    sha256_hex(json!([interaction.get("kind"), interaction.get("question"), interaction.get("choices")]).to_string().as_bytes())
}

/// FCM HTTP v1 with a service account's OAuth token.
pub struct Fcm {
    config: PushConfig,
    key: ring::signature::RsaKeyPair,
    access: Mutex<Option<(String, std::time::Instant)>>,
    agent: ureq::Agent,
}

impl Fcm {
    pub fn new(config: PushConfig) -> Result<Fcm, String> {
        let pem = get_str(&config.account, "private_key").unwrap_or("");
        let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
        use base64::Engine;
        let der = base64::engine::general_purpose::STANDARD.decode(body.trim()).map_err(|_| "unreadable private key")?;
        let key = ring::signature::RsaKeyPair::from_pkcs8(&der).map_err(|_| "unsupported private key")?;
        let agent = ureq::AgentBuilder::new().timeout(std::time::Duration::from_secs(15)).build();
        Ok(Fcm { config, key, access: Mutex::new(None), agent })
    }

    fn token(&self) -> Result<String, SendError> {
        if let Some((token, expires)) = &*self.access.lock().unwrap() {
            if std::time::Instant::now() < *expires {
                return Ok(token.clone());
            }
        }
        use base64::Engine;
        let encode = |v: &Value| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string());
        let now = now_ms() / 1000;
        let claims = json!({
            "iss": self.config.account.get("client_email"),
            "scope": "https://www.googleapis.com/auth/firebase.messaging",
            "aud": "https://oauth2.googleapis.com/token",
            "iat": now,
            "exp": now + 3600,
        });
        let input = format!("{}.{}", encode(&json!({"alg": "RS256", "typ": "JWT"})), encode(&claims));
        let mut signature = vec![0; self.key.public().modulus_len()];
        let failed = || SendError { invalid_token: false };
        self.key
            .sign(&ring::signature::RSA_PKCS1_SHA256, &ring::rand::SystemRandom::new(), input.as_bytes(), &mut signature)
            .map_err(|_| failed())?;
        let assertion = format!("{input}.{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(signature));
        let response = self
            .agent
            .post("https://oauth2.googleapis.com/token")
            .send_form(&[("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"), ("assertion", &assertion)])
            .map_err(|_| failed())?;
        let data: Value = response.into_json().map_err(|_| failed())?;
        let token = get_str(&data, "access_token").ok_or_else(failed)?.to_string();
        let lifetime = data.get("expires_in").and_then(Value::as_f64).unwrap_or(0.0) - 120.0;
        let expires = std::time::Instant::now() + std::time::Duration::from_secs_f64(lifetime.max(0.0));
        *self.access.lock().unwrap() = Some((token.clone(), expires));
        Ok(token)
    }
}

/// The FCM message for an event: data only, high priority, 15 minutes to live.
pub fn fcm_message(device_token: &str, event: &Value) -> Value {
    let mut data = json!({
        "eventId": event.get("id"),
        "sessionKey": event.get("key"),
        "kind": event.get("kind"),
        "createdAt": event.get("at").map(|v| match v { Value::String(s) => s.clone(), other => other.to_string() }),
    });
    if get_str(event, "kind") == Some("done") && crate::util::truthy(event.get("preview")) {
        data["preview"] = json!(notification_preview(event.get("preview")));
    }
    json!({"message": {"token": device_token, "data": data, "android": {"priority": "HIGH", "ttl": "900s"}}})
}

impl Sender for Fcm {
    fn send(&self, device_token: &str, event: &Value) -> Result<(), SendError> {
        let token = self.token()?;
        let project = get_str(&self.config.options, "projectId").unwrap_or("");
        let url = format!(
            "https://fcm.googleapis.com/v1/projects/{}/messages:send",
            url::form_urlencoded::byte_serialize(project.as_bytes()).collect::<String>()
        );
        let result = self.agent.post(&url).set("Authorization", &format!("Bearer {token}")).send_json(fcm_message(device_token, event));
        match result {
            Ok(_) => Ok(()),
            Err(ureq::Error::Status(status, response)) => {
                if status == 401 {
                    *self.access.lock().unwrap() = None;
                }
                let data: Value = response.into_json().unwrap_or(Value::Null);
                let invalid = data
                    .pointer("/error/details")
                    .and_then(Value::as_array)
                    .is_some_and(|d| d.iter().any(|d| get_str(d, "errorCode") == Some("UNREGISTERED")));
                Err(SendError { invalid_token: invalid })
            }
            Err(_) => Err(SendError { invalid_token: false }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Recorder {
        sent: Mutex<Vec<Value>>,
        fail: Mutex<Option<bool>>,
    }

    impl Sender for Recorder {
        fn send(&self, _: &str, event: &Value) -> Result<(), SendError> {
            match *self.fail.lock().unwrap() {
                Some(invalid_token) => Err(SendError { invalid_token }),
                None => {
                    self.sent.lock().unwrap().push(event.clone());
                    Ok(())
                }
            }
        }
    }

    fn config() -> PushConfig {
        PushConfig { options: json!({"projectId": "example-project"}), account: json!({}) }
    }

    fn terminal(state: &str, extra: Value) -> Value {
        let mut t = json!({"address": "workstation/t1", "sessionId": "private-session", "created_ms": 12, "state": "live",
                           "status": {"state": state, "app": "codex"}, "lastResponseAt": "2026-01-01T10:00:00Z"});
        for (k, v) in extra.as_object().unwrap() {
            t[k] = v.clone();
        }
        t
    }

    struct Setup {
        hub: Hub,
        recorder: Arc<Recorder>,
        time: Arc<AtomicU64>,
        id: String,
    }

    fn setup(folder: Option<&Path>) -> Setup {
        let time = Arc::new(AtomicU64::new(1000000));
        let recorder = Arc::new(Recorder { sent: Mutex::new(vec![]), fail: Mutex::new(None) });
        let clock = time.clone();
        let hub = Hub::new(folder, Some(config()), Some(recorder.clone()), Some(Arc::new(move || clock.load(Ordering::SeqCst))));
        let id = uuid_v4();
        hub.register(&json!({"id": id, "token": "test-device-token-".repeat(4)})).unwrap();
        Setup { hub, recorder, time, id }
    }

    fn sent(s: &Setup) -> Vec<Value> {
        s.recorder.sent.lock().unwrap().clone()
    }

    #[test]
    fn baseline_is_silent_and_transitions_deduplicate() {
        let s = setup(None);
        s.hub.observe(&[terminal("working", json!({}))]);
        s.hub.flush();
        assert_eq!(sent(&s).len(), 0);
        let blocked = terminal("blocked", json!({"pushPrompt": "prompt-one"}));
        s.hub.observe(&[blocked.clone()]);
        s.hub.flush();
        s.hub.observe(&[blocked]);
        s.hub.flush();
        assert_eq!(sent(&s).len(), 1);
        assert_eq!(sent(&s)[0]["kind"], "input");
        s.hub.observe(&[terminal("blocked", json!({"pushPrompt": "prompt-two"}))]);
        s.hub.flush();
        assert_eq!(sent(&s).len(), 2);
        s.hub.observe(&[terminal("working", json!({"lastResponseAt": "2026-01-01T10:01:00Z"}))]);
        s.hub.flush();
        assert_eq!(sent(&s).len(), 2);
        s.hub.observe(&[terminal("done", json!({"lastResponseAt": "2026-01-01T10:01:00Z"}))]);
        s.hub.flush();
        assert_eq!(sent(&s).last().unwrap()["kind"], "done");
        s.hub.observe(&[terminal("done", json!({"lastResponseAt": "2026-01-01T10:01:00Z"}))]);
        s.hub.flush();
        assert_eq!(sent(&s).len(), 3);
        let all = Value::from(sent(&s)).to_string();
        for private in ["private-session", "workstation", "lastResponseAt", "prompt"] {
            assert!(!all.contains(private), "{private}");
        }
    }

    #[test]
    fn completion_keeps_its_preview_across_retries() {
        let s = setup(None);
        *s.recorder.fail.lock().unwrap() = Some(false);
        s.hub.observe(&[terminal("working", json!({}))]);
        s.hub.observe(&[terminal("done", json!({"lastResponseAt": "new", "lastResponseText": "  빌드 완료\n설치했습니다.  "}))]);
        s.hub.flush();
        s.hub.observe(&[terminal("done", json!({"lastResponseAt": "new", "lastResponseText": "different text"}))]);
        *s.recorder.fail.lock().unwrap() = None;
        s.time.fetch_add(11000, Ordering::SeqCst);
        s.hub.flush();
        assert_eq!(sent(&s).len(), 1);
        assert_eq!(sent(&s)[0]["preview"], "빌드 완료\n설치했습니다.");
    }

    #[test]
    fn preview_fits_the_budget() {
        for text in ["한글😀".repeat(2000), "\"\\\n".repeat(2000)] {
            let preview = notification_preview(Some(&json!(text)));
            assert!(Value::from(preview.clone()).to_string().len() - 2 <= 2000);
            assert!(preview.ends_with('…'));
            assert!(text.starts_with(preview.trim_end_matches('…')));
        }
        assert_eq!(notification_preview(Some(&json!("  답변\n완료  "))), "답변\n완료");
        assert_eq!(notification_preview(None), "");
        assert_eq!(notification_preview(Some(&json!(" \n "))), "");
    }

    #[test]
    fn unknown_states_are_not_errors_and_replaced_sessions_do_not_resolve() {
        let s = setup(None);
        let key = s.hub.decorate(terminal("working", json!({})))["notificationKey"].as_str().unwrap().to_string();
        s.hub.observe(&[terminal("working", json!({}))]);
        s.hub.observe(&[terminal("unknown", json!({})), terminal("error", json!({"unavailable": true}))]);
        s.hub.flush();
        assert_eq!(sent(&s).len(), 0);
        s.hub.observe(&[terminal("error", json!({}))]);
        s.hub.flush();
        assert_eq!(sent(&s)[0]["kind"], "error");
        assert_eq!(s.hub.resolve_key(Some(&key), &[terminal("working", json!({}))]).unwrap()["address"], "workstation/t1");
        let replaced = terminal("working", json!({"sessionId": "replacement"}));
        assert_eq!(s.hub.resolve_key(Some(&key), &[replaced]).unwrap_err().status, 410);
        let restarted = terminal("working", json!({"created_ms": 13}));
        assert_eq!(s.hub.resolve_key(Some(&key), &[restarted]).unwrap_err().status, 410);
    }

    #[test]
    fn restart_keeps_state_and_long_gaps_start_fresh() {
        let folder = tempfile::tempdir().unwrap();
        let first = setup(Some(folder.path()));
        first.hub.observe(&[terminal("working", json!({}))]);
        first.hub.observe(&[terminal("blocked", json!({}))]);
        first.hub.flush();
        let next = Arc::new(Recorder { sent: Mutex::new(vec![]), fail: Mutex::new(None) });
        let hub = Hub::new(Some(folder.path()), Some(config()), Some(next.clone()), Some(Arc::new(|| 1000001)));
        hub.observe(&[terminal("blocked", json!({}))]);
        hub.flush();
        assert_eq!(next.sent.lock().unwrap().len(), 0);
        let late = Hub::new(Some(folder.path()), Some(config()), Some(next.clone()), Some(Arc::new(|| 5000000)));
        late.observe(&[terminal("done", json!({"lastResponseAt": "2026-01-02T10:00:00Z"}))]);
        late.flush();
        assert_eq!(next.sent.lock().unwrap().len(), 0);
    }

    #[test]
    fn failures_back_off_superseded_events_expire_and_removal_clears_pending() {
        let s = setup(None);
        let calls = Arc::new(AtomicU64::new(0));
        struct Failing(Arc<AtomicU64>);
        impl Sender for Failing {
            fn send(&self, _: &str, _: &Value) -> Result<(), SendError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Err(SendError { invalid_token: false })
            }
        }
        let clock = s.time.clone();
        let hub =
            Hub::new(None, Some(config()), Some(Arc::new(Failing(calls.clone()))), Some(Arc::new(move || clock.load(Ordering::SeqCst))));
        let id = uuid_v4();
        hub.register(&json!({"id": id, "token": "test-device-token-".repeat(4)})).unwrap();
        hub.observe(&[terminal("working", json!({}))]);
        hub.observe(&[terminal("blocked", json!({}))]);
        hub.flush();
        hub.flush();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        s.time.fetch_add(11000, Ordering::SeqCst);
        hub.flush();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        hub.observe(&[terminal("working", json!({}))]);
        s.time.fetch_add(30000, Ordering::SeqCst);
        hub.flush();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        hub.observe(&[terminal("blocked", json!({}))]);
        hub.remove(Some(&id)).unwrap();
        hub.flush();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let _ = s.id;
    }

    #[test]
    fn unregistered_tokens_are_retired() {
        let s = setup(None);
        *s.recorder.fail.lock().unwrap() = Some(true);
        s.hub.observe(&[terminal("working", json!({}))]);
        s.hub.observe(&[terminal("blocked", json!({}))]);
        s.hub.flush();
        assert!(!s.hub.has_devices());
    }

    #[test]
    fn messages_are_data_only_with_bounded_lifetime() {
        let event = json!({"id": uuid_v4(), "key": uuid_v4(), "kind": "input", "at": 100});
        let input = fcm_message("fake-device", &event)["message"].clone();
        assert!(input.get("notification").is_none());
        assert_eq!(input["android"], json!({"priority": "HIGH", "ttl": "900s"}));
        let mut keys: Vec<&String> = input["data"].as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(keys, ["createdAt", "eventId", "kind", "sessionKey"]);
        assert_eq!(input["data"]["createdAt"], "100");
        let mut done = event.clone();
        done["kind"] = json!("done");
        done["preview"] = json!("답변😀".repeat(2000));
        let message = fcm_message("fake-device", &done)["message"].clone();
        assert!(message["data"]["preview"].as_str().unwrap().starts_with("답변😀"));
        assert!(message["data"].to_string().len() < 4096);
    }

    #[test]
    fn registration_is_validated() {
        let s = setup(None);
        assert_eq!(s.hub.register(&json!({"id": "bad", "token": "bad"})).unwrap_err().status, 400);
        let unconfigured = Hub::new(None, None, None, None);
        assert_eq!(unconfigured.register(&json!({})).unwrap_err().status, 503);
    }

    #[test]
    fn damaged_state_is_set_aside() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("push-state.json"), [0u8; 64]).unwrap();
        let s = setup(Some(folder.path()));
        let names: Vec<String> =
            std::fs::read_dir(folder.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into()).collect();
        assert_eq!(names.iter().filter(|n| n.starts_with("push-state.json.corrupt-")).count(), 1);
        let saved: Value = serde_json::from_slice(&std::fs::read(folder.path().join("push-state.json")).unwrap()).unwrap();
        assert!(saved["devices"].get(&s.id).is_some());
    }
}
