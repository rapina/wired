//! Command-line entry the bridge runs through `hc exec` on remote machines.
//!
//! `collect` reads a JSON request on stdin and prints the sessions it found.
//! `media` prints a JSON header line followed by the requested bytes.
//! `version` prints the version and protocol.

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::PathBuf;
use wired_reader::collect::{collect, home, Request};
use wired_reader::conversation::Cache;
use wired_reader::media;

fn cache_path() -> PathBuf {
    home().join(".wired").join("cache").join("reader-v1.json")
}

fn load_cache() -> Cache {
    std::fs::read(cache_path()).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

fn save_cache(cache: &mut Cache) {
    cache.prune(400, 8);
    let path = cache_path();
    let Some(folder) = path.parent() else { return };
    if std::fs::create_dir_all(folder).is_err() {
        return;
    }
    let temporary = folder.join(format!("reader-v1.{}.tmp", std::process::id()));
    if let Ok(bytes) = serde_json::to_vec(cache) {
        if std::fs::write(&temporary, bytes).is_ok() && std::fs::rename(&temporary, &path).is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
    }
}

fn read_request() -> Value {
    let mut input = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut input);
    serde_json::from_slice(&input).unwrap_or(Value::Null)
}

fn run_collect() {
    let request = Request::from_json(&read_request());
    let mut cache = load_cache();
    let result = collect(&request, &home(), &mut cache);
    save_cache(&mut cache);
    let mut out = std::io::stdout().lock();
    let _ = serde_json::to_writer(&mut out, &result);
    let _ = out.flush();
}

fn run_media() {
    let request = read_request();
    let text = |key: &str| request.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    let offset = request.get("offset").and_then(Value::as_u64).unwrap_or(0);
    let length = request.get("length").and_then(Value::as_u64).unwrap_or(media::MAX_CHUNK);
    let mut out = std::io::stdout().lock();
    let result = media::open_media(&text("root"), &text("path"), &home()).and_then(|(mut file, info)| {
        let bytes = if length == 0 { Vec::new() } else { media::read_range(&mut file, &info, offset, length)? };
        Ok((info, bytes))
    });
    match result {
        Ok((info, bytes)) => {
            let header = json!({"size": info.size, "mime": info.mime, "modified": info.modified, "length": bytes.len()});
            let _ = writeln!(out, "{header}");
            let _ = out.write_all(&bytes);
        }
        Err(error) => {
            let _ = writeln!(out, "{}", json!({"error": error.0}));
        }
    }
    let _ = out.flush();
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("collect") => run_collect(),
        Some("media") => run_media(),
        Some("version") => println!("{}", wired_reader::version()),
        _ => {
            eprintln!("usage: wired-reader collect|media|version");
            std::process::exit(2);
        }
    }
}
