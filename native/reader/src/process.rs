//! Process ancestry, used to tie an agent's session file to the terminal that runs it.

use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

pub type Tree = HashMap<i64, i64>;

fn quiet(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    command
}

#[cfg(windows)]
fn windows_parents() -> Option<Tree> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
            return None;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut tree = Tree::new();
        let mut ok = Process32FirstW(snapshot, &mut entry);
        while ok != 0 {
            tree.insert(entry.th32ProcessID as i64, entry.th32ParentProcessID as i64);
            ok = Process32NextW(snapshot, &mut entry);
        }
        CloseHandle(snapshot);
        (!tree.is_empty()).then_some(tree)
    }
}

/// Parent of every running process.
pub fn parents() -> Tree {
    #[cfg(windows)]
    if let Some(tree) = windows_parents() {
        return tree;
    }
    let output = quiet(Command::new("ps").args(["-axo", "pid=,ppid="])).output();
    let Ok(output) = output else { return Tree::new() };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
        })
        .collect()
}

/// Steps from `pid` up to `root`, or `None` when `root` is not an ancestor.
pub fn distance(pid: Option<i64>, root: Option<i64>, tree: &Tree) -> Option<usize> {
    let mut seen = std::collections::HashSet::new();
    let mut current = pid?;
    loop {
        if current == 0 || seen.contains(&current) {
            return None;
        }
        if Some(current) == root {
            return Some(seen.len());
        }
        seen.insert(current);
        current = *tree.get(&current)?;
    }
}

pub fn as_pid(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        _ => None,
    }
}

/// Processes with start times and whether they are Cursor CLI agents, in the
/// format the Cursor hook records.
pub fn cursor_process_table() -> Option<HashMap<i64, Value>> {
    let mut table = HashMap::new();
    if cfg!(windows) {
        let script = r#"Get-CimInstance Win32_Process | ForEach-Object { [pscustomobject]@{pid=$_.ProcessId; parent=$_.ParentProcessId; started=$_.CreationDate.ToUniversalTime().ToString('o'); cursor=[bool](($_.Name -match '^(node|cursor-agent)(\.exe)?$') -and ($_.CommandLine -match '[\\/]cursor-agent[\\/].*index\.js|cursor-agent(\.exe)?"?\s'))} } | ConvertTo-Json -Compress"#;
        let output = quiet(Command::new("powershell").args(["-NoProfile", "-Command", script])).output().ok()?;
        let rows: Value = serde_json::from_slice(&output.stdout).ok()?;
        let rows = match rows {
            Value::Array(rows) => rows,
            other => vec![other],
        };
        for row in rows {
            if let Some(pid) = as_pid(row.get("pid")) {
                table.insert(pid, row);
            }
        }
        return Some(table);
    }
    let output = quiet(Command::new("ps").args(["-axo", "pid=,ppid=,lstart=,args="])).output().ok()?;
    let pattern = regex::Regex::new(r"/cursor-agent/.*index\.js|(?:^|/)cursor-agent(?:\s|$)").unwrap();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 8 {
            continue;
        }
        // args keep their own spacing after the seventh field.
        let command = nth_field_rest(line, 7);
        let (Ok(pid), Ok(parent)) = (parts[0].parse::<i64>(), parts[1].parse::<i64>()) else { continue };
        table.insert(
            pid,
            serde_json::json!({
                "parent": parent,
                "started": parts[2..7].join(" "),
                "cursor": pattern.is_match(command),
            }),
        );
    }
    Some(table)
}

fn nth_field_rest(line: &str, n: usize) -> &str {
    let mut rest = line.trim_start();
    for _ in 0..n {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        rest = rest[end..].trim_start();
    }
    rest
}

pub fn cursor_ancestor(pid: Option<i64>, root: Option<i64>, table: &HashMap<i64, Value>) -> bool {
    let mut seen = std::collections::HashSet::new();
    let mut current = pid;
    while let Some(p) = current {
        if p == 0 || seen.contains(&p) {
            return false;
        }
        if Some(p) == root {
            return true;
        }
        seen.insert(p);
        current = table.get(&p).and_then(|row| as_pid(row.get("parent")));
    }
    false
}

