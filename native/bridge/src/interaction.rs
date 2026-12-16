//! Numbered choice dialogs on an agent's screen, answered with arrow keys.

use crate::hc::{HcApi, HcError};
use crate::util::{get, get_str, js_len, sha256_hex, status_field};
use regex::Regex;
use serde_json::{json, Value};
use std::sync::LazyLock;

const SUPPORTED: [&str; 5] = ["codex", "claude", "claude-code", "antigravity", "agy"];

static OPTION_LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*([❯›>]?)\s*([0-9]{1,2})[.)]\s+(.+?)\s*$").unwrap());
static RULE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*[─━═╌-]{5,}\s*$").unwrap());
static UTILITY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:Type something\.?|Chat about this|Other\s*\(.*\)|Other\.{3}|Write-in(?:\.{3})?)$").unwrap());
static OSC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\][^\x07]*(?:\x07|\x1b\\)").unwrap());
static CSI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]").unwrap());
static FOOTER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)enter.*(?:select|confirm|submit)|press enter").unwrap());
static MULTI: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)space.*(?:select|toggle)").unwrap());
static SELECTED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*[❯›>]\s*[0-9]+[.)]\s").unwrap());
static QUESTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)would you like|do you want|run this command|allow |approve |permission|승인|허용").unwrap());
static BAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*[│┃]\s?").unwrap());

struct Choice {
    id: String,
    label: String,
    description: String,
    position: usize,
}

impl Choice {
    fn to_json(&self) -> Value {
        json!({"id": self.id, "label": self.label, "description": self.description, "position": self.position})
    }
}

/// Reads only the active numbered dialog, never choices inferred from conversation prose.
pub fn parse_interaction(terminal: &Value, session_id: Option<&str>, screen: &Value) -> Option<Value> {
    let status = get(terminal, "status")?;
    let kind = get(status, "kind");
    if get_str(terminal, "state") != Some("live")
        || get_str(status, "state") != Some("blocked")
        || kind.and_then(Value::as_str) == Some("auth")
        || !SUPPORTED.contains(&get_str(status, "app").unwrap_or(""))
        || session_id.is_none_or(str::is_empty)
        || get(screen, "complete") != Some(&Value::Bool(true))
        || get_str(screen, "how") != Some("screen")
    {
        return None;
    }
    let text = get_str(screen, "text")?;
    let text = OSC.replace_all(text, "");
    let text = CSI.replace_all(&text, "").replace('\r', "");
    let lines: Vec<&str> = text.split('\n').collect();
    let footer = lines.iter().rposition(|l| FOOTER.is_match(l))?;
    if MULTI.is_match(lines[footer]) {
        return None;
    }
    let selected_line = lines[..footer].iter().rposition(|l| SELECTED.is_match(l))?;
    let mut first = selected_line;
    while first > 0 && !RULE.is_match(lines[first - 1]) {
        first -= 1;
    }
    let first_option = (first..=selected_line).find(|&i| OPTION_LINE.is_match(lines[i]))?;
    let mut choices: Vec<Choice> = Vec::new();
    let mut selected = None;
    for line in &lines[first_option..footer] {
        if let Some(m) = OPTION_LINE.captures(line) {
            let number: usize = m[2].parse().ok()?;
            if number != choices.len() + 1 || number > 12 {
                return None;
            }
            if !m[1].is_empty() {
                if selected.is_some() {
                    return None;
                }
                selected = Some(number);
            }
            choices.push(Choice { id: number.to_string(), label: m[3].to_string(), description: String::new(), position: number });
        } else if let Some(last) = choices.last_mut() {
            if !line.trim().is_empty() && !RULE.is_match(line) {
                if !last.description.is_empty() {
                    last.description.push('\n');
                }
                last.description.push_str(line.trim());
            }
        }
    }
    let selected = selected?;
    if choices.len() < 2 {
        return None;
    }
    let start = if first == 0 { lines[..first_option].iter().rposition(|l| QUESTION.is_match(l))? } else { first };
    let question: Vec<String> = lines[start..first_option].iter().map(|l| BAR.replace(l, "").trim_end().to_string()).collect();
    let question = question.join("\n").trim().to_string();
    if question.is_empty() || js_len(&question) > 12000 || choices.iter().any(|c| js_len(&c.label) + js_len(&c.description) > 4000) {
        return None;
    }
    let all: Vec<Value> = choices.iter().map(Choice::to_json).collect();
    let id = sha256_hex(
        json!([
            get(terminal, "created_ms").cloned().unwrap_or(Value::Null),
            session_id,
            get(terminal, "status_ms").cloned().unwrap_or(Value::Null),
            kind.cloned().unwrap_or(Value::Null),
            question,
            all,
            selected,
        ])
        .to_string()
        .as_bytes(),
    );
    let visible: Vec<Value> = choices.iter().filter(|c| !UTILITY.is_match(&c.label)).map(Choice::to_json).collect();
    let kind = kind.and_then(Value::as_str).filter(|k| !k.is_empty()).unwrap_or("permission");
    Some(json!({
        "id": id,
        "kind": kind,
        "question": question,
        "selected": selected,
        "choices": visible,
        "footer": lines[footer].trim(),
    }))
}

