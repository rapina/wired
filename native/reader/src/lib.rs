//! Reads Codex, Claude Code, Antigravity CLI and Cursor CLI sessions, and media
//! files they mention, on the machine that owns them.

pub mod collect;
pub mod conversation;
pub mod lines;
pub mod media;
pub mod process;
pub mod record;
pub mod text;

/// Changes whenever the bridge and a remote reader must be upgraded together.
pub const PROTOCOL: u32 = 1;

pub fn version() -> String {
    format!("{} protocol {}", env!("CARGO_PKG_VERSION"), PROTOCOL)
}