fn valid_id(stem: &str) -> bool {
    !stem.is_empty() && stem.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Conversation IDs whose Antigravity lock file is held, and the holding processes.
pub fn antigravity_locks(root: &Path) -> HashMap<String, Vec<i64>> {
    let presence = root.join("presence");
    if !presence.exists() {
        return HashMap::new();
    }
    #[cfg(windows)]
    {
        windows_locks(&presence)
    }
    #[cfg(not(windows))]
    {
        unix_locks(&presence)
    }
}

#[cfg(windows)]
fn windows_locks(presence: &Path) -> HashMap<String, Vec<i64>> {
    use std::io::Read;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_READ_ATTRIBUTES, OPEN_EXISTING};

    #[repr(C)]
    struct IoStatusBlock {
        status: usize,
        information: usize,
    }
    #[repr(C)]
    struct FilePids {
        count: u32,
        pids: [usize; 64],
    }
    #[link(name = "ntdll")]
    extern "system" {
        fn NtQueryInformationFile(file: HANDLE, iosb: *mut IoStatusBlock, info: *mut core::ffi::c_void, length: u32, class: i32) -> i32;
    }
    const FILE_PROCESS_IDS_USING_FILE_INFORMATION: i32 = 47;

    let mut locks = HashMap::new();
    let Ok(entries) = std::fs::read_dir(presence) else { return locks };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("lock") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()).map(str::to_string) else { continue };
        if !valid_id(&stem) {
            continue;
        }
        // Antigravity locks a byte range of its active conversation's lock file;
        // reading one byte skips unlocked historical files cheaply.
        match std::fs::File::open(&path).and_then(|mut f| f.read(&mut [0u8; 1])) {
            Ok(_) => continue,
            Err(e) if matches!(e.raw_os_error(), Some(5 | 32 | 33)) => {}
            Err(_) => continue,
        }
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        unsafe {
            let handle = CreateFileW(wide.as_ptr(), FILE_READ_ATTRIBUTES, 7, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut());
            if handle == INVALID_HANDLE_VALUE || handle.is_null() {
                continue;
            }
            let mut iosb = IoStatusBlock { status: 0, information: 0 };
            let mut info: FilePids = std::mem::zeroed();
            let status = NtQueryInformationFile(
                handle,
                &mut iosb,
                &mut info as *mut FilePids as *mut core::ffi::c_void,
                std::mem::size_of::<FilePids>() as u32,
                FILE_PROCESS_IDS_USING_FILE_INFORMATION,
            );
            CloseHandle(handle);
            if status == 0 && info.count > 0 {
                let count = (info.count as usize).min(64);
                locks.insert(stem, info.pids[..count].iter().map(|p| *p as i64).collect());
            }
        }
    }
    locks
}

#[cfg(not(windows))]
fn unix_locks(presence: &Path) -> HashMap<String, Vec<i64>> {
    let mut locks: HashMap<String, Vec<i64>> = HashMap::new();
    let Ok(output) = Command::new("lsof").args(["-F", "pn", "--"]).arg(presence).output() else { return locks };
    let resolved = presence.canonicalize().ok();
    let mut pid = None;
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Some(rest) = line.strip_prefix('p') {
            pid = rest.parse::<i64>().ok();
        } else if let (Some(p), Some(name)) = (pid, line.strip_prefix('n')) {
            let candidate = Path::new(name);
            if candidate.extension().and_then(|e| e.to_str()) != Some("lock") {
                continue;
            }
            let Some(stem) = candidate.file_stem().and_then(|s| s.to_str()) else { continue };
            if !valid_id(stem) {
                continue;
            }
            let parent = candidate.parent().and_then(|p| p.canonicalize().ok());
            if parent.is_some() && parent == resolved {
                locks.entry(stem.to_string()).or_default().push(p);
            }
        }
    }
    locks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distance_counts_steps_to_the_root() {
        let tree: Tree = [(11, 10), (12, 11)].into_iter().collect();
        assert_eq!(distance(Some(11), Some(10), &tree), Some(1));
        assert_eq!(distance(Some(12), Some(10), &tree), Some(2));
        assert_eq!(distance(Some(10), Some(10), &tree), Some(0));
        assert_eq!(distance(Some(99), Some(10), &tree), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_tree_knows_this_process() {
        let tree = parents();
        assert!(tree.contains_key(&(std::process::id() as i64)));
    }

    #[test]
    fn ps_rest_keeps_argument_spacing() {
        assert_eq!(nth_field_rest("  12 1 Mon Jan  1 00:00:00 2026 node  a.js", 7), "node  a.js");
    }
}
