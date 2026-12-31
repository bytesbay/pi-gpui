//! The subagent delegation card's data: a lenient parser for the `details`
//! payload the `pi-subagents` package attaches to its `subagent` and
//! `subagent_workflow` tool calls, both while a run streams
//! (`tool_execution_update`) and once it ended (the saved tool result).
//!
//! Pure and I/O-free, like [`crate::session_links`]: the payload is the
//! contract (pi-subagents' `Details`, `AgentProgress` and `SingleResult`
//! types), and anything this module does not recognise must degrade — a
//! foreign or newer payload returns `None`, so the call renders as the
//! ordinary tool row, never as a broken card.
//!
//! The task text is redacted in the payload (`"[prompt redacted]"`), so the
//! tasks come from the tool call's own `args`, which the caller passes in.

use std::collections::BTreeMap;

use serde_json::Value;

/// Whether `name` is one of pi-subagents' delegation tools.
pub fn is_subagent_tool(name: &str) -> bool {
    matches!(name, "subagent" | "subagent_workflow" | "subagent_launch")
}

/// How a run dispatched its children.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Single,
    Parallel,
    Chain,
    Workflow,
}

impl Mode {
    fn parse(raw: Option<&str>) -> Self {
        match raw {
            Some("parallel") => Self::Parallel,
            Some("chain") => Self::Chain,
            Some("workflow") => Self::Workflow,
            _ => Self::Single,
        }
    }
}

/// Where a child is in its run. The words map to pi-subagents'
/// `AgentProgress.status` and the workflow children's `state`. A word this
/// build does not know reads as [`Status::Running`] in a live row — a lane
/// reporting a newer vocabulary is more likely still going than broken —
/// and settles as [`Status::Failed`] in a snapshot, so an unknown state
/// stops a spinner instead of spinning forever. A finished one is judged
/// from the result's own evidence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    Pending,
    Running,
    Completed,
    Failed,
    Paused,
    Stopped,
    Detached,
}

impl Status {
    fn parse(raw: Option<&str>) -> Option<Self> {
        raw.map(status_from_state)
    }

    /// Whether the child is still part of a live run.
    pub fn is_live(self) -> bool {
        matches!(self, Self::Pending | Self::Running)
    }
}

/// One child of a delegation, as much as the card shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SubagentChild {
    /// pi-subagents' stable per-run child identity; the row's place in its
    /// array when the payload said none.
    pub index: u64,
    pub agent: String,
    /// The async run id, for children synthesized from a detached receipt: the
    /// live status join reads it to learn how the run is doing.
    pub id: Option<String>,
    /// The task from the tool call's `args`; the payload redacts its own copy.
    pub task: Option<String>,
    pub status: Status,
    /// The tool the child is running now, and enough of its arguments to tell
    /// two `read` calls apart. Absent when the child thinks or has ended.
    pub current_tool: Option<String>,
    pub current_tool_args: Option<String>,
    /// The child's last few output lines, oldest first.
    pub recent_output: Vec<String>,
    pub tool_count: u64,
    /// Input, output and cache tokens together, as pi counts them.
    pub tokens: u64,
    pub model: Option<String>,
    pub duration_ms: u64,
    pub error: Option<String>,
    /// The child's own session file, for following its transcript live.
    pub session_file: Option<String>,
}

impl SubagentChild {
    fn usage_tokens(usage: &Value) -> u64 {
        let part = |key: &str| usage[key].as_u64().unwrap_or_default();
        // Saturating: the numbers come from session files and RPC JSON,
        // and a corrupt one must not panic the card in a debug build.
        part("input")
            .saturating_add(part("output"))
            .saturating_add(part("cacheRead"))
            .saturating_add(part("cacheWrite"))
    }
}

/// One delegation run: what the card renders.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SubagentRun {
    pub mode: Mode,
    pub children: Vec<SubagentChild>,
    /// The async run id, when the payload carried one. A detached run reports
    /// no children up front; the id is what joins it to the live status.
    pub id: Option<String>,
}

impl SubagentRun {
    /// Tokens across every child, for the footer of a multi-child run.
    pub fn total_tokens(&self) -> u64 {
        self.children
            .iter()
            .map(|child| child.tokens)
            .fold(0u64, u64::saturating_add)
    }
}

/// How much of `currentToolArgs` the card keeps; the rest is one glance too
/// many characters.
const ARGS_LIMIT: usize = 120;
/// How many of a child's recent output lines the card keeps.
const OUTPUT_LINES: usize = 5;

