//! A session as text another pi can read: who said what, without the output
//! of the tools. A session file is hundreds of times bigger, on lines too long
//! for pi's `read` tool. Read-only, and it blocks on the filesystem.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Result};
use std::path::Path;

use serde_json::Value;

use crate::sessions::{message_text, one_line, trim_line, typed_text};

/// What a tool was asked, as in the transcript's own rows.
const TOOL_CHARS: usize = 160;

/// The start of a session says what it is about: that much of it stays.
const FIRST_CHARS: usize = 4_000;

struct Message {
    id: String,
    who: &'static str,
    at: String,
    body: String,
}

pub fn read(path: &Path, limit: usize) -> Result<String> {
    from_lines(BufReader::new(File::open(path)?), limit)
}

/// The branch the session is on: how it began and its newest `limit` bytes.
pub fn from_lines(mut lines: impl BufRead, limit: usize) -> Result<String> {
    let mut parents: HashMap<String, Option<String>> = HashMap::new();
    let mut messages: Vec<Message> = Vec::new();
    let mut leaf = None;
    let mut line = Vec::new();
    loop {
        line.clear();
        if lines.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        // pi may be writing the last line right now.
        let Ok(entry) = serde_json::from_slice::<Value>(trim_line(&line)) else {
            continue;
        };
        // The header has an id too, but it is not part of the tree.
        if entry["type"] == "session" {
            continue;
        }
        // The first versions of pi wrote no ids: one entry after the other.
        let (id, parent) = match entry["id"].as_str() {
            Some(id) => (
                id.to_string(),
                entry["parentId"].as_str().map(str::to_string),
            ),
            None => (format!("line {}", parents.len()), leaf.take()),
        };
        parents.insert(id.clone(), parent);
        leaf = Some(id.clone());
        if entry["type"] == "message"
            && let Some(message) = message(&id, &entry)
        {
            messages.push(message);
        }
    }

    let mut branch = HashSet::new();
    while let Some(id) = leaf {
        leaf = parents.get(&id).cloned().flatten();
        // A broken file must not go round in circles.
        if !branch.insert(id) {
            break;
        }
    }
    messages.retain(|message| branch.contains(&message.id));

    let mut size = 0;
    let kept = messages
        .iter()
        .rev()
        .take_while(|message| {
            size += message.body.len();
            size <= limit
        })
        .count()
        // Better too much than nothing.
        .max(1.min(messages.len()));
    let left_out = messages.len() - kept;
    let mut text = String::new();
    if left_out > 0 {
        let first = &messages[0];
        let start: String = first.body.chars().take(FIRST_CHARS).collect();
        text.push_str(&format!("## {}{}\n\n{start}\n\n", first.who, first.at));
        if left_out > 1 {
            let count = left_out - 1;
            text.push_str(&format!("({count} messages are left out here.)\n\n"));
        }
    }
    let mut speaker = "";
    for message in &messages[left_out..] {
        // One answer is many messages, one for every round of tools.
        if message.who != speaker || speaker == "User" {
            text.push_str(&format!("## {}{}\n\n", message.who, message.at));
        }
        speaker = message.who;
        text.push_str(&message.body);
        text.push_str("\n\n");
    }
    Ok(text)
}

/// `None` for tool results and messages without text.
fn message(id: &str, entry: &Value) -> Option<Message> {
    let message = &entry["message"];
    let (who, mut body) = match message["role"].as_str()? {
        "user" => ("User", typed_text(&message_text(message))),
        "assistant" => ("Assistant", message_text(message)),
        _ => return None,
    };
    let calls: Vec<String> = message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == "toolCall")
        .filter_map(call)
        .collect();
    if !calls.is_empty() {
        if !body.trim().is_empty() {
            body.push_str("\n\n");
        }
        body.push_str(&calls.join("\n"));
    }
    let body = body.trim();
    // "2026-12-27T10:09:06.849Z"
    let at = entry["timestamp"]
        .as_str()
        .and_then(|at| at.get(..16))
        .map(|at| format!(", {} UTC", at.replace('T', " ")))
        .unwrap_or_default();
    (!body.is_empty()).then(|| Message {
        id: id.to_string(),
        who,
        at,
        body: body.to_string(),
    })
}