pub async fn read_interaction(hc: &dyn HcApi, terminal: &Value, session_id: Option<&str>) -> Result<Option<Value>, HcError> {
    if status_field(terminal, "state") != Some("blocked") || session_id.is_none_or(str::is_empty) {
        return Ok(None);
    }
    let address = get_str(terminal, "address").unwrap_or("");
    let screen = hc.call("terminal.read", json!({"terminal": address, "lines": 0})).await?;
    Ok(parse_interaction(terminal, session_id, &screen))
}

/// Arrow keys from the selected choice to the wanted one, then Enter.
pub fn choice_keys(interaction: &Value, choice_id: &str) -> Option<Vec<String>> {
    let choice = interaction.get("choices")?.as_array()?.iter().find(|c| get_str(c, "id") == Some(choice_id))?;
    let distance = choice.get("position")?.as_i64()? - interaction.get("selected")?.as_i64()?;
    let key = if distance > 0 { "down" } else { "up" };
    let mut keys = vec![key.to_string(); distance.unsigned_abs() as usize];
    keys.push("enter".into());
    Some(keys)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn terminal() -> Value {
        json!({"address": "desktop/t1", "state": "live", "created_ms": 123, "status_ms": 456,
               "status": {"state": "blocked", "app": "claude-code", "kind": "question"}})
    }

    pub const SCREEN: &str = "Old conversation and debug output
─────────────────────────────────
 ☐ Deployment

│ Which environment should be used?

❯ 1. Preview (Recommended)
     Only preview users can access it.
  2. Production
     Available to all users.
  3. Keep the current environment
     Leave the configuration unchanged.
  4. Type something.
─────────────────────────────────
  5. Chat about this

Enter to select · ↑/↓ to navigate · Esc to cancel";

    fn screen(text: &str) -> Value {
        json!({"complete": true, "how": "screen", "text": text})
    }

    #[test]
    fn extracts_the_active_question_and_descriptions() {
        let prompt = parse_interaction(&terminal(), Some("session-one"), &screen(SCREEN)).unwrap();
        assert_eq!(prompt["choices"].as_array().unwrap().len(), 3);
        assert!(prompt["question"].as_str().unwrap().contains("Which environment"));
        assert!(!prompt["question"].as_str().unwrap().contains("debug output"));
        assert_eq!(prompt["choices"][1]["description"], "Available to all users.");
        assert_eq!(choice_keys(&prompt, "2").unwrap(), ["down", "enter"]);
        let mut moved = prompt.clone();
        moved["selected"] = json!(3);
        assert_eq!(choice_keys(&moved, "1").unwrap(), ["up", "up", "enter"]);
        assert_eq!(choice_keys(&prompt, "4"), None);
        assert_eq!(choice_keys(&prompt, "ctrl+c"), None);
    }

    #[test]
    fn permission_context_includes_the_command_and_partial_dialogs_are_ignored() {
        let permission = "Would you like to run the following command?\n\n  $ deploy --preview\n\n› 1. Yes, proceed (y)\n  2. No, cancel (esc)\n\nPress enter to confirm or esc to cancel";
        let mut codex = terminal();
        codex["status"] = json!({"state": "blocked", "app": "codex", "kind": "permission"});
        let prompt = parse_interaction(&codex, Some("s"), &screen(permission)).unwrap();
        assert!(prompt["question"].as_str().unwrap().contains("$ deploy --preview"));
        let partial = json!({"complete": false, "how": "screen", "text": SCREEN});
        let history = json!({"complete": true, "how": "history", "text": SCREEN});
        for value in [
            partial,
            history,
            screen(&SCREEN.replace('❯', " ")),
            screen(&SCREEN.replace("Enter to select", "Space to select · Enter to confirm")),
        ] {
            assert_eq!(parse_interaction(&terminal(), Some("s"), &value), None);
        }
        let mut auth = terminal();
        auth["status"]["kind"] = json!("auth");
        assert_eq!(parse_interaction(&auth, Some("s"), &screen(SCREEN)), None);
        assert_eq!(parse_interaction(&terminal(), None, &screen(SCREEN)), None);
    }

    #[test]
    fn antigravity_prompt_keeps_real_options_only() {
        let mut agy = terminal();
        agy["status"] = json!({"state": "blocked", "app": "antigravity", "kind": "permission"});
        let text = "Run this command?\n\n  npm test\n\n> 1. Yes, allow tool call\n  2. Yes, and always grant permission for 'npm test' in this conversation\n  3. No, deny permission\n  4. Write-in...\n\n↑/↓ navigate · 1-3 select · enter confirm · esc dismiss";
        let prompt = parse_interaction(&agy, Some("s"), &screen(text)).unwrap();
        assert_eq!(prompt["choices"].as_array().unwrap().len(), 3);
        assert!(prompt["question"].as_str().unwrap().contains("Run this command?"));
        assert_eq!(choice_keys(&prompt, "2").unwrap(), ["down", "enter"]);
        let idle = "1 artifact · /artifact to review\n─────────────────\n>\n─────────────────\n? for shortcuts";
        assert_eq!(parse_interaction(&agy, Some("s"), &screen(idle)), None);
    }
}
