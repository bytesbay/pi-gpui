//! Background tasks: work that goes on next to the answer, such as other
//! agents a session started. The app knows nothing about who does the work. A
//! pi extension reports its tasks through `setStatus("pi-gpui:tasks:<name>")`
//! and gets told what the person wants from them; see "Background tasks" in
//! docs/PLUGINS.md. Without a report there is nothing to see.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::sessions::one_line;
use crate::{place, remote_path};

/// The `setStatus` key; the name of the source follows.
pub const STATUS_KEY: &str = "pi-gpui:tasks:";

/// A report over these is cut: it is drawn whole, and again for every change.
const MAX_TASKS: usize = 100;
const MAX_SUBTASKS: usize = 50;
const MAX_ACTIONS: usize = 4;
const TITLE_CHARS: usize = 80;
const TEXT_CHARS: usize = 400;
const MAX_ID_BYTES: usize = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskState {
    Pending,
    Running,
    Paused,
    Done,
    Failed,
    Stopped,
}

impl TaskState {
    fn parse(state: &str) -> Option<Self> {
        Some(match state {
            "pending" => Self::Pending,
            "running" => Self::Running,
            "paused" => Self::Paused,
            "done" => Self::Done,
            "failed" => Self::Failed,
            "stopped" => Self::Stopped,
            _ => return None,
        })
    }

    /// Whether more is to come.
    pub fn is_live(self) -> bool {
        matches!(self, Self::Pending | Self::Running | Self::Paused)
    }

    pub fn label(self) -> String {
        match self {
            Self::Pending => t!("task-pending"),
            Self::Running => t!("task-running"),
            Self::Paused => t!("task-paused"),
            Self::Done => t!("task-done"),
            Self::Failed => t!("task-failed"),
            Self::Stopped => t!("task-stopped"),
        }
    }
}

/// What the person can do with a task. The extension gets the id back.
#[derive(Clone, Debug, PartialEq)]
pub struct TaskAction {
    pub id: String,
    pub kind: ActionKind,
    /// The extension's own words, in place of the ones the app has.
    title: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionKind {
    Stop,
    /// Asks for a text first.
    Message,
}

impl TaskAction {
    fn parse(value: &Value) -> Option<Self> {
        let kind = match value["kind"].as_str()? {
            "stop" => ActionKind::Stop,
            "message" => ActionKind::Message,
            _ => return None,
        };
        Some(Self {
            id: id(&value["id"])?,
            kind,
            title: text(&value["title"], TITLE_CHARS),
        })
    }