/// Parse a delegation's `details` payload. `args` is the tool call's own
/// input, which carries the tasks the payload redacts. `None` when the
/// payload is not a delegation the card knows: an unknown shape degrades to
/// the ordinary tool row.
pub fn parse(details: &Value, args: &Value) -> Option<SubagentRun> {
    let object = details.as_object()?;
    let mode = Mode::parse(object.get("mode").and_then(Value::as_str));
    let tasks = tasks_from_args(args);

    let mut children: BTreeMap<u64, SubagentChild> = BTreeMap::new();
    // A row's place in its array, for merging a result with the progress row
    // of the same child.
    let mut live: BTreeMap<u64, SubagentChild> = BTreeMap::new();

    for (position, row) in object
        .get("progress")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
    {
        let Some(child) = progress_child(row, position) else {
            continue;
        };
        // The live row and its result join on the row's own identity, not
        // on the position either array happens to hold it at. A duplicated
        // index in a malformed payload keeps the first row: evicting the
        // earlier one would drop a lane without a trace.
        live.entry(child.index).or_insert(child.clone());
        children.entry(child.index).or_insert(child);
    }
    let mut settled = std::collections::HashSet::new();
    for (position, row) in object
        .get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
    {
        let Some(mut child) = result_child(row, position) else {
            continue;
        };
        // A live row keeps its streaming facts; the result only settles it.
        let key = child.index;
        if let Some(live) = live.get(&key) {
            child.current_tool = live.current_tool.clone();
            child.current_tool_args = live.current_tool_args.clone();
            child.recent_output = live.recent_output.clone();
            child.tool_count = live.tool_count.max(child.tool_count);
            child.duration_ms = live.duration_ms.max(child.duration_ms);
            if child.status == Status::Completed && live.status.is_live() {
                child.status = live.status;
            }
            // A result row carrying no usage or session file must not zero
            // out what the live row already streamed.
            if child.tokens == 0 {
                child.tokens = live.tokens;
            }
            if child.session_file.is_none() {
                child.session_file = live.session_file.clone();
            }
        }
        // A result settles the live row it joins; a second result at the
        // same index is a duplicate and is dropped, not laid over.
        let index = child.index;
        if settled.insert(index) {
            children.insert(index, child);
        }
    }

    // A workflow run lists its lanes up front, before any of them reports.
    let mut mode = mode;
    if children.is_empty()
        && let Some(workflow) = object.get("workflowChildren")
    {
        for (position, row) in workflow
            .get("children")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let Some(child) = workflow_child(row, position) else {
                continue;
            };
            children.entry(child.index).or_insert(child);
        }
        mode = Mode::Workflow;
    }

    // A detached run reports nothing but its id until a child finishes; the
    // card still renders, joining the live status by id at draw time.
    let run_id = object
        .get("runId")
        .or_else(|| object.get("asyncId"))
        .and_then(Value::as_str)
        .map(str::to_string);
    if children.is_empty() && run_id.is_none() {
        return None;
    }
    // The tasks ride on the call's args, in launch order, because the payload
    // redacts them. Only where the order can be trusted: a single child, a
    // parallel list, or a chain.
    let mut ordered: Vec<SubagentChild> = children.into_values().collect();
    if let Some(tasks) = tasks {
        // Tasks ride on the call's args in launch order, so positional
        // pairing is only safe while the rows' own indices are that order;
        // sparse or reordered rows would hand child A child B's task.
        let dense = ordered
            .iter()
            .enumerate()
            .all(|(position, child)| child.index as usize == position);
        if dense {
            for (position, child) in ordered.iter_mut().enumerate() {
                if child.task.is_none() {
                    child.task = tasks
                        .get(position)
                        .cloned()
                        .filter(|task| !task.is_empty());
                }
            }
        }
    }
    Some(SubagentRun {
        mode,
        children: ordered,
        id: run_id,
    })
}

/// A child's row from `details.progress[]` (`AgentProgress`).
fn progress_child(row: &Value, position: usize) -> Option<SubagentChild> {
    let agent = row.get("agent").and_then(Value::as_str)?.to_string();
    Some(SubagentChild {
        index: row.get("index").and_then(Value::as_u64).unwrap_or(position as u64),
        agent,
        task: None,
        id: None,
        status: row
            .get("status")
            .and_then(Value::as_str)
            .and_then(status_from_state_known)
            .unwrap_or(Status::Running),
        current_tool: text(row, "currentTool"),
        current_tool_args: text(row, "currentToolArgs").map(|args| truncate(&args, ARGS_LIMIT)),
        recent_output: row
            .get("recentOutput")
            .and_then(Value::as_array)
            .map(|lines| {
                let texts: Vec<&str> = lines.iter().filter_map(Value::as_str).collect();
                let start = texts.len().saturating_sub(OUTPUT_LINES);
                texts[start..]
                    .iter()
                    .map(|line| (*line).to_string())
                    .collect()
            })
            .unwrap_or_default(),
        tool_count: row.get("toolCount").and_then(Value::as_u64).unwrap_or_default(),
        tokens: row.get("tokens").and_then(Value::as_u64).unwrap_or_default(),
        model: text(row, "model"),
        duration_ms: row.get("durationMs").and_then(Value::as_u64).unwrap_or_default(),
        error: text(row, "error"),
        session_file: text(row, "sessionFile"),
    })
}

/// A child's row from `details.results[]` (`SingleResult`). The row is a
/// snapshot of a child that may still run, so a terminal status is only
/// claimed by the result's own evidence, never by its shape — with one
/// caveat: a result carrying no evidence at all (`exitCode`, `error`,
/// `stopped`, …) reads as completed by shape, on the assumption that a
/// result row means the child returned. While a progress row streams for
/// the same index the merge demotes it back to running, so the caveat only
/// shows when no progress row ever existed.
fn result_child(row: &Value, position: usize) -> Option<SubagentChild> {
    let agent = row.get("agent").and_then(Value::as_str)?.to_string();
    let error = text(row, "error");
    let exit_code = row.get("exitCode").and_then(Value::as_i64);
    let status = if row.get("detached").and_then(Value::as_bool) == Some(true) {
        Status::Detached
    } else if row
        .get("stopped")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || row
            .get("timedOut")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        || row
            .get("interrupted")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        Status::Stopped
    } else if error.is_some() || exit_code.is_some_and(|code| code != 0) {
        Status::Failed
    } else {
        Status::Completed
    };
    Some(SubagentChild {
        index: row.get("index").and_then(Value::as_u64).unwrap_or(position as u64),
        agent,
        task: None,
        id: None,
        status,
        current_tool: None,
        current_tool_args: None,
        recent_output: Vec::new(),
        tool_count: row
            .get("progressSummary")
            .and_then(|summary| summary.get("toolCount"))
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        tokens: row
            .get("usage")
            .map(SubagentChild::usage_tokens)
            .filter(|tokens| *tokens > 0)
            .unwrap_or_else(|| {
                row.get("tokens").and_then(Value::as_u64).unwrap_or_default()
            }),
        model: text(row, "model"),
        duration_ms: row
            .get("progressSummary")
            .and_then(|summary| summary.get("durationMs"))
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        error,
        session_file: text(row, "sessionFile"),
    })
}

