//! State files under `.local`, written so a crash never leaves half a file.

use serde_json::Value;
use std::io::Write;
use std::path::Path;

/// Writes and flushes a temporary file, then renames it over the old one.
/// Without the flush, a crash or power loss can keep the rename but lose the
/// data, leaving a file of NUL bytes in place of the old state.
pub fn save_json_file(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let temporary = path.with_file_name(format!("{}.tmp", path.file_name().unwrap().to_string_lossy()));
    let mut file = std::fs::File::create(&temporary)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, path)
}

/// Reads state the bridge can rebuild. A damaged file is kept next to the
/// original for inspection and the bridge starts from the fallback.
pub fn load_json_state(path: &Path, fallback: Value) -> Value {
    if !path.exists() {
        return fallback;
    }
    let parsed = std::fs::read(path).map_err(|e| e.to_string()).and_then(|bytes| {
        let bytes = bytes.strip_prefix("\u{feff}".as_bytes()).unwrap_or(&bytes);
        serde_json::from_slice::<Value>(bytes).map_err(|e| e.to_string())
    });
    match parsed {
        Ok(value) => value,
        Err(error) => {
            let backup = path.with_file_name(format!("{}.corrupt-{}", path.file_name().unwrap().to_string_lossy(), crate::util::now_ms()));
            let _ = std::fs::rename(path, &backup);
            eprintln!("Ignoring unreadable state file {} ({error}); moved it to {}", path.display(), backup.display());
            fallback
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn damaged_files_are_set_aside() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("state.json");
        std::fs::write(&path, [0u8; 64]).unwrap();
        assert_eq!(load_json_state(&path, json!({"fresh": true})), json!({"fresh": true}));
        let names: Vec<String> =
            std::fs::read_dir(folder.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into()).collect();
        assert!(names.iter().any(|n| n.starts_with("state.json.corrupt-")));
        save_json_file(&path, "{\"a\":1}").unwrap();
        assert_eq!(load_json_state(&path, Value::Null), json!({"a": 1}));
    }
}
