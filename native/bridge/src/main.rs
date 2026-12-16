//! Wired bridge: serves Herdr terminals and agent sessions to the Android app.
//!
//! Usage: wired-bridge [check-push | send-push] [--config <folder>] [--port <port>]
//! The folder defaults to `.local` in the current directory and holds
//! `config.json` (token and port), receipts, push state and reader binaries
//! for other machines under `readers/<os>-<arch>/`.
//!
//! `check-push` checks that the Firebase files belong to this app.
//! `send-push` sends one event read from stdin as `{"token": ..., "event": ...}`
//! and prints the preview the phone should show.

mod hc;
mod interaction;
mod media;
mod push;
mod server;
mod sessions;
mod state;
#[cfg(test)]
mod tests;
mod util;

use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{json, Value};
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

fn load_config(folder: &Path) -> Result<(String, u16), String> {
    std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    let path = folder.join("config.json");
    if !path.exists() {
        let config = json!({"token": util::hex(&util::random_bytes::<32>()), "port": 47831});
        state::save_json_file(&path, &serde_json::to_string_pretty(&config).unwrap()).map_err(|e| e.to_string())?;
    }
    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
    let bytes = bytes.strip_prefix("\u{feff}".as_bytes()).unwrap_or(&bytes);
    let config: Value = serde_json::from_slice(bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    let token = config.get("token").and_then(Value::as_str).unwrap_or("").to_string();
    let port = config.get("port").and_then(Value::as_u64).unwrap_or(47831) as u16;
    Ok((token, port))
}

/// The name Node's `os.hostname()` gave the bridge machine.
fn machine_name() -> String {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW};
        let mut size = 0u32;
        unsafe { GetComputerNameExW(ComputerNameDnsHostname, std::ptr::null_mut(), &mut size) };
        let mut buffer = vec![0u16; size as usize + 1];
        let mut length = buffer.len() as u32;
        if unsafe { GetComputerNameExW(ComputerNameDnsHostname, buffer.as_mut_ptr(), &mut length) } != 0 {
            return String::from_utf16_lossy(&buffer[..length as usize]);
        }
    }
    std::env::var("HOSTNAME").or_else(|_| std::env::var("COMPUTERNAME")).unwrap_or_else(|_| "localhost".into())
}

struct Args {
    command: Option<String>,
    folder: PathBuf,
    port: Option<u16>,
}

fn args() -> Result<Args, String> {
    let mut parsed = Args { command: None, folder: PathBuf::from(".local"), port: None };
    let mut list = std::env::args().skip(1);
    while let Some(arg) = list.next() {
        match arg.as_str() {
            "--config" => parsed.folder = PathBuf::from(list.next().ok_or("--config needs a folder")?),
            "--port" => parsed.port = Some(list.next().and_then(|p| p.parse().ok()).ok_or("--port needs a number")?),
            "--version" => {
                println!("wired-bridge {}", wired_reader::version());
                std::process::exit(0);
            }
            "check-push" | "send-push" if parsed.command.is_none() => parsed.command = Some(arg),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(parsed)
}

/// Reads blocked dialogs so a new question notifies again, then sends what is due.
async fn push_loop(bridge: Arc<server::Bridge>, hc: Arc<dyn hc::HcApi>) {
    loop {
        if bridge.push.configured() && bridge.push.has_devices() {
            // A lost connection is not an agent failure; the next poll retries.
            if let Ok(snapshot) = bridge.snapshot().await {
                let mut projected = Vec::new();
                for t in snapshot["terminals"].as_array().cloned().unwrap_or_default() {
                    let mut t = t;
                    let blocked = util::status_field(&t, "state") == Some("blocked");
                    let session = util::get_str(&t, "sessionId").map(str::to_string);
                    if blocked && session.is_some() {
                        if let Ok(Some(question)) = interaction::read_interaction(hc.as_ref(), &t, session.as_deref()).await {
                            t["pushPrompt"] = json!(push::prompt_digest(&question));
                        }
                    }
                    projected.push(t);
                }
                let hub = bridge.push.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    hub.observe(&projected);
                    hub.flush();
                })
                .await;
            }
        }
        tokio::time::sleep(Duration::from_secs(8)).await;
    }
}

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("wired-bridge: {error}");
        std::process::exit(1);
    }
}

fn check_push(folder: &Path) -> Result<(), String> {
    if push::load_push_config(folder)?.is_none() {
        return Err("add google-services.json and firebase-service-account.json to the config folder first".into());
    }
    println!("Firebase configuration matches the Android package and sender project. Network credentials have not been tested.");
    Ok(())
}

fn send_push(folder: &Path) -> Result<(), String> {
    use push::Sender;
    let config = push::load_push_config(folder)?.ok_or("Firebase is not configured")?;
    let request: Value = serde_json::from_reader(std::io::stdin()).map_err(|e| e.to_string())?;
    let token = request.get("token").and_then(Value::as_str).ok_or("token is required")?;
    let event = request.get("event").ok_or("event is required")?;
    push::Fcm::new(config)?.send(token, event).map_err(|e| format!("FCM refused the message (invalid token: {})", e.invalid_token))?;
    println!("{}", json!({"preview": push::fcm_message(token, event)["message"]["data"]["preview"]}));
    Ok(())
}

async fn run() -> Result<(), String> {
    let args = args()?;
    let folder = std::path::absolute(&args.folder).map_err(|e| e.to_string())?;
    match args.command.as_deref() {
        Some("check-push") => return check_push(&folder),
        Some("send-push") => return tokio::task::block_in_place(|| send_push(&folder)),
        _ => {}
    }
    let (token, configured_port) = load_config(&folder)?;
    let port = args.port.unwrap_or(configured_port);
    let push_config = push::load_push_config(&folder)?;
    let sender: Option<Arc<dyn push::Sender>> = match &push_config {
        Some(config) => Some(Arc::new(push::Fcm::new(config.clone())?)),
        None => None,
    };
    let hc_binary = std::env::var("HC_PATH").unwrap_or_else(|_| "hc".into());
    let hc: Arc<dyn hc::HcApi> = Arc::new(hc::Pool::new(hc_binary, 16));
    let provider = Arc::new(sessions::Provider::new(hc.clone(), sessions::reader_folders(&folder)));
    let source = Arc::new(media::Reader { hc: hc.clone(), sessions: provider.clone(), home: wired_reader::collect::home() });
    let bridge = server::Bridge::new(server::Options {
        token,
        hc: hc.clone(),
        sessions: provider,
        push: Arc::new(push::Hub::new(Some(&folder), push_config, sender, None)),
        media: media::Store::new(source),
        folder: Some(folder.clone()),
        machine_name: machine_name(),
    })?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.map_err(|e| format!("127.0.0.1:{port}: {e}"))?;
    println!("Wired bridge listening on 127.0.0.1:{port}");
    tokio::spawn(push_loop(bridge.clone(), hc.clone()));
    let tidy = bridge.media.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            tidy.tidy();
        }
    });
    loop {
        let Ok((stream, _)) = listener.accept().await else { continue };
        let bridge = bridge.clone();
        tokio::spawn(async move {
            let service = service_fn(move |req| {
                let bridge = bridge.clone();
                async move { Ok::<_, Infallible>(bridge.handle(req).await) }
            });
            let _ = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(20))
                .serve_connection(TokioIo::new(stream), service)
                .await;
        });
    }
}