/// A lane's row from `details.workflowChildren.children[]`.
fn workflow_child(row: &Value, position: usize) -> Option<SubagentChild> {
    // A lane that has not started names no agent yet; the label stays empty
    // rather than inventing one, and the live snapshot fills it in at draw.
    let agent = row
        .get("agent")
        .and_then(Value::as_str)
        .or_else(|| row.get("sessionName").and_then(Value::as_str))
        .unwrap_or_default()
        .to_string();
    let activity = row.get("activity");
    Some(SubagentChild {
        index: row.get("index").and_then(Value::as_u64).unwrap_or(position as u64),
        agent,
        task: None,
        id: row
            .get("childId")
            .and_then(Value::as_str)
            .or_else(|| row.get("runId").and_then(Value::as_str))
            .map(str::to_string),
        status: Status::parse(row.get("state").and_then(Value::as_str))
            .unwrap_or(Status::Pending),
        current_tool: activity.and_then(|activity| text(activity, "currentTool")),
        current_tool_args: None,
        recent_output: Vec::new(),
        tool_count: activity
            .and_then(|activity| activity.get("toolCount"))
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        tokens: activity
            .and_then(|activity| activity.get("tokens"))
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        model: text(row, "model"),
        duration_ms: activity
            .and_then(|activity| activity.get("durationMs"))
            .and_then(Value::as_u64)
            .unwrap_or_default(),
        error: None,
        session_file: text(row, "sessionFile"),
    })
}

/// The tasks the call asked for, in launch order: one for `agent`+`task`,
/// one per entry of `tasks` or `chain`. `None` when the args do not say
/// (a workflow script, a foreign shape); the card then shows what the
/// payload has.
fn tasks_from_args(args: &Value) -> Option<Vec<String>> {
    let object = args.as_object()?;
    if let Some(task) = object.get("task").and_then(Value::as_str) {
        return Some(vec![task.to_string()]);
    }
    // A chain's steps ride under `options.chain`: pi-subagents' strict
    // launch schema has no top-level `chain`, and the transcript records
    // the model's raw arguments.
    let list = object
        .get("tasks")
        .or_else(|| object.get("chain"))
        .or_else(|| object.get("options").and_then(|options| options.get("chain")))
        .and_then(Value::as_array)?;
    let tasks = list
        .iter()
        .map(|entry| {
            entry
                .get("task")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        })
        // An entry without a string task stands for "no task yet", not for
        // a task that says nothing: the card hides it and the chips must
        // hide it too, or the two disagree.
        .filter(|task| !task.is_empty())
        .collect::<Vec<_>>();
    (!tasks.is_empty()).then_some(tasks)
}

fn text(row: &Value, key: &str) -> Option<String> {
    row.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// On whole characters, at most `limit` of them, then an ellipsis.
fn truncate(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((index, _)) => format!("{}…", &text[..index]),
        None => text.to_string(),
    }
}

/// The `setStatus` key the bridge publishes live background-run snapshots
/// under. The value is `{ "version": 1, "runs": [node] }`, where a node is the
/// async status snapshot's own shape: an id, a kind, a label, a state, and an
/// optional activity block.
pub const LIVE_STATUS_KEY: &str = "pi-gpui:subagents";

/// A background (detached) run, as the bridge's live snapshot describes it.
#[derive(Clone, Debug, PartialEq)]
pub struct BackgroundRun {
    /// The async run id; `/subagents-stop` and `/subagents-steer` take it.
    pub id: String,
    /// `subagent`, `workflow`, or `step`.
    pub kind: String,
    /// The agents the run covers, as one label.
    pub label: String,
    /// queued, running, complete, failed, partial, paused, stopped, rejected.
    pub state: String,
    /// What the child is doing now: its current tool, else its activity state.
    pub detail: Option<String>,
    /// The run's own children, when the snapshot lists them (a workflow lane
    /// per child). A single run carries none and is its own lane.
    pub children: Vec<BackgroundChild>,
}

/// One child as the runner's status snapshot sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct BackgroundChild {
    pub id: String,
    pub label: String,
    pub state: String,
}

/// The children of a live run as card rows: the snapshot's lanes, or the run
/// itself when it is a single child. Each lane's session path follows from
/// its id, the same way the receipt's does.
pub fn child_cards(
    live: &BackgroundRun,
    session_base: Option<&std::path::Path>,
) -> Vec<SubagentChild> {
    let lanes: Vec<BackgroundChild> = if live.children.is_empty() {
        vec![BackgroundChild {
            id: live.id.clone(),
            label: live.label.clone(),
            state: live.state.clone(),
        }]
    } else {
        live.children.clone()
    };
    lanes
        .iter()
        .map(|lane| SubagentChild {
            id: Some(lane.id.clone()),
            agent: if lane.label.is_empty() {
                live.label.clone()
            } else {
                lane.label.clone()
            },
            status: status_from_state(&lane.state),
            session_file: session_base
                .filter(|_| is_safe_id(&lane.id))
                .map(|base| {
                    base.join(&lane.id)
                        .join("run-0")
                        .join("session.jsonl")
                        .to_string_lossy()
                        .into_owned()
                }),
            ..Default::default()
        })
        .collect()
}