    pub fn title(&self) -> String {
        self.title.clone().unwrap_or_else(|| match self.kind {
            ActionKind::Stop => t!("task-stop"),
            ActionKind::Message => t!("task-message"),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Task {
    /// Unique among the tasks of its source, those inside others included.
    pub id: String,
    pub title: String,
    /// What it was asked to do.
    pub description: Option<String>,
    pub state: TaskState,
    /// What it does right now.
    pub activity: Option<String>,
    pub error: Option<String>,
    /// The tool call that started it: the task shows in its row.
    pub call_id: Option<String>,
    /// Goes on when the tool call is over.
    pub background: bool,
    pub tool_calls: u64,
    pub tokens: u64,
    pub duration_ms: u64,
    /// Where its own session should be. Not to be read before
    /// [`session_file`] looked at it.
    pub session: Option<String>,
    pub actions: Vec<TaskAction>,
    pub tasks: Vec<Task>,
}

impl Task {
    fn parse(value: &Value, is_inside: bool) -> Option<Self> {
        let number = |key: &str| value[key].as_u64().unwrap_or(0);
        let tasks = match is_inside {
            true => Vec::new(),
            false => values(&value["tasks"])
                .filter_map(|task| Self::parse(task, true))
                .take(MAX_SUBTASKS)
                .collect(),
        };
        let state = TaskState::parse(value["state"].as_str()?)?;
        let actions = values(&value["actions"])
            .filter_map(TaskAction::parse)
            .take(MAX_ACTIONS)
            .collect();
        Some(Self {
            id: id(&value["id"])?,
            title: text(&value["title"], TITLE_CHARS)?,
            description: text(&value["description"], TEXT_CHARS),
            state,
            activity: text(&value["activity"], TEXT_CHARS),
            error: text(&value["error"], TEXT_CHARS),
            call_id: id(&value["callId"]),
            background: value["background"].as_bool().unwrap_or(false),
            tool_calls: number("toolCalls"),
            tokens: number("tokens"),
            duration_ms: number("durationMs"),
            session: value["session"].as_str().map(str::to_string),
            actions: if state.is_live() { actions } else { Vec::new() },
            tasks,
        })
    }

    /// Itself and what is inside.
    fn all(&self) -> impl Iterator<Item = &Task> {
        std::iter::once(self).chain(&self.tasks)
    }

    /// What to say about it in one line: what it does while it works or why it
    /// failed, and what it was for, which tells two of a name apart.
    pub fn summary(&self) -> String {
        let now = match self.state {
            TaskState::Failed => self.error.as_deref(),
            state if state.is_live() => self.activity.as_deref(),
            _ => None,
        };
        let parts: Vec<&str> = now.into_iter().chain(self.description.as_deref()).collect();
        match parts.is_empty() {
            true => self.state.label(),
            false => parts.join(" · "),
        }
    }
}

/// The tasks of one source, as it last reported them.
#[derive(Clone, Debug, PartialEq)]
pub struct TaskList {
    pub title: String,
    pub tasks: Vec<Task>,
}

impl TaskList {
    /// `None` when it is not a report. Tasks that make no sense are left out.
    pub fn parse(text: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(text).ok()?;
        value["tasks"].as_array()?;
        let mut seen = std::collections::HashSet::new();
        let tasks = values(&value["tasks"])
            .filter_map(|task| Task::parse(task, false))
            .filter_map(|mut task| {
                task.tasks.retain(|inside| seen.insert(inside.id.clone()));
                seen.insert(task.id.clone()).then_some(task)
            })
            .take(MAX_TASKS)
            .collect();
        Some(Self {
            title: self::text(&value["title"], TITLE_CHARS)?,
            tasks,
        })
    }

    pub fn find(&self, id: &str) -> Option<&Task> {
        self.tasks
            .iter()
            .flat_map(Task::all)
            .find(|task| task.id == id)
    }
}

fn values(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

/// Ids only go back to where they came from, but not without end.
fn id(value: &Value) -> Option<String> {
    let id = value.as_str()?;
    (!id.is_empty() && id.len() <= MAX_ID_BYTES).then(|| id.to_string())
}

fn text(value: &Value, limit: usize) -> Option<String> {
    // On one line, whatever it had. More than the limit is not looked at.
    let text: String = value.as_str()?.chars().take(limit * 4).collect();
    let text = one_line(
        &text.split_whitespace().collect::<Vec<_>>().join(" "),
        limit,
    );
    (!text.is_empty()).then_some(text)
}

/// The session file of a task, if it may be read: the path comes from an
/// extension, and it from other programs, so it is not taken at its word. A
/// task belongs to the session that started it, and so does the folder next to
/// that session's file, named like it (`…/<session>.jsonl` and
/// `…/<session>/`). Only session files in there count, wherever links lead.
/// Blocks on the filesystem.
pub fn session_file(claimed: &str, parent: &Path) -> Result<PathBuf, String> {
    let not_allowed = || t!("task-session-outside");
    let folder = parent.with_extension("");
    if folder == parent {
        return Err(not_allowed());
    }
    // A task runs on the machine of its session.
    if remote_path::is_remote(Path::new(claimed)) {
        return Err(not_allowed());
    }
    let claimed = remote_path::beside(parent, claimed);
    let folder = place::canonical(&folder).map_err(|_| t!("task-session-none"))?;
    let file = place::canonical(&claimed).map_err(|_| t!("task-session-none"))?;
    let is_session = file
        .extension()
        .is_some_and(|extension| extension == "jsonl");
    if !is_session || file == folder || !file.starts_with(&folder) {
        return Err(not_allowed());
    }
    let is_file = place::metadata(&file).is_ok_and(|metadata| metadata.is_file);
    is_file.then_some(file).ok_or_else(not_allowed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn list(tasks: Value) -> TaskList {
        TaskList::parse(&json!({ "title": "Agents", "tasks": tasks }).to_string()).unwrap()
    }

    #[test]
    fn reads_a_report() {
        let list = list(json!([{
            "id": "run-1", "title": "scout", "description": "Find\nthe login",
            "state": "running", "activity": "read src/auth.rs", "callId": "call_1",
            "background": true, "toolCalls": 3, "tokens": 1200, "durationMs": 4000,
            "session": "/s/a/run-1/session.jsonl",
            "actions": [
                { "id": "halt", "kind": "stop" },
                { "id": "say", "kind": "message", "title": "Steer" },
                { "id": "?", "kind": "launch" },
            ],
            "tasks": [{ "id": "run-1/0", "title": "reader", "state": "done" }],
        }]));
        assert_eq!(list.title, "Agents");
        let task = &list.tasks[0];
        assert_eq!(task.description.as_deref(), Some("Find the login"));
        assert_eq!(task.summary(), "read src/auth.rs · Find the login");
        assert!(task.background && task.state.is_live());
        assert_eq!(task.actions.len(), 2);
        assert_eq!(task.actions[0].kind, ActionKind::Stop);
        assert_eq!(task.actions[1].title(), "Steer");
        assert_eq!(list.find("run-1/0").unwrap().title, "reader");
        assert!(list.find("run-2").is_none());
    }

    #[test]
    fn leaves_out_what_makes_no_sense() {
        assert!(TaskList::parse("not json").is_none());
        assert!(TaskList::parse("{}").is_none());
        assert!(TaskList::parse(r#"{ "tasks": [] }"#).is_none());
        // Nothing to do yet is a report, too.
        assert!(list(json!([])).tasks.is_empty());
        let list = list(json!([
            { "title": "no id", "state": "running" },
            { "id": "a", "state": "running" },
            { "id": "b", "title": "odd state", "state": "thinking" },
            { "id": "c", "title": "first", "state": "done" },
            { "id": "c", "title": "the same id", "state": "done" },
            { "id": "x".repeat(MAX_ID_BYTES + 1), "title": "long id", "state": "done" },
        ]));
        assert_eq!(list.tasks.len(), 1);
        assert_eq!(list.tasks[0].title, "first");
    }

    #[test]
    fn a_long_report_is_cut() {
        let inside: Vec<Value> = (0..MAX_SUBTASKS + 5)
            .map(|index| json!({ "id": format!("in {index}"), "title": "x", "state": "done" }))
            .collect();
        let mut tasks = vec![json!({
            "id": "0", "title": "y".repeat(500), "state": "done", "tasks": inside,
        })];
        tasks.extend(
            (1..MAX_TASKS + 5)
                .map(|index| json!({ "id": index.to_string(), "title": "x", "state": "done" })),
        );
        let list = list(json!(tasks));
        assert_eq!(list.tasks.len(), MAX_TASKS);
        assert_eq!(list.tasks[0].tasks.len(), MAX_SUBTASKS);
        assert!(list.tasks[0].title.chars().count() <= TITLE_CHARS + 1);
    }

    #[test]
    fn a_task_that_ended_takes_no_orders_and_says_why_it_failed() {
        let list = list(json!([{
            "id": "a", "title": "worker", "state": "failed", "description": "Fix it",
            "activity": "bash", "error": "no balance",
            "actions": [{ "id": "stop", "kind": "stop" }],
        }, {
            "id": "b", "title": "worker", "state": "done", "description": "Fix it",
            "activity": "bash",
        }]));
        assert!(list.tasks[0].actions.is_empty());
        assert_eq!(list.tasks[0].summary(), "no balance · Fix it");
        assert_eq!(list.tasks[1].summary(), "Fix it");
    }

    #[test]
    fn only_sessions_of_the_session_itself_are_read() {
        let home =
            std::env::temp_dir().join(format!("pi-gpui-tasks-{}", crate::attachments::unique_id()));
        let folder = home.join("one/run/run-0");
        std::fs::create_dir_all(&folder).unwrap();
        let parent = home.join("one.jsonl");
        let own = folder.join("session.jsonl");
        let other = home.join("other.jsonl");
        for file in [&parent, &own, &other, &folder.join("auth.json")] {
            std::fs::write(file, "{}").unwrap();
        }
        let allowed = |claimed: &Path| session_file(claimed.to_str().unwrap(), &parent);
        assert_eq!(allowed(&own).unwrap(), place::canonical(&own).unwrap());
        for refused in [
            other.clone(),
            parent.clone(),
            home.join("one"),
            folder.join("auth.json"),
            home.join("one/run/../../other.jsonl"),
            folder.join("missing.jsonl"),
            PathBuf::from("other.jsonl"),
            PathBuf::from(""),
        ] {
            assert!(allowed(&refused).is_err(), "{}", refused.display());
        }
        // A folder that only starts with the same letters.
        std::fs::create_dir_all(home.join("one-more")).unwrap();
        std::fs::write(home.join("one-more/session.jsonl"), "{}").unwrap();
        assert!(allowed(&home.join("one-more/session.jsonl")).is_err());
        #[cfg(unix)]
        {
            let link = folder.join("link.jsonl");
            std::os::unix::fs::symlink(&other, &link).unwrap();
            assert!(allowed(&link).is_err());
        }
        std::fs::remove_dir_all(home).ok();
    }
}
