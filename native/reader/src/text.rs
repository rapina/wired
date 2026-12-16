//! Text helpers shared by the transcript parsers. They follow the Python reader
//! they replace, including its idea of whitespace.

use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

/// Python's `str.isspace` also treats the ASCII separators U+001C..U+001F as space.
pub fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

pub fn py_strip(s: &str) -> &str {
    s.trim_matches(is_py_space)
}

pub fn py_lstrip(s: &str) -> &str {
    s.trim_start_matches(is_py_space)
}

/// The first `count` characters, like `text[:count]` in Python.
pub fn take_chars(s: &str, count: usize) -> &str {
    match s.char_indices().nth(count) {
        Some((index, _)) => &s[..index],
        None => s,
    }
}

pub fn char_len(s: &str) -> usize {
    s.chars().count()
}

/// Python truthiness for JSON values.
pub fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// `a or b` for JSON values.
pub fn or<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    if truthy(a) {
        a
    } else {
        b
    }
}

pub fn get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.as_object().and_then(|o| o.get(key))
}

pub fn get_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    get(value, key).and_then(Value::as_str)
}

pub fn is_str(value: Option<&Value>, expected: &str) -> bool {
    value.and_then(Value::as_str) == Some(expected)
}

pub fn is_one_of(value: Option<&Value>, expected: &[&str]) -> bool {
    value.and_then(Value::as_str).is_some_and(|s| expected.contains(&s))
}

pub fn clean_path(value: &str) -> String {
    value.strip_prefix(r"\\?\").unwrap_or(value).to_string()
}

pub fn basename(value: &str) -> String {
    let cleaned = clean_path(value).replace('\\', "/");
    cleaned.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string()
}

fn regex(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid pattern"))
}

static ACTION_REQUIRED: OnceLock<Regex> = OnceLock::new();
static TITLE_SPINNER: OnceLock<Regex> = OnceLock::new();
static CURSOR_QUERY: OnceLock<Regex> = OnceLock::new();
static HC_WRAPPED: OnceLock<Regex> = OnceLock::new();
static AGY_REQUEST: OnceLock<Regex> = OnceLock::new();

pub fn strip_action_required(title: &str) -> String {
    regex(&ACTION_REQUIRED, r"^\[\s*!\s*\]\s*Action Required\s*\|\s*").replace(title, "").into_owned()
}

/// Splits a Codex terminal title into its session name and project folder.
pub fn title_parts(title: &str) -> (String, String) {
    let normalized = strip_action_required(title);
    let Some(split) = normalized.rfind(" | ") else {
        return (String::new(), String::new());
    };
    let (name, project) = (&normalized[..split], &normalized[split + 3..]);
    let name = regex(&TITLE_SPINNER, r"^[\s\x{2800}-\x{28ff}✳✻✽·●○▶✓]+").replace(name, "");
    (name.into_owned(), py_strip(project).to_string())
}

/// Text and image parts of a message, joined the way the Python reader joined them.
pub fn text_blocks(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => {
            let mut chunks: Vec<&str> = Vec::new();
            for part in parts {
                match get_str(part, "type") {
                    Some("text" | "input_text" | "output_text") => chunks.push(get_str(part, "text").unwrap_or("")),
                    Some("image" | "input_image") => chunks.push("[Image]"),
                    _ => {}
                }
            }
            chunks.join("\n")
        }
        _ => String::new(),
    }
}

const HIDDEN_PREFIXES: &[&str] = &[
    "# AGENTS.md instructions",
    "<environment_context>",
    "<turn_aborted>",
    "<user_instructions>",
    "<system-reminder>",
    "<local-command",
    "<command-name>",
    "<task-notification>",
    "<reason-message",
    "[Request interrupted",
    "This session is being continued from a previous conversation",
];

pub fn visible_user(text: &str, metadata: Option<&Value>) -> bool {
    if let Some(kinds) = metadata.and_then(|m| get(m, "content_item_kinds")) {
        if truthy(Some(kinds)) {
            let user_kind = kinds.as_array().is_some_and(|items| items.iter().any(|k| k.as_str().is_some_and(|s| s.starts_with("user."))));
            if !user_kind {
                return false;
            }
        }
    }
    let trimmed = py_lstrip(text);
    !py_strip(text).is_empty() && !HIDDEN_PREFIXES.iter().any(|p| trimmed.starts_with(p))
}