impl BackgroundRun {
    /// Whether the runner is still working on this run. One predicate for
    /// the strip, the badge, the sidebar and the run rows, so a run is
    /// never live in one place and settled in another — "pending" counts as
    /// live here as everywhere.
    pub fn is_live(&self) -> bool {
        run_state_is_live(&self.state)
    }
}

/// The label and state the runner's snapshot gives a lane: a top-level run
/// itself, or one of its children when the lane belongs to a workflow.
pub fn join_lane(runs: &[BackgroundRun], id: &str) -> Option<(String, Status)> {
    for run in runs {
        if run.id == id {
            return Some((run.label.clone(), status_from_state(&run.state)));
        }
        for child in &run.children {
            if child.id == id {
                let label = if child.label.is_empty() {
                    run.label.clone()
                } else {
                    child.label.clone()
                };
                return Some((label, status_from_state(&child.state)));
            }
        }
    }
    None
}

/// The state the runner's status snapshot reports, as the card's own state.
pub fn status_from_state(state: &str) -> Status {
    // A word we do not know is not "still going" in a snapshot: say failed
    // so it settles.
    status_from_state_known(state).unwrap_or(Status::Failed)
}

/// The same table as [`status_from_state`], but a word this build does not
/// know is `None` instead of settled as failed, for the callers that would
/// rather show a live row as still going.
pub fn status_from_state_known(state: &str) -> Option<Status> {
    match state {
        "queued" | "pending" => Some(Status::Pending),
        "running" => Some(Status::Running),
        "paused" => Some(Status::Paused),
        "detached" => Some(Status::Detached),
        "stopped" | "cancelled" => Some(Status::Stopped),
        "failed" | "error" | "partial" | "rejected" => Some(Status::Failed),
        // Both spellings are real: the snapshot says "complete", the payload
        // has said "completed" for as long as either has existed.
        "complete" | "completed" => Some(Status::Completed),
        // A lane that has not reported yet is waiting, not failed.
        "" => Some(Status::Pending),
        _ => None,
    }
}

/// A detached run's card before its results exist: the receipt names each
/// child by run id, and the child's session path follows from the id. The
/// state starts as Detached until the live status says otherwise.
pub fn synthetic_from_receipt(
    text: &str,
    session_file: Option<&std::path::Path>,
) -> Option<SubagentRun> {
    let session_file = session_file?;
    let children: Vec<SubagentChild> = receipt_children(text, session_file)
        .into_iter()
        .filter_map(|(agent, file)| {
            // `<session dir>/<session stem>/<run id>/run-0/session.jsonl`: the
            // run id is the directory above the run's own.
            let id = file.as_ref().and_then(|file| {
                file.parent()
                    .and_then(|run| run.parent())
                    .and_then(|dir| dir.file_name())
                    .map(|name| name.to_string_lossy().into_owned())
            })?;
            Some(SubagentChild {
                id: Some(id),
                agent,
                status: Status::Detached,
                session_file: file.map(|file| file.to_string_lossy().into_owned()),
                ..Default::default()
            })
        })
        .collect();
    let id = children.first().and_then(|child| child.id.clone());
    (!children.is_empty()).then_some(SubagentRun {
        mode: Mode::default(),
        children,
        id,
    })
}

/// Whether a run state means the runner is still working on it: waiting,
/// working, or paused. The one predicate behind [`BackgroundRun::is_live`]
/// and the run rows' marks and buttons.
pub fn run_state_is_live(state: &str) -> bool {
    let status = status_from_state(state);
    status.is_live() || status == Status::Paused
}

/// Whether an id is safe to join into a session path: the ids arrive from
/// the runner, but a path component that is empty, `..`, or carries a
/// separator would leave the session directory, so every join goes through
/// this.
pub fn is_safe_id(id: &str) -> bool {
    !id.is_empty() && id != ".." && !id.contains('/') && !id.contains('\\')
}

/// The directory a run's lanes live under: the session's own directory,
/// `<sessions>/<project>/<session stem>/`, not the project directory alone.
/// Every place that builds a lane's session path goes through this, so the
/// card, the receipt and the Runs panel agree on where lanes are written.
pub fn lanes_base(session_file: &std::path::Path) -> Option<std::path::PathBuf> {
    let stem = session_file.file_stem().unwrap_or_default();
    session_file.parent().map(|dir| dir.join(stem))
}

/// The children a detached run's receipt names: `Async: <agent> [<run-id>]`,
/// one line per child. A child's own session lives under the session's own
/// directory, `<session file stem>/<run-id>/run-0/session.jsonl`; whether it
/// exists yet is the caller's question, so the path is offered either way.
///
/// Two assumptions the callers inherit: the receipt's line order is the only
/// thing that can pair these children with the call's `tasks` argument (a
/// fan-out receipt need not list its lanes in call order), and every lane is
/// read at `run-0` — a lane the runner retried into `run-1` resolves to
/// nothing and falls back to its task stand-in.
pub fn receipt_children(
    text: &str,
    session_file: &std::path::Path,
) -> Vec<(String, Option<std::path::PathBuf>)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((_, rest)) = line.split_once("Async: ") else {
            continue;
        };
        let Some((agent, ids)) = rest.split_once(" [") else {
            continue;
        };
        let Some((id, _)) = ids.split_once(']') else {
            continue;
        };
        let id = id.trim();
        // The id becomes a path component; foreign text must not escape the
        // session directory.
        if !is_safe_id(id) {
            continue;
        }
        let Some(base) = lanes_base(session_file) else {
            continue;
        };
        out.push((
            agent.trim().to_string(),
            Some(base.join(id).join("run-0").join("session.jsonl")),
        ));
    }
    out
}

