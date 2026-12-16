//! Byte ranges of local media files named in a session's messages.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// No transfer reads the whole file any more, so this only rejects absurd sizes.
pub const LIMIT: u64 = 4 << 30;
/// The most one call returns; `hc exec` keeps only the first 8 MiB of output.
pub const MAX_CHUNK: u64 = 7 << 20;

#[derive(Debug, PartialEq)]
pub struct MediaError(pub &'static str);

pub struct Info {
    pub size: u64,
    pub mime: &'static str,
    pub modified: u64,
}

pub fn media_type(head: &[u8], suffix: &str) -> Result<&'static str, MediaError> {
    let starts = |prefix: &[u8]| head.starts_with(prefix);
    let at = |range: std::ops::Range<usize>, value: &[u8]| head.get(range) == Some(value);
    if starts(b"\x89PNG\r\n\x1a\n") {
        return Ok("image/png");
    }
    if starts(b"\xff\xd8\xff") {
        return Ok("image/jpeg");
    }
    if starts(b"GIF87a") || starts(b"GIF89a") {
        return Ok("image/gif");
    }
    if at(0..4, b"RIFF") && at(8..12, b"WEBP") {
        return Ok("image/webp");
    }
    if starts(b"BM") {
        return Ok("image/bmp");
    }
    if at(0..4, b"RIFF") && at(8..12, b"WAVE") {
        return Ok("audio/wav");
    }
    if starts(b"fLaC") {
        return Ok("audio/flac");
    }
    if starts(b"OggS") {
        return Ok(if suffix == ".ogv" { "video/ogg" } else { "audio/ogg" });
    }
    if starts(b"\x1aE\xdf\xa3") {
        return Ok(if suffix == ".weba" { "audio/webm" } else { "video/webm" });
    }
    if at(4..8, b"ftyp") {
        if at(8..12, b"avif") || at(8..12, b"avis") {
            return Ok("image/avif");
        }
        return Ok(if suffix == ".m4a" { "audio/mp4" } else { "video/mp4" });
    }
    if suffix == ".mp3" && (starts(b"ID3") || (head.len() > 1 && head[0] == 255 && head[1] & 224 == 224)) {
        return Ok("audio/mpeg");
    }
    if suffix == ".aac" && head.len() > 1 && head[0] == 255 && head[1] & 246 == 240 {
        return Ok("audio/aac");
    }
    Err(MediaError("media_unsupported"))
}

/// Opening a network share can send Windows credentials to that host.
pub fn is_network_path(path: &str) -> bool {
    let text = path.replace('\\', "/");
    (text.starts_with("//") && !text.starts_with("//?/") && !text.starts_with("//./"))
        || text.starts_with("//?/UNC/")
        || text.starts_with("//./UNC/")
}

fn suffix(path: &Path) -> String {
    path.extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase())).unwrap_or_default()
}

/// Resolves a path from a message: relative to the session's folder, `~/` from
/// the home folder. Any local regular file with a supported signature is allowed.
pub fn open_media(root: &str, requested: &str, home: &Path) -> Result<(File, Info), MediaError> {
    let forbidden = MediaError("media_forbidden");
    if requested.contains('\0') || is_network_path(requested) {
        return Err(forbidden);
    }
    let mut path = PathBuf::from(requested);
    if let Some(rest) = requested.strip_prefix("~/").or_else(|| requested.strip_prefix("~\\")) {
        path = home.join(rest);
    }
    if !path.is_absolute() {
        let root = Path::new(root);
        if !root.is_absolute() {
            return Err(forbidden);
        }
        path = root.join(path);
    }
    if is_network_path(&path.to_string_lossy()) {
        return Err(forbidden);
    }
    let resolved = path.canonicalize().map_err(|_| MediaError("media_missing"))?;
    if is_network_path(&resolved.to_string_lossy()) || !resolved.is_file() {
        return Err(MediaError("media_forbidden"));
    }
    let mut file = File::open(&resolved).map_err(|_| MediaError("media_missing"))?;
    let metadata = file.metadata().map_err(|_| MediaError("media_missing"))?;
    if !metadata.is_file() {
        return Err(MediaError("media_forbidden"));
    }
    let size = metadata.len();
    if size < 1 || size > LIMIT {
        return Err(MediaError("media_too_large"));
    }
    let mut head = Vec::with_capacity(64);
    (&mut file).take(64).read_to_end(&mut head).map_err(|_| MediaError("media_missing"))?;
    let mime = media_type(&head, &suffix(&resolved))?;
    let modified = metadata.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as u64);
    Ok((file, Info { size, mime, modified }))
}