fn unwrap_hc(text: &str) -> String {
    let wrapped = regex(&HC_WRAPPED, r"^\s*<hc\b[^>]*>([\s\S]*)</hc>\s*$");
    match wrapped.captures(text) {
        Some(c) => py_strip(&c[1]).to_string(),
        None => py_strip(text).to_string(),
    }
}

pub fn cursor_user_text(text: &str) -> String {
    let query = regex(&CURSOR_QUERY, r"<user_query>\s*([\s\S]*?)\s*</user_query>");
    let text = match query.captures(text) {
        Some(c) => c[1].to_string(),
        None => text.to_string(),
    };
    unwrap_hc(&text)
}

pub fn antigravity_user_text(content: Option<&Value>) -> String {
    let text = content.and_then(Value::as_str).unwrap_or("");
    let request = regex(
        &AGY_REQUEST,
        r"^\s*<USER_REQUEST>\r?\n?([\s\S]*?)\r?\n?</USER_REQUEST>(?:\s*<(?:ADDITIONAL_METADATA|USER_SETTINGS_CHANGE)>[\s\S]*)?\s*$",
    );
    let text = match request.captures(text) {
        Some(c) => c[1].to_string(),
        None => text.to_string(),
    };
    unwrap_hc(&text)
}

pub fn tool_label(name: Option<&Value>) -> &'static str {
    let name = name.and_then(Value::as_str).unwrap_or("").to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| name.contains(w));
    if has(&["exec_command", "shell", "bash", "commandexecution", "run_command"]) {
        "activity_command"
    } else if has(&["apply_patch", "filechange", "edit", "write"]) {
        "activity_edit"
    } else if has(&["search", "web", "browse"]) {
        "search"
    } else if has(&["read", "view", "get_file"]) {
        "activity_read"
    } else {
        "activity_tool"
    }
}

/// Converts a `file://` workspace URI to a local path.
pub fn uri_path(uri: &str) -> String {
    let Some(rest) = uri.strip_prefix("file://") else {
        return String::new();
    };
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    if !host.is_empty() && host != "localhost" {
        return String::new();
    }
    // Drop a query or fragment like urlparse would.
    let path = path.split(['?', '#']).next().unwrap_or("");
    let mut raw = percent_encoding::percent_decode_str(path).decode_utf8_lossy().into_owned();
    let bytes = raw.as_bytes();
    if bytes.len() >= 4 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' && bytes[3] == b'/' {
        raw.remove(0);
    }
    let bytes = raw.as_bytes();
    if cfg!(windows) && bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/' {
        raw = raw.replace('/', "\\");
    }
    clean_path(&raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn title_parts_strip_spinners_and_action_prefix() {
        assert_eq!(title_parts("⠧ Windows에서 재현 확인 | atlas-core"), ("Windows에서 재현 확인".into(), "atlas-core".into()));
        assert_eq!(title_parts("[ ! ] Action Required | Question | discussion | atlas"), ("Question | discussion".into(), "atlas".into()));
        assert_eq!(title_parts("atlas"), (String::new(), String::new()));
    }

    #[test]
    fn hidden_user_text_is_not_visible() {
        assert!(!visible_user("  <system-reminder>x", None));
        assert!(!visible_user("   ", None));
        assert!(visible_user("질문", None));
        let meta = json!({"content_item_kinds": ["system.text"]});
        assert!(!visible_user("질문", Some(&meta)));
    }

    #[test]
    fn antigravity_request_keeps_inner_tags() {
        let text = json!(
            "<USER_REQUEST>\n태그 </USER_REQUEST> 포함 질문\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nlocal time\n</ADDITIONAL_METADATA>"
        );
        assert_eq!(antigravity_user_text(Some(&text)), "태그 </USER_REQUEST> 포함 질문");
    }

    #[test]
    fn cursor_text_unwraps_query_and_hc_tag() {
        assert_eq!(cursor_user_text("x <user_query> hi </user_query>"), "hi");
        assert_eq!(cursor_user_text("<hc from=\"t1\">msg</hc>"), "msg");
    }

    #[test]
    fn uri_paths_decode_drive_letters() {
        let path = uri_path("file:///C:/work/herdr%20pocket");
        if cfg!(windows) {
            assert_eq!(path, r"C:\work\herdr pocket");
        } else {
            assert_eq!(path, "C:/work/herdr pocket");
        }
        assert_eq!(uri_path("file://server/share"), "");
        assert_eq!(uri_path("https://x"), "");
    }

    #[test]
    fn basename_handles_both_separators() {
        assert_eq!(basename(r"\\?\D:\work\demo\"), "demo");
        assert_eq!(basename("/srv/work/app"), "app");
    }
}
