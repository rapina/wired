//! Media files named in a session's messages, served in byte ranges.
//!
//! Files on this machine are read directly. Files on other machines arrive in
//! 1 MiB pieces through `wired-reader media`, because `hc exec` keeps only the
//! first 8 MiB of a program's output. Pieces are cached and fetched one ahead
//! of the player, so playback starts after the first piece and seeking
//! fetches only what the player asks for.

use crate::hc::BoxFuture;
use crate::util::{js_len, now_ms, sha256_hex};
use bytes::Bytes;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, OnceCell, Semaphore};

pub const CHUNK: u64 = 1 << 20;
const CACHE_BYTES: usize = 128 << 20;
const ASSET_LIFETIME_MS: u64 = 30 * 60 * 1000;
const INFO_LIFETIME: Duration = Duration::from_secs(30);

static EXTENSIONS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\.(png|jpe?g|gif|webp|bmp|avif|mp4|m4v|mov|webm|ogv|mp3|wav|ogg|opus|m4a|aac|flac|weba)$").unwrap());
static LINK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"!?\[[^\]\n]*\]\(\s*(<[^>\n]+>|(?:[^()\n]|\([^()\n]*\))+)\s*\)").unwrap());
static CODE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"`([^`\n]+)`").unwrap());
static BARE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(?:^|[\s<(])((?:file:[/\\]+|[a-z]:[/\\]|~[/\\])[^\s<>"'`\])]+|/[^\s<>"'`\])/][^\s<>"'`\])]*)"#).unwrap()
});
static SCHEME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^[a-z][A-Za-z0-9_+.-]*:").unwrap());
static DRIVE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^[a-z]:[\\/]").unwrap());
static SLASH_DRIVE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^/([a-z]:[\\/])").unwrap());
static TRAILING: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[.,;]+$").unwrap());

/// Removes fenced code blocks, which are examples rather than attachments.
fn strip_fences(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut p = 0;
    while p < bytes.len() {
        if p == 0 || bytes[p - 1] == b'\n' {
            if let Some(end) = fence_at(text, p) {
                out.push_str(&text[copied..p]);
                copied = end;
                p = end.max(p + 1);
                continue;
            }
        }
        p += 1;
    }
    out.push_str(&text[copied..]);
    out
}

/// The end of a fenced block opening at line start `p`, matching
/// `^ {0,3}(`{3,}|~{3,})[^\n]*\n[\s\S]*?^ {0,3}\1\s*$` with the `m` flag.
fn fence_at(text: &str, p: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = p;
    while i < bytes.len() && i - p < 3 && bytes[i] == b' ' {
        i += 1;
    }
    let fence = *bytes.get(i).filter(|b| **b == b'`' || **b == b'~')?;
    let run = bytes[i..].iter().take_while(|b| **b == fence).count();
    if run < 3 {
        return None;
    }
    let body = i + memchr_newline(&bytes[i..])? + 1;
    for length in (3..=run).rev() {
        let mut q = Some(body);
        while let Some(start) = q {
            if let Some(end) = closing_at(text, start, fence, length) {
                return Some(end);
            }
            q = memchr_newline(&bytes[start..]).map(|n| start + n + 1);
        }
    }
    None
}

fn memchr_newline(bytes: &[u8]) -> Option<usize> {
    bytes.iter().position(|b| *b == b'\n')
}

/// JavaScript's multiline `$` matches before any of these.
fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// Where `^ {0,3}<fence>{length}\s*$` ends when it matches at line start `q`.
fn closing_at(text: &str, q: usize, fence: u8, length: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = q;
    while i < bytes.len() && i - q < 3 && bytes[i] == b' ' {
        i += 1;
    }
    if bytes.len() < i + length || bytes[i..i + length].iter().any(|b| *b != fence) {
        return None;
    }
    let after = i + length;
    let rest = &text[after..];
    let run: usize = rest.chars().take_while(|c| c.is_whitespace()).map(char::len_utf8).sum();
    if after + run == text.len() {
        return Some(text.len());
    }
    let next = rest[run..].chars().next();
    if next.is_some_and(is_line_terminator) {
        return Some(after + run);
    }
    rest[..run].rfind(is_line_terminator).map(|n| after + n)
}

/// `decodeURIComponent`: malformed escapes and invalid UTF-8 are errors.
fn decode_uri(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Reference {
    pub path: String,
    pub name: String,
    pub kind: &'static str,
}

fn reference(raw: &str) -> Option<Reference> {
    let trimmed = crate::util::js_trim(raw);
    let trimmed = trimmed.strip_prefix('<').unwrap_or(trimmed);
    let trimmed = trimmed.strip_suffix('>').unwrap_or(trimmed);
    let mut path;
    if trimmed.get(..5).is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:")) {
        let uri = url::Url::parse(&trimmed.replace('\\', "/")).ok()?;
        if uri.host_str().is_some_and(|h| !h.is_empty() && h != "localhost") {
            return None;
        }
        path = decode_uri(uri.path())?;
        path = SLASH_DRIVE.replace(&path, "$1").to_string();
    } else {
        if SCHEME.is_match(trimmed) && !DRIVE.is_match(trimmed) {
            return None;
        }
        path = decode_uri(trimmed)?;
    }
    let path = SLASH_DRIVE.replace(&path, "$1").to_string();
    let extension = EXTENSIONS.captures(&path)?.get(1)?.as_str().to_ascii_lowercase();
    if js_len(&path) > 4096
        || path.chars().any(|c| (c as u32) < 0x20)
        || path.starts_with("//")
        || path.starts_with("\\\\")
        || path.starts_with("/\\")
        || path.starts_with("\\/")
    {
        return None;
    }
    let kind = match extension.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "avif" => "image",
        "mp4" | "m4v" | "mov" | "webm" | "ogv" => "video",
        _ => "audio",
    };
    let name = path.replace('\\', "/").rsplit('/').next().unwrap_or("").to_string();
    Some(Reference { path, name, kind })
}

/// Local media paths a message links to, at most 12.
pub fn media_references(text: &str) -> Vec<Reference> {
    let plain = strip_fences(text);
    let mut found: Vec<Reference> = Vec::new();
    let mut add = |raw: &str| {
        if let Some(r) = reference(raw) {
            match found.iter_mut().find(|f| f.path == r.path) {
                Some(existing) => *existing = r,
                None => found.push(r),
            }
        }
    };
    for m in LINK.captures_iter(&plain) {
        add(&m[1]);
    }
    for m in CODE.captures_iter(&plain) {
        add(&m[1]);
    }
    for m in BARE.captures_iter(&plain) {
        add(&TRAILING.replace(&m[1], ""));
    }
    found.truncate(12);
    found
}

#[derive(Debug, PartialEq)]
pub struct Range {
    pub start: u64,
    pub end: u64,
    pub status: u16,
}

pub fn byte_range(header: Option<&str>, size: u64) -> Option<Range> {
    static FORM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^bytes=([0-9]*)-([0-9]*)$").unwrap());
    let Some(header) = header.filter(|h| !h.is_empty()) else {
        return Some(Range { start: 0, end: size.wrapping_sub(1), status: 200 });
    };
    let m = FORM.captures(header)?;
    let (first, last) = (&m[1], &m[2]);
    if first.is_empty() && last.is_empty() {
        return None;
    }
    let number = |s: &str| s.parse::<u64>().ok().filter(|n| *n <= 9007199254740991);
    let start = if first.is_empty() { size.saturating_sub(number(last)?) } else { number(first)? };
    let end = if !first.is_empty() && !last.is_empty() { number(last)?.min(size.saturating_sub(1)) } else { size.saturating_sub(1) };
    if start > end || start >= size {
        return None;
    }
    Some(Range { start, end, status: 206 })
}

#[derive(Clone, Debug)]
pub struct Asset {
    pub path: String,
    pub root: String,
    pub machine: String,
    pub address: String,
    pub created_ms: Value,
    pub session_id: Value,
    at: u64,
}

impl Asset {
    fn file_key(&self) -> String {
        json!([self.machine, self.root, self.path]).to_string()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct FileInfo {
    pub size: u64,
    pub mime: String,
    pub modified: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Failure {
    pub status: u16,
    pub code: String,
}

impl Failure {
    pub fn new(status: u16, code: &str) -> Failure {
        Failure { status, code: code.to_string() }
    }
    /// A reader's error code as the bridge reports it.
    pub fn from_reader(code: &str) -> Failure {
        match code {
            "media_forbidden" => Failure::new(403, code),
            c if c.starts_with("media_") => Failure::new(422, c),
            _ => Failure::new(502, "media_failed"),
        }
    }
}

/// Reads `length` bytes at `offset` (none: only the file's facts).
pub trait Source: Send + Sync {
    fn read<'a>(&'a self, asset: &'a Asset, offset: u64, length: u64) -> BoxFuture<'a, Result<(FileInfo, Bytes), Failure>>;
}

type Piece = Result<(FileInfo, Bytes), Failure>;

#[derive(Default)]
struct Pieces {
    entries: HashMap<(String, u64), (FileInfo, Bytes, Instant)>,
    bytes: usize,
}

impl Pieces {
    fn get(&mut self, key: &(String, u64)) -> Option<(FileInfo, Bytes)> {
        let entry = self.entries.get_mut(key)?;
        entry.2 = Instant::now();
        Some((entry.0.clone(), entry.1.clone()))
    }
    fn put(&mut self, key: (String, u64), info: FileInfo, data: Bytes) {
        self.bytes += data.len();
        if let Some(old) = self.entries.insert(key, (info, data, Instant::now())) {
            self.bytes -= old.1.len();
        }
        while self.bytes > CACHE_BYTES {
            let Some(oldest) = self.entries.iter().min_by_key(|(_, v)| v.2).map(|(k, _)| k.clone()) else { break };
            if let Some(old) = self.entries.remove(&oldest) {
                self.bytes -= old.1.len();
            }
        }
    }
    /// What a cached piece of `file` says about it.
    fn info_of(&self, file: &str) -> Option<FileInfo> {
        self.entries.iter().find(|(k, _)| k.0 == file).map(|(_, v)| v.0.clone())
    }
    fn forget_file(&mut self, file: &str) {
        let keys: Vec<_> = self.entries.keys().filter(|k| k.0 == file).cloned().collect();
        for key in keys {
            if let Some(old) = self.entries.remove(&key) {
                self.bytes -= old.1.len();
            }
        }
    }
    fn expire(&mut self, age: Duration) {
        let keys: Vec<_> = self.entries.iter().filter(|(_, v)| v.2.elapsed() > age).map(|(k, _)| k.clone()).collect();
        for key in keys {
            if let Some(old) = self.entries.remove(&key) {
                self.bytes -= old.1.len();
            }
        }
    }
}

pub struct Served {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    pub body: Option<mpsc::Receiver<Result<Bytes, std::io::Error>>>,
}

pub struct Store {
    salt: String,
    assets: Mutex<(HashMap<String, Asset>, VecDeque<String>)>,
    source: Arc<dyn Source>,
    pieces: Mutex<Pieces>,
    flights: Mutex<HashMap<(String, u64), Arc<OnceCell<Piece>>>>,
    infos: Mutex<HashMap<String, (FileInfo, Instant)>>,
    remote_reads: Arc<Semaphore>,
}

impl Store {
    pub fn new(source: Arc<dyn Source>) -> Arc<Store> {
        Arc::new(Store {
            salt: crate::util::hex(&crate::util::random_bytes::<32>()),
            assets: Default::default(),
            source,
            pieces: Default::default(),
            flights: Default::default(),
            infos: Default::default(),
            remote_reads: Arc::new(Semaphore::new(6)),
        })
    }

    /// Adds media IDs to each message for files it links to.
    pub fn decorate(&self, mut conversation: Value, terminal: &Value) -> Value {
        let session_id = terminal.get("sessionId").cloned().unwrap_or(Value::Null);
        let cwd = terminal.get("cwd").and_then(Value::as_str).unwrap_or("").to_string();
        if !crate::util::truthy(Some(&session_id)) || cwd.is_empty() {
            return conversation;
        }
        let address = terminal.get("address").and_then(Value::as_str).unwrap_or("").to_string();
        let created_ms = terminal.get("created_ms").cloned().unwrap_or(Value::Null);
        let Some(messages) = conversation.get_mut("messages").and_then(Value::as_array_mut) else { return conversation };
        let mut assets = self.assets.lock().unwrap();
        for message in messages.iter_mut() {
            let text = message.get("text").and_then(Value::as_str).unwrap_or("").to_string();
            let media: Vec<Value> = media_references(&text)
                .into_iter()
                .map(|r| {
                    let id = sha256_hex(json!([self.salt, address, created_ms, session_id, cwd, r.path]).to_string().as_bytes());
                    let asset = Asset {
                        path: r.path.clone(),
                        root: cwd.clone(),
                        machine: crate::util::machine_of(&address).to_string(),
                        address: address.clone(),
                        created_ms: created_ms.clone(),
                        session_id: session_id.clone(),
                        at: now_ms(),
                    };
                    if assets.0.insert(id.clone(), asset).is_none() {
                        assets.1.push_back(id.clone());
                    }
                    while assets.0.len() > 4000 {
                        let Some(oldest) = assets.1.pop_front() else { break };
                        assets.0.remove(&oldest);
                    }
                    json!({"id": id, "name": r.name, "kind": r.kind, "path": r.path})
                })
                .collect();
            if let Some(fields) = message.as_object_mut() {
                fields.insert("media".into(), Value::Array(media));
            }
        }
        conversation
    }

    /// The asset behind an ID, while it has not expired.
    pub fn asset(&self, id: &str) -> Option<Asset> {
        let valid = id.len() == 64 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !valid {
            return None;
        }
        let mut assets = self.assets.lock().unwrap();
        let now = now_ms();
        let (map, order) = &mut *assets;
        map.retain(|_, a| now.saturating_sub(a.at) <= ASSET_LIFETIME_MS);
        order.retain(|k| map.contains_key(k));
        map.get(id).cloned()
    }

    /// Periodic cleanup of cached pieces nobody asked for in a while.
    pub fn tidy(&self) {
        self.pieces.lock().unwrap().expire(Duration::from_secs(600));
        self.infos.lock().unwrap().retain(|_, (_, at)| at.elapsed() < INFO_LIFETIME);
    }

    /// One piece, from the cache or read once however many requests want it.
    async fn piece(self: &Arc<Self>, asset: &Asset, index: u64) -> Piece {
        let remote = !asset.machine.is_empty();
        let key = (asset.file_key(), index);
        if remote {
            if let Some(found) = self.pieces.lock().unwrap().get(&key) {
                return Ok(found);
            }
        }
        let cell = self.flights.lock().unwrap().entry(key.clone()).or_default().clone();
        let result = cell
            .get_or_init(|| async {
                let _permit = if remote { Some(self.remote_reads.clone().acquire_owned().await) } else { None };
                let result = self.source.read(asset, index * CHUNK, CHUNK).await;
                if let Ok((info, data)) = &result {
                    if remote {
                        self.pieces.lock().unwrap().put(key.clone(), info.clone(), data.clone());
                    }
                    self.infos.lock().unwrap().insert(key.0.clone(), (info.clone(), Instant::now()));
                }
                result
            })
            .await
            .clone();
        self.flights.lock().unwrap().remove(&key);
        result
    }

    async fn info(self: &Arc<Self>, asset: &Asset, offset: u64) -> Result<FileInfo, Failure> {
        let file = asset.file_key();
        if let Some((info, at)) = self.infos.lock().unwrap().get(&file) {
            if at.elapsed() < INFO_LIFETIME {
                return Ok(info.clone());
            }
        }
        // Cached pieces may belong to an older version of the file, so they are
        // checked against the file's current facts and dropped if it changed.
        let cached = self.pieces.lock().unwrap().info_of(&file);
        if let Some(old) = cached {
            let (info, _) = self.source.read(asset, 0, 0).await?;
            if info.size != old.size || info.modified != old.modified {
                self.pieces.lock().unwrap().forget_file(&file);
            }
            self.infos.lock().unwrap().insert(file, (info.clone(), Instant::now()));
            return Ok(info);
        }
        match self.piece(asset, offset / CHUNK).await {
            Ok((info, _)) => return Ok(info),
            // Past the end: ask for the facts alone so the reply can say the size.
            Err(f) if f.code == "media_range" => {}
            Err(f) => return Err(f),
        }
        let (info, _) = self.source.read(asset, 0, 0).await?;
        self.infos.lock().unwrap().insert(file, (info.clone(), Instant::now()));
        Ok(info)
    }

    #[cfg(test)]
    pub fn forget_infos(&self) {
        self.infos.lock().unwrap().clear();
    }

    /// Answers a GET or HEAD for an asset already checked against its session.
    pub async fn serve(self: &Arc<Self>, asset: Asset, range: Option<&str>, head: bool) -> Result<Served, (Failure, Option<String>)> {
        static OPEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^bytes=([0-9]+)-").unwrap());
        // The piece holding the first wanted byte also tells the file's size;
        // ranges counted from the end start with the first piece.
        let hint = match range {
            None | Some("") => 0,
            Some(r) => OPEN.captures(r).and_then(|m| m[1].parse::<u64>().ok()).unwrap_or(0),
        };
        let info = self.info(&asset, hint).await.map_err(|f| (f, None))?;
        let Some(range) = byte_range(range, info.size) else {
            return Err((Failure::new(416, "media_range"), Some(format!("bytes */{}", info.size))));
        };
        let mut headers = vec![
            ("Content-Type", info.mime.clone()),
            ("Content-Length", (range.end - range.start + 1).to_string()),
            ("Accept-Ranges", "bytes".to_string()),
            ("Cache-Control", "no-store".to_string()),
            ("X-Content-Type-Options", "nosniff".to_string()),
        ];
        if range.status == 206 {
            headers.push(("Content-Range", format!("bytes {}-{}/{}", range.start, range.end, info.size)));
        }
        if head {
            return Ok(Served { status: range.status, headers, body: None });
        }
        let (sender, receiver) = mpsc::channel(1);
        let store = self.clone();
        let status = range.status;
        tokio::spawn(async move { store.stream(asset, info, range, sender).await });
        Ok(Served { status, headers, body: Some(receiver) })
    }

    async fn stream(self: Arc<Self>, asset: Asset, info: FileInfo, range: Range, sender: mpsc::Sender<Result<Bytes, std::io::Error>>) {
        let first = range.start / CHUNK;
        let last = range.end / CHUNK;
        // `hc` sends one machine's output in turn and finishes a transfer even
        // after its caller is gone, so a piece fetched ahead and not used
        // delays the next seek. One piece ahead keeps the line busy; on some
        // links two calls in flight also move more than one larger call.
        let ahead = if asset.machine.is_empty() { 1 } else { 2 };
        let mut pending: VecDeque<tokio::task::JoinHandle<Piece>> = VecDeque::new();
        let mut next = first;
        let fail = |why: &str| Err(std::io::Error::other(why.to_string()));
        for index in first..=last {
            while next <= last && next < index + ahead {
                let (store, asset) = (self.clone(), asset.clone());
                let at = next;
                pending.push_back(tokio::spawn(async move { store.piece(&asset, at).await }));
                next += 1;
            }
            let piece = match pending.pop_front() {
                Some(handle) => handle.await.unwrap_or_else(|_| Err(Failure::new(502, "media_failed"))),
                None => break,
            };
            let data = match piece {
                Ok((found, data)) if found.size == info.size && found.modified == info.modified => data,
                Ok(_) => {
                    self.pieces.lock().unwrap().forget_file(&asset.file_key());
                    self.infos.lock().unwrap().remove(&asset.file_key());
                    let _ = sender.send(fail("media_changed")).await;
                    return;
                }
                Err(failure) => {
                    let _ = sender.send(fail(&failure.code)).await;
                    return;
                }
            };
            let base = index * CHUNK;
            let from = (range.start.max(base) - base) as usize;
            let to = ((range.end + 1).min(base + data.len() as u64) - base) as usize;
            if from >= to || to > data.len() {
                let _ = sender.send(fail("media_changed")).await;
                return;
            }
            if sender.send(Ok(data.slice(from..to))).await.is_err() {
                return; // the player went away
            }
        }
    }
}

/// Reads media from this machine directly and from others through `wired-reader`.
pub struct Reader {
    pub hc: Arc<dyn crate::hc::HcApi>,
    pub sessions: Arc<crate::sessions::Provider>,
    pub home: std::path::PathBuf,
}

impl Source for Reader {
    fn read<'a>(&'a self, asset: &'a Asset, offset: u64, length: u64) -> BoxFuture<'a, Result<(FileInfo, Bytes), Failure>> {
        Box::pin(async move {
            if asset.machine.is_empty() {
                let (root, path, home) = (asset.root.clone(), asset.path.clone(), self.home.clone());
                return tokio::task::spawn_blocking(move || {
                    use wired_reader::media::{open_media, read_range};
                    let (mut file, info) = open_media(&root, &path, &home).map_err(|e| Failure::from_reader(e.0))?;
                    let data = if length == 0 {
                        Vec::new()
                    } else {
                        read_range(&mut file, &info, offset, length).map_err(|e| Failure::from_reader(e.0))?
                    };
                    Ok((FileInfo { size: info.size, mime: info.mime.to_string(), modified: info.modified }, Bytes::from(data)))
                })
                .await
                .unwrap_or_else(|_| Err(Failure::new(502, "media_failed")));
            }
            let reader = self.sessions.reader(&asset.machine).await.map_err(|_| Failure::new(502, "media_failed"))?;
            let input = json!({"root": asset.root, "path": asset.path, "offset": offset, "length": length}).to_string();
            let result = crate::hc::exec(self.hc.as_ref(), &asset.machine, &[&reader.path, "media"], Some(input.as_bytes()), 60.0)
                .await
                .map_err(|_| Failure::new(502, "media_failed"))?;
            if !result.ok() {
                return Err(Failure::new(502, "media_failed"));
            }
            parse_reply(&result.stdout, length)
        })
    }
}

/// `wired-reader media` prints a JSON line, then the bytes.
fn parse_reply(stdout: &[u8], wanted: u64) -> Result<(FileInfo, Bytes), Failure> {
    let failed = || Failure::new(502, "media_failed");
    let newline = stdout.iter().position(|b| *b == b'\n').ok_or_else(failed)?;
    let header: Value = serde_json::from_slice(&stdout[..newline]).map_err(|_| failed())?;
    if let Some(code) = header.get("error").and_then(Value::as_str) {
        return Err(Failure::from_reader(code));
    }
    let size = header.get("size").and_then(Value::as_u64).filter(|s| *s > 0).ok_or_else(failed)?;
    let mime = header.get("mime").and_then(Value::as_str).ok_or_else(failed)?.to_string();
    let valid_mime = {
        static MIME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(image|video|audio)/[a-z0-9.+-]+$").unwrap());
        MIME.is_match(&mime)
    };
    let length = header.get("length").and_then(Value::as_u64).ok_or_else(failed)?;
    let data = &stdout[newline + 1..];
    if !valid_mime || data.len() as u64 != length || length > wanted {
        return Err(failed());
    }
    let modified = header.get("modified").and_then(Value::as_u64).unwrap_or(0);
    Ok((FileInfo { size, mime, modified }, Bytes::copy_from_slice(data)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(text: &str) -> Vec<(String, &'static str)> {
        media_references(text).into_iter().map(|r| (r.path, r.kind)).collect()
    }

    #[test]
    fn finds_local_links_encoded_spaces_windows_and_relative_paths() {
        assert_eq!(paths("[preview](/C:/work/demo/a.png)")[0].0, "C:/work/demo/a.png");
        let found = paths("[image](file:///C:/work/demo/a%20b.png)\n[clip](<artifacts/my clip.mp4>)\n`C:\\work\\demo\\voice.wav`\nfile:///tmp/demo/test.webm");
        assert_eq!(
            found,
            vec![
                ("C:/work/demo/a b.png".to_string(), "image"),
                ("artifacts/my clip.mp4".to_string(), "video"),
                ("C:\\work\\demo\\voice.wav".to_string(), "audio"),
                ("/tmp/demo/test.webm".to_string(), "video"),
            ]
        );
        assert_eq!(paths("[image](artifacts/render (1).png)")[0].0, "artifacts/render (1).png");
        assert_eq!(paths("file:\\\\C:\\work\\demo\\a.png")[0].0, "C:/work/demo/a.png");
        assert_eq!(paths("saved to ~/shots/a.png.")[0].0, "~/shots/a.png");
        assert!(paths("`Esc → Settings → Licenses` and `한글.png`").iter().all(|(p, _)| p == "한글.png"));
    }

    #[test]
    fn ignores_web_urls_shares_fences_active_formats_and_duplicates() {
        for text in [
            "https://example.com/image.png",
            "[image](https://example.com/a.png)",
            "[image](file://other-machine/share/a.png)",
            "[image](//other/share/a.png)",
            "```text\nfile:///tmp/a.png\n```",
            "[script](file:///tmp/a.svg)",
            "[bad](file:///tmp/a%00.png)",
        ] {
            assert!(paths(text).is_empty(), "{text}");
        }
        assert_eq!(paths("[one](/tmp/a.png) [two](/tmp/a.png)").len(), 1);
        assert_eq!(paths("````text\n```\n/tmp/a.png\n```\n````\nafter /tmp/b.png").len(), 1);
    }

    #[test]
    fn ranges_support_seeking_and_reject_bad_input() {
        assert_eq!(byte_range(Some("bytes=2-5"), 10), Some(Range { start: 2, end: 5, status: 206 }));
        assert_eq!(byte_range(Some("bytes=-3"), 10), Some(Range { start: 7, end: 9, status: 206 }));
        assert_eq!(byte_range(Some("bytes=8-"), 10), Some(Range { start: 8, end: 9, status: 206 }));
        assert_eq!(byte_range(None, 10), Some(Range { start: 0, end: 9, status: 200 }));
        for range in ["bytes=10-", "bytes=-0", "bytes=3-1", "bytes=0-1,5-6", "bytes=-", "junk"] {
            assert_eq!(byte_range(Some(range), 10), None, "{range}");
        }
    }

    #[test]
    fn reader_replies_are_checked() {
        let mut reply = br#"{"size":10,"mime":"video/mp4","modified":5,"length":4}"#.to_vec();
        reply.extend_from_slice(b"\n2345");
        let (info, data) = parse_reply(&reply, 4).unwrap();
        assert_eq!((info.size, info.mime.as_str(), &data[..]), (10, "video/mp4", &b"2345"[..]));
        assert_eq!(parse_reply(b"{\"error\":\"media_forbidden\"}\n", 4).unwrap_err().status, 403);
        assert_eq!(parse_reply(&reply[..reply.len() - 1], 4).unwrap_err().code, "media_failed");
    }
}