/// Reads up to `length` bytes at `offset`.
pub fn read_range(file: &mut File, info: &Info, offset: u64, length: u64) -> Result<Vec<u8>, MediaError> {
    if offset >= info.size {
        return Err(MediaError("media_range"));
    }
    let length = length.min(MAX_CHUNK).min(info.size - offset);
    let mut data = vec![0; length as usize];
    file.seek(SeekFrom::Start(offset)).map_err(|_| MediaError("media_changed"))?;
    file.read_exact(&mut data).map_err(|_| MediaError("media_changed"))?;
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn signatures_decide_the_type() {
        assert_eq!(media_type(b"\x89PNG\r\n\x1a\nxxxx", ".png"), Ok("image/png"));
        assert_eq!(media_type(b"\0\0\0\x18ftypisom", ".mp4"), Ok("video/mp4"));
        assert_eq!(media_type(b"\0\0\0\x18ftypM4A ", ".m4a"), Ok("audio/mp4"));
        assert_eq!(media_type(b"<svg", ".png"), Err(MediaError("media_unsupported")));
    }

    #[test]
    fn network_paths_are_rejected() {
        assert!(is_network_path(r"\\server\share\a.png"));
        assert!(is_network_path(r"\\?\UNC\server\share\a.png"));
        assert!(!is_network_path(r"\\?\C:\a.png"));
        assert!(!is_network_path("/tmp/a.png"));
    }

    #[test]
    fn relative_paths_resolve_from_the_session_folder() {
        let folder = tempfile::tempdir().unwrap();
        let mut file = File::create(folder.path().join("clip.mp4")).unwrap();
        file.write_all(b"\0\0\0\x18ftypisom0123456789").unwrap();
        drop(file);
        let root = folder.path().to_string_lossy().to_string();
        let (mut opened, info) = open_media(&root, "clip.mp4", folder.path()).unwrap();
        assert_eq!((info.size, info.mime), (22, "video/mp4"));
        assert_eq!(read_range(&mut opened, &info, 20, 100).unwrap(), b"89");
        assert_eq!(open_media("relative", "clip.mp4", folder.path()).err(), Some(MediaError("media_forbidden")));
        assert_eq!(open_media(&root, "missing.mp4", folder.path()).err(), Some(MediaError("media_missing")));
    }

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\0\0\0\0\0";

    // Ported from tests/test_media_reader.py.
    #[test]
    fn paths_outside_the_workspace_are_allowed() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("workspace");
        let scratch = parent.path().join("claude-501/-Users-me-projects-game/11111111-1111-1111-1111-111111111111/scratchpad");
        let hidden = parent.path().join(".cache");
        for folder in [&root, &scratch, &hidden] {
            std::fs::create_dir_all(folder).unwrap();
        }
        let root = root.to_string_lossy().to_string();
        for image in [scratch.join("cycle.png"), parent.path().join("secret.png"), hidden.join("shot.png")] {
            std::fs::write(&image, PNG).unwrap();
            assert_eq!(open_media(&root, &image.to_string_lossy(), parent.path()).unwrap().1.mime, "image/png");
        }
        assert_eq!(open_media(&root, "../secret.png", parent.path()).unwrap().1.size, PNG.len() as u64);
        assert_eq!(open_media(&root, "~/secret.png", parent.path()).unwrap().1.mime, "image/png");
    }

    #[test]
    fn folders_nul_paths_network_shares_and_large_files_are_rejected() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().to_string_lossy().to_string();
        assert!(open_media(&root, &root, folder.path()).is_err());
        assert!(open_media(&root, "a\0.png", folder.path()).is_err());
        for path in [r"\\server\share\a.png", "//server/share/a.png", r"\\?\UNC\server\share\a.png"] {
            assert_eq!(open_media(&root, path, folder.path()).err(), Some(MediaError("media_forbidden")), "{path}");
        }
        std::fs::write(folder.path().join("render.png"), b"<html><script>not an image</script></html>").unwrap();
        assert_eq!(open_media(&root, "render.png", folder.path()).err(), Some(MediaError("media_unsupported")));
        let large = File::create(folder.path().join("large.mp4")).unwrap();
        large.set_len(LIMIT + 1).unwrap();
        drop(large);
        assert_eq!(open_media(&root, "large.mp4", folder.path()).err(), Some(MediaError("media_too_large")));
        assert_eq!(media_type(b"RIFF\0\0\0\0WAVE", ".wav"), Ok("audio/wav"));
    }
}