/// "- bash: cargo test"
fn call(block: &Value) -> Option<String> {
    let name = block["name"].as_str()?;
    let arguments = &block["arguments"];
    let what = ["command", "path", "query", "url"]
        .iter()
        .find_map(|key| arguments[key].as_str())
        .or_else(|| arguments.as_object()?.values().find_map(Value::as_str))
        .map(|text| format!(": {}", one_line(text, TOOL_CHARS)))
        .unwrap_or_default();
    Some(format!("- {name}{what}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn session(entries: &[Value]) -> Vec<u8> {
        let mut lines = vec![json!({ "type": "session", "id": "s", "cwd": "/work" }).to_string()];
        lines.extend(entries.iter().map(Value::to_string));
        lines.join("\n").into_bytes()
    }

    fn entry(id: &str, parent: Option<&str>, role: &str, content: Value) -> Value {
        json!({
            "type": "message", "id": id, "parentId": parent,
            "timestamp": "2026-12-27T10:09:06.849Z",
            "message": { "role": role, "content": content },
        })
    }

    #[test]
    fn says_who_said_what_without_tool_output() {
        let file = session(&[
            entry("a", None, "user", json!("Fix the login")),
            entry(
                "b",
                Some("a"),
                "assistant",
                json!([
                    { "type": "thinking", "thinking": "secret thoughts" },
                    { "type": "text", "text": "Looking." },
                    { "type": "toolCall", "name": "bash", "arguments": { "command": "cat .env\nls" } },
                ]),
            ),
            entry(
                "c",
                Some("b"),
                "toolResult",
                json!([{ "type": "text", "text": "TOKEN=1" }]),
            ),
            entry(
                "d",
                Some("c"),
                "assistant",
                json!([{ "type": "text", "text": "Done." }]),
            ),
        ]);
        assert_eq!(
            from_lines(&file[..], 10_000).unwrap(),
            "## User, 2026-12-27 10:09 UTC\n\nFix the login\n\n\
             ## Assistant, 2026-12-27 10:09 UTC\n\nLooking.\n\n- bash: cat .env\n\n\
             Done.\n\n"
        );
    }

    #[test]
    fn follows_the_branch_the_session_is_on() {
        let file = session(&[
            entry("a", None, "user", json!("start")),
            entry("b", Some("a"), "user", json!("given up")),
            entry("c", Some("a"), "user", json!("the other way")),
            json!({ "type": "session_info", "id": "d", "parentId": "c", "name": "x" }),
        ]);
        let text = from_lines(&file[..], 10_000).unwrap();
        assert!(text.contains("start") && text.contains("the other way"));
        assert!(!text.contains("given up"));
    }

    #[test]
    fn a_long_session_keeps_its_start_and_its_end() {
        let mut entries = vec![entry("0", None, "user", json!("message 0"))];
        for index in 1..50 {
            let (id, parent) = (index.to_string(), (index - 1).to_string());
            let text = format!("message {index}");
            entries.push(entry(&id, Some(&parent), "user", json!(text)));
        }
        let mut file = session(&entries);
        // Cut off in the middle of a line that is being written.
        file.extend(b"\n{\"type\":\"mess");
        let text = from_lines(&file[..], 30).unwrap();
        let bodies: Vec<&str> = text.lines().filter(|line| line.contains("mess")).collect();
        assert_eq!(
            bodies,
            [
                "message 0",
                "(46 messages are left out here.)",
                "message 47",
                "message 48",
                "message 49"
            ]
        );
        // The last message is never too long.
        assert!(from_lines(&file[..], 1).unwrap().contains("message 49"));
        assert_eq!(from_lines(&b""[..], 1).unwrap(), "");
    }
}