/// The tasks a delegation call asked for, in child order: one task for a
/// single child, one per entry for a fan-out.
pub fn child_tasks(args: &Value) -> Vec<String> {
    // One extractor, so the card, the copy path and the steer chips cannot
    // disagree about what the call asked for; chain mode included.
    tasks_from_args(args).unwrap_or_default()
}

/// The child's session file as readable lines, in order: what it was asked,
/// what it answered, and the tools it called. Entries that do not parse are
/// skipped, so a half-written line never breaks the view.
pub fn format_transcript(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(message) = entry.get("message") else {
            continue;
        };
        let role = message.get("role").and_then(Value::as_str).unwrap_or_default();
        if role == "toolResult" {
            continue;
        }
        let Some(blocks) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for block in blocks {
            match block.get("type").and_then(Value::as_str).unwrap_or_default() {
                "text" => {
                    let Some(body) = block.get("text").and_then(Value::as_str).map(str::trim)
                    else {
                        continue;
                    };
                    if body.is_empty() {
                        continue;
                    }
                    if role == "user" {
                        out.push_str("> ");
                    }
                    out.push_str(body);
                    out.push('\n');
                }
                "toolCall" => {
                    let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                    let args = block
                        .get("arguments")
                        .map(|args| {
                            truncate(
                                &serde_json::to_string(args).unwrap_or_default(),
                                100,
                            )
                        })
                        .unwrap_or_default();
                    out.push_str(format!("⎿ {name} {args}").trim_end());
                    out.push('\n');
                }
                _ => {}
            }
        }
    }
    out
}

/// The runs of a live status snapshot, in the order the runner reports them.
/// Anything unrecognised is dropped; a snapshot without usable runs is empty.
/// The snapshot as the app reads it: the runs, and whether the projection's
/// caps (20 runs, 8 children a node, 32 KB serialized) dropped anything. A
/// dropped run is not an ended run: the diff that announces endings and
/// disarms steers must not trust a truncated list.
pub fn parse_live_status_full(text: &str) -> Option<(Vec<BackgroundRun>, bool)> {
    let value = serde_json::from_str::<Value>(text).ok()?;
    // A shape we do not know degrades to ordinary rows, not to a half-read
    // snapshot: only the version the bridge publishes is trusted, present
    // and numeric and one.
    match value.get("version").and_then(Value::as_u64) {
        Some(1) => {}
        _ => return None,
    }
    let runs = value.get("runs").and_then(Value::as_array)?;
    let truncated = value.get("omitted").is_some_and(|omitted| {
        omitted
            .get("runs")
            .and_then(Value::as_u64)
            .unwrap_or_default()
            > 0
            || omitted
                .get("byteLimitExceeded")
                .and_then(Value::as_bool)
                .unwrap_or_default()
    });
    Some((
    runs.iter()
        .filter_map(|run| {
            let id = run.get("id")?.as_str()?.to_string();
            let activity = run.get("activity");
            let detail = activity
                .and_then(|activity| activity.get("currentTool").and_then(Value::as_str))
                .or_else(|| {
                    activity.and_then(|activity| activity.get("state").and_then(Value::as_str))
                })
                .map(str::to_string);
            let children = run
                .get("children")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|child| {
                    Some(BackgroundChild {
                        id: child.get("id")?.as_str()?.to_string(),
                        label: child
                            .get("label")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        state: child
                            .get("state")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    })
                })
                .collect();
            Some(BackgroundRun {
                id,
                kind: run
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("subagent")
                    .to_string(),
                label: run
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                state: run
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("running")
                    .to_string(),
                detail,
                children,
            })
        })
        .collect(),
        truncated,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn results_join_their_own_live_row_whatever_the_order() {
        let details = json!({
            "mode": "parallel",
            "runId": "r1",
            "progress": [
                { "index": 7, "agent": "scout", "status": "running",
                  "currentTool": "read", "recentOutput": ["scout one"] },
                { "index": 3, "agent": "worker", "status": "running",
                  "currentTool": "bash", "recentOutput": ["worker one"] },
            ],
            "results": [
                { "index": 3, "agent": "worker", "exitCode": 0 },
                { "index": 7, "agent": "scout", "exitCode": 0 },
            ],
        });
        let run = parse(&details, &json!({})).expect("the payload parses");
        // Each settled row keeps the streaming facts of its own row, not the
        // one at the same position in the other array.
        let worker = run
            .children
            .iter()
            .find(|child| child.agent == "worker")
            .expect("worker settled");
        assert_eq!(worker.current_tool.as_deref(), Some("bash"));
        let scout = run
            .children
            .iter()
            .find(|child| child.agent == "scout")
            .expect("scout settled");
        assert_eq!(scout.current_tool.as_deref(), Some("read"));
    }

    #[test]
    fn a_duplicated_row_index_keeps_the_first_row() {
        let details = json!({
            "mode": "parallel",
            "runId": "r1",
            "progress": [
                { "index": 0, "agent": "scout", "status": "running", "currentTool": "first" },
                { "index": 0, "agent": "scout", "status": "running", "currentTool": "second" }
            ],
            "results": [
                { "index": 0, "agent": "scout", "stopped": true },
                { "index": 0, "agent": "scout", "detached": true }
            ]
        });
        let run = parse(&details, &json!({})).expect("a run");
        assert_eq!(run.children.len(), 1);
        let child = &run.children[0];
        // The first progress row wins and the first result settles it;
        // neither duplicate is laid over the top.
        assert_eq!(child.current_tool.as_deref(), Some("first"));
        assert_eq!(child.status, Status::Stopped);
    }

    #[test]
    fn a_single_run_merges_its_progress_and_result() {
        let details = json!({
            "mode": "single",
            "runId": "r1",
            "progress": [{
                "index": 0,
                "agent": "scout",
                "status": "running",
                "task": "[prompt redacted]",
                "currentTool": "read",
                "currentToolArgs": "{\"path\":\"src/auth.ts\"}",
                "recentOutput": ["one", "two"],
                "toolCount": 3,
                "tokens": 1500,
                "model": "anthropic/claude",
                "durationMs": 4200,
                "sessionFile": "/s/child.jsonl",
            }],
            "results": [{
                "index": 0,
                "agent": "scout",
                "exitCode": 0,
                "usage": { "input": 900, "output": 400, "cacheRead": 150, "cacheWrite": 50 },
                "model": "anthropic/claude",
                "sessionFile": "/s/child.jsonl",
            }],
        });
        let args = json!({ "agent": "scout", "task": "find where auth is wired" });
        let run = parse(&details, &args).expect("a run");
        assert_eq!(run.mode, Mode::Single);
        assert_eq!(run.children.len(), 1);
        let child = &run.children[0];
        assert_eq!(child.agent, "scout");
        assert_eq!(child.task.as_deref(), Some("find where auth is wired"));
        // The result settles the run, but a live progress row keeps its
        // streaming facts until the end says otherwise.
        assert_eq!(child.status, Status::Running);
        assert_eq!(child.current_tool.as_deref(), Some("read"));
        assert_eq!(child.tool_count, 3);
        assert_eq!(child.tokens, 1500);
        assert_eq!(child.duration_ms, 4200);
        assert_eq!(child.session_file.as_deref(), Some("/s/child.jsonl"));
        assert_eq!(child.recent_output, ["one", "two"]);
    }

    #[test]
    fn a_finished_result_with_no_live_row_is_terminal() {
        let details = json!({
            "mode": "single",
            "results": [{
                "index": 0,
                "agent": "worker",
                "exitCode": 1,
                "error": "child exited 1",
                "usage": { "input": 10, "output": 5, "cacheRead": 0, "cacheWrite": 0 },
            }],
        });
        let run = parse(&details, &json!({ "agent": "worker", "task": "do it" })).expect("a run");
        let child = &run.children[0];
        assert_eq!(child.status, Status::Failed);
        assert_eq!(child.error.as_deref(), Some("child exited 1"));
        assert_eq!(child.tokens, 15);
        assert_eq!(child.task.as_deref(), Some("do it"));
    }

    #[test]
    fn a_stopped_or_detached_child_says_so() {
        let stopped = json!({ "results": [{ "agent": "w", "stopped": true }] });
        let detached = json!({ "results": [{ "agent": "w", "detached": true }] });
        let args = json!({ "agent": "w", "task": "t" });
        assert_eq!(
            parse(&stopped, &args).unwrap().children[0].status,
            Status::Stopped
        );
        assert_eq!(
            parse(&detached, &args).unwrap().children[0].status,
            Status::Detached
        );
    }

    #[test]
    fn parallel_tasks_come_from_the_args_in_launch_order() {
        let details = json!({
            "mode": "parallel",
            "progress": [
                { "index": 0, "agent": "reviewer", "status": "running", "toolCount": 1 },
                { "index": 1, "agent": "scout", "status": "pending" },
            ],
        });
        let args = json!({ "tasks": [
            { "agent": "reviewer", "task": "check correctness" },
            { "agent": "scout", "task": "map the code" },
        ]});
        let run = parse(&details, &args).expect("a run");
        assert_eq!(run.mode, Mode::Parallel);
        assert_eq!(run.children[0].task.as_deref(), Some("check correctness"));
        assert_eq!(run.children[1].task.as_deref(), Some("map the code"));
        assert_eq!(run.children[1].status, Status::Pending);
    }

    #[test]
    fn a_workflow_lists_its_lanes_before_any_reports() {
        let details = json!({
            "mode": "workflow",
            "workflowChildren": {
                "version": 1,
                "workflowState": "running",
                "children": [
                    { "childId": "a", "agent": "scout", "state": "running",
                      "activity": { "currentTool": "grep", "tokens": 300, "toolCount": 2 } },
                    { "childId": "b", "agent": "worker", "state": "pending" },
                ],
            },
        });
        let run = parse(&details, &json!({ "workflow": "./ci.js" })).expect("a run");
        assert_eq!(run.mode, Mode::Workflow);
        assert_eq!(run.children.len(), 2);
        assert_eq!(run.children[0].status, Status::Running);
        assert_eq!(run.children[0].current_tool.as_deref(), Some("grep"));
        assert_eq!(run.children[0].tokens, 300);
        assert_eq!(run.children[1].status, Status::Pending);
    }

    #[test]
    fn a_foreign_or_empty_payload_degrades() {
        // No children at all: the ordinary tool row renders.
        assert!(parse(&json!({ "mode": "single" }), &json!({})).is_none());
        assert!(parse(&json!([]), &json!({})).is_none());
        assert!(parse(&json!("nope"), &json!({})).is_none());
        // A row without an agent is not a child.
        assert!(parse(&json!({ "results": [{ "exitCode": 0 }] }), &json!({})).is_none());
    }

    #[test]
    fn a_long_tool_argument_is_cut_on_characters() {
        let long = "é".repeat(200);
        let details = json!({
            "progress": [{ "agent": "scout", "status": "running", "currentToolArgs": long }],
        });
        let run = parse(&details, &json!({})).expect("a run");
        let args = run.children[0].current_tool_args.as_deref().unwrap();
        assert!(args.ends_with('…'));
        assert_eq!(args.chars().count(), ARGS_LIMIT + 1);
    }

    #[test]
    fn recent_output_keeps_the_last_lines_in_order() {
        let lines: Vec<String> = (1..=9).map(|n| format!("line {n}")).collect();
        let details = json!({
            "progress": [{ "agent": "scout", "status": "running", "recentOutput": lines }],
        });
        let run = parse(&details, &json!({})).expect("a run");
        assert_eq!(
            run.children[0].recent_output,
            ["line 5", "line 6", "line 7", "line 8", "line 9"]
        );
    }

    #[test]
    fn a_live_snapshot_keeps_its_runs_in_order() {
        let text = json!({
            "version": 1,
            "runs": [
                { "id": "run-1", "kind": "subagent", "label": "scout", "state": "running",
                  "activity": { "currentTool": "read", "state": "active" } },
                { "id": "run-2", "kind": "workflow", "label": "review", "state": "queued" },
                { "id": "run-3", "state": "complete" }
            ]
        })
        .to_string();
        let runs = parse_live_status_full(&text)
            .expect("a real snapshot parses")
            .0;
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0].id, "run-1");
        assert_eq!(runs[0].detail.as_deref(), Some("read"));
        assert!(runs[0].is_live());
        assert_eq!(runs[1].kind, "workflow");
        assert_eq!(runs[1].detail, None);
        // A settled run is kept but no longer live; the strip filters it out.
        assert!(!runs[2].is_live());
        assert_eq!(runs[2].label, "");
    }

    #[test]
    fn a_live_activity_state_shows_when_no_tool_runs() {
        let text = json!({
            "version": 1,
            "runs": [{ "id": "run-1", "activity": { "state": "waiting" } }]
        })
        .to_string();
        let runs = parse_live_status_full(&text)
            .expect("a real snapshot parses")
            .0;
        assert_eq!(runs[0].detail.as_deref(), Some("waiting"));
    }

    #[test]
    fn a_detached_receipt_synthesizes_a_card() {
        let session = std::path::Path::new("/s/proj/2026-run.jsonl");
        let run = synthetic_from_receipt(
            "Run fan-out: 1/64 used\nAsync: scout [b68a747d-6e8b]\n",
            Some(session),
        )
        .expect("a run");
        assert_eq!(run.children.len(), 1);
        assert_eq!(run.children[0].id.as_deref(), Some("b68a747d-6e8b"));
        assert_eq!(run.children[0].status, Status::Detached);
        assert_eq!(
            run.children[0].session_file.as_deref(),
            Some("/s/proj/2026-run/b68a747d-6e8b/run-0/session.jsonl")
        );
        assert!(synthetic_from_receipt("no receipt", Some(session)).is_none());
        assert!(synthetic_from_receipt("Async: scout [x]\n", None).is_none());
    }

    #[test]
    fn a_detached_payload_keeps_its_run_id_without_children() {
        // What a detached fan-out reports at the end of its call: the id and
        // nothing else. The card renders from the id once the status arrives.
        let details = json!({
            "mode": "workflow",
            "runId": "9b2938bf-7237",
            "results": []
        });
        let run = parse(&details, &json!({})).expect("a run");
        assert_eq!(run.id.as_deref(), Some("9b2938bf-7237"));
        assert!(run.children.is_empty());
        // Without an id there is nothing to join, so the row stays plain.
        assert!(parse(&json!({ "mode": "workflow" }), &json!({})).is_none());
    }

    #[test]
    fn live_children_become_card_lanes() {
        let text = json!({
            "version": 1,
            "runs": [{
                "id": "wf-1", "kind": "workflow", "label": "scout, scout", "state": "running",
                "children": [
                    { "id": "c-1", "label": "scout", "state": "running" },
                    { "id": "c-2", "label": "scout", "state": "complete" }
                ]
            }]
        })
        .to_string();
        let runs = parse_live_status_full(&text)
            .expect("a real snapshot parses")
            .0;
        assert_eq!(runs[0].children.len(), 2);
        let cards = child_cards(&runs[0], Some(std::path::Path::new("/s/proj/run")));
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].agent, "scout");
        assert_eq!(cards[0].status, Status::Running);
        assert_eq!(cards[1].status, Status::Completed);
        assert_eq!(
            cards[0].session_file.as_deref(),
            Some("/s/proj/run/c-1/run-0/session.jsonl")
        );
        // A single run is its own lane.
        let single = BackgroundRun {
            id: "run-9".into(),
            kind: "subagent".into(),
            label: "worker".into(),
            state: "running".into(),
            detail: None,
            children: Vec::new(),
        };
        let cards = child_cards(&single, None);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].id.as_deref(), Some("run-9"));
        assert_eq!(cards[0].session_file, None);
    }

    #[test]
    fn a_lane_joins_its_label_and_state_from_the_snapshot() {
        let text = json!({
            "version": 1,
            "runs": [{
                "id": "wf-1", "label": "scout, scout", "state": "running",
                "children": [
                    { "id": "c-1", "label": "", "state": "running" },
                    { "id": "c-2", "label": "scout", "state": "complete" }
                ]
            }]
        })
        .to_string();
        let runs = parse_live_status_full(&text)
            .expect("a real snapshot parses")
            .0;
        // An unnamed lane falls back to the run's own label.
        assert_eq!(
            join_lane(&runs, "c-1").as_ref().map(|(label, _)| label),
            Some(&"scout, scout".to_string())
        );
        assert_eq!(
            join_lane(&runs, "c-2").map(|(_, status)| status),
            Some(Status::Completed)
        );
        // A top-level run joins itself.
        assert_eq!(
            join_lane(&runs, "wf-1").map(|(_, status)| status),
            Some(Status::Running)
        );
        assert_eq!(join_lane(&runs, "nope"), None);
    }

    #[test]
    fn snapshot_states_map_to_card_states() {
        assert_eq!(status_from_state("queued"), Status::Pending);
        assert_eq!(status_from_state("running"), Status::Running);
        assert_eq!(status_from_state("complete"), Status::Completed);
        assert_eq!(status_from_state("paused"), Status::Paused);
        assert_eq!(status_from_state("stopped"), Status::Stopped);
        assert_eq!(status_from_state("partial"), Status::Failed);
        assert_eq!(status_from_state("weird"), Status::Failed);
    }

    #[test]
    fn a_detached_receipt_names_its_children() {
        let receipt = "Run fan-out: 1/64 used\nAsync: scout [b68a747d-6e8b]\n\nDetached.\n";
        let session = std::path::Path::new("/sessions/proj/2026-run-id.jsonl");
        let children = receipt_children(receipt, session);
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].0, "scout");
        assert_eq!(
            children[0].1.as_deref(),
            Some(std::path::Path::new(
                "/sessions/proj/2026-run-id/b68a747d-6e8b/run-0/session.jsonl"
            ))
        );
        assert!(receipt_children("no receipt here", session).is_empty());
    }

    #[test]
    fn child_tasks_follow_the_call_shape() {
        assert_eq!(child_tasks(&json!({ "task": "one" })), ["one".to_string()]);
        assert_eq!(
            child_tasks(&json!({ "tasks": [{ "task": "a" }, { "task": "b" }] })),
            ["a".to_string(), "b".to_string()]
        );
        assert!(child_tasks(&json!({})).is_empty());
    }

    #[test]
    fn a_child_transcript_reads_as_what_was_asked_and_done() {
        let transcript = concat!(
            r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"read the auth module"}]}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"thinking","thinking":"hmm"},{"type":"text","text":"Here is what I found."},{"type":"toolCall","name":"read","arguments":{"path":"src/auth.ts"}}]}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"toolResult","content":[{"type":"text","text":"secret contents"}]}}"#,
            "\n",
            "not json\n",
        );
        assert_eq!(
            format_transcript(transcript),
            "> read the auth module\nHere is what I found.\n⎿ read {\"path\":\"src/auth.ts\"}\n"
        );
    }

    #[test]
    fn lane_sessions_live_under_the_sessions_own_directory() {
        // The session file is `<project>/<stem>.jsonl`; the lanes live in
        // the directory of the same name beside it.
        assert_eq!(
            lanes_base(std::path::Path::new("/s/proj/2026-run.jsonl")).as_deref(),
            Some(std::path::Path::new("/s/proj/2026-run"))
        );
    }

    #[test]
    fn a_live_row_with_a_word_we_do_not_knows_still_reads_as_going() {
        let details = json!({
            "mode": "parallel",
            "runId": "r1",
            "progress": [{ "index": 0, "agent": "scout", "status": "vaporising" }]
        });
        let run = parse(&details, &json!({})).expect("a run");
        assert_eq!(run.children[0].status, Status::Running);
        // The same word in a snapshot settles instead of spinning.
        assert_eq!(status_from_state("vaporising"), Status::Failed);
        assert_eq!(status_from_state_known("vaporising"), None);
    }

    #[test]
    fn chain_tasks_are_read_from_where_the_schema_puts_them() {
        let args = json!({
            "options": { "chain": [ { "task": "first" }, { "task": "second" } ] }
        });
        assert_eq!(
            tasks_from_args(&args),
            Some(vec!["first".to_string(), "second".to_string()])
        );
    }

    #[test]
    fn a_snapshot_without_a_numeric_version_is_not_guessed_at() {
        assert!(parse_live_status_full(r#"{ "version": "2", "runs": [] }"#).is_none());
        assert!(parse_live_status_full(r#"{ "runs": [] }"#).is_none());
    }

    #[test]
    fn a_truncated_snapshot_says_so() {
        let full = json!({
            "version": 1,
            "runs": [],
            "omitted": { "runs": 3, "children": 0, "byteLimitExceeded": false }
        })
        .to_string();
        assert!(parse_live_status_full(&full).is_some_and(|(_, truncated)| truncated));
        let whole = json!({ "version": 1, "runs": [] }).to_string();
        assert!(!parse_live_status_full(&whole).is_some_and(|(_, truncated)| truncated));
    }

    #[test]
    fn a_snapshot_of_another_version_is_not_guessed_at() {
        assert!(parse_live_status_full(r#"{"version": 2, "runs": []}"#).is_none());
    }

    #[test]
    fn a_foreign_run_id_never_leaves_the_session_dir() {
        let children = receipt_children(
            "Async: worker [../escape]\nAsync: worker [ok-id]\n",
            std::path::Path::new("/s/proj/run/session.jsonl"),
        );
        assert_eq!(children.len(), 1);
        assert_eq!(
            children[0].1.as_deref(),
            Some(std::path::Path::new(
                "/s/proj/run/session/ok-id/run-0/session.jsonl"
            ))
        );
    }

    #[test]
    fn an_unusable_live_snapshot_is_empty() {
        assert!(parse_live_status_full("not json").is_none());
        assert!(parse_live_status_full("{}").is_none());
        assert!(
            parse_live_status_full(r#"{ "version": 1, "runs": [{ "kind": "subagent" }] }"#)
                .is_some_and(|(runs, _)| runs.is_empty())
        );
    }
}