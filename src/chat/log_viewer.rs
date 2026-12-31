//! One tool call in an overlay: the whole command or its arguments, and the
//! log, live while the command runs and complete once it ends (from the file
//! pi saves when it cuts long output).

use gpui::relative;

use super::*;

pub(super) const LOG_CONTEXT: &str = "ToolLog";
/// The tail of a log file larger than this is shown.
const MAX_FILE_BYTES: u64 = 16 << 20;

/// One lane's formatted text, keyed by its session file and stamped with
/// what the file looked like when it was read. A tick whose file has not
/// changed reuses the entry instead of reading and parsing it again.
type StatCache = std::collections::HashMap<
    std::path::PathBuf,
    (u64, Option<std::time::SystemTime>, String, u64),
>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LogPart {
    /// What the agent asked for.
    Call,
    /// What came back.
    Output,
}

pub(super) struct LogViewer {
    pub row: usize,
    part: LogPart,
    /// The colors of each line of the call.
    line_colors: Vec<Vec<(std::ops::Range<usize>, gpui::Hsla)>>,
    lines: Vec<SharedString>,
    /// The row text the lines were split from; `None` once they come from
    /// the log file.
    source: Option<Arc<str>>,
    /// The whole text shown, for copying.
    text: Arc<str>,
    /// The text shown is a diff, so its lines get diff colors. Decided when
    /// the text changes, not on every frame.
    is_diff: bool,
    loading: bool,
    /// The file held more than the viewer reads.
    cut_bytes: u64,
    /// Per-lane formatted text, so a pane left open on a settled run does
    /// not re-read and re-parse every child session every second.
    stat_cache: Arc<std::sync::Mutex<StatCache>>,
    /// The tool row that launched this pane, for panes whose run has no id
    /// to follow in the live snapshot: the row settles when the runner
    /// returns it, and the header mark follows the row.
    status_row: Option<usize>,
    error: Option<String>,
    /// The text shown is a child's session file, read from the start and
    /// formatted into what was asked, answered and called.
    subagent: bool,
    /// The run's state when a panel opened a child that has no row of its
    /// own; the header's status mark reads this instead of a row's.
    subagent_status: Option<ToolStatus>,
    /// What a story pane is called in its header, over the first child's.
    story_title: Option<String>,
    /// A delegation row's whole story — the tasks, each child's transcript and
    /// what the row delivered back — for copy and open-in-editor. Re-read once
    /// a second while the view stays open; the parts stay as pi reported them.
    full: Option<Arc<str>>,
    /// What a live subagent view re-reads while it stays open.
    full_source: Option<FullSource>,
    /// While set, the refresh keeps a child view at its newest line; the pin
    /// in the header turns it off to read back.
    follow: bool,
    _tick: Task<()>,
    /// The file the output is read from: the tool's log, or a child's session.
    file: Option<std::path::PathBuf>,
    list: ListState,
    focus: FocusHandle,
    _load: Task<()>,
}

impl LogViewer {
    /// The lines follow the interface scale, and the list keeps the heights
    /// it measured, those of the lines out of view too: after a settings
    /// change they are measured again, like the rows of the chat.
    pub(super) fn remeasure(&self) {
        self.list.reset(self.lines.len());
    }
}

impl ChatView {
    pub(super) fn open_log(
        &mut self,
        row: usize,
        part: LogPart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Row::Tool {
            name, status, log, call, subagent, ..
        }) = self.rows.get(row)
        else {
            return;
        };
        // Cloned up front: the row stays borrowed for the whole open.
        let is_delegation = crate::subagents::is_subagent_tool(name);
        let subagent_run = subagent.clone();
        let full_args = call.args.clone();
        let full_receipt = log.text.clone();
        let load_file =
            part == LogPart::Output && *status != ToolStatus::Running && log.file.is_some();
        let (text, line_colors) = match part {
            LogPart::Call => (
                call.text.clone(),
                crate::highlight::highlight_uncached(
                    &call.text,
                    call.language.as_deref(),
                    &cx.theme().colors.syntax,
                )
                .map(|colors| colors_by_line(&call.text, &colors))
                .unwrap_or_default(),
            ),
            LogPart::Output => (Arc::from(""), Vec::new()),
        };
        let lines: Vec<SharedString> = text
            .lines()
            .map(|line| SharedString::from(line.to_string()))
            .collect();
        // A log is read from its end, a call from its start.
        let alignment = match part {
            LogPart::Call => ListAlignment::Top,
            LogPart::Output => ListAlignment::Bottom,
        };
        let focus = cx.focus_handle();
        window.focus(&focus);
        self.log_viewer = Some(LogViewer {
            row,
            part,
            line_colors,
            list: ListState::new(lines.len(), alignment, px(400.)),
            lines,
            source: None,
            text,
            is_diff: false,
            loading: false,
            cut_bytes: 0,
            stat_cache: Arc::new(std::sync::Mutex::new(StatCache::new())),
            status_row: None,
            error: None,
            subagent: false,
            subagent_status: None,
            story_title: None,
            full: None,
            full_source: None,
            follow: false,
            file: log.file.clone(),
            focus,
            _load: Task::ready(()),
            _tick: Task::ready(()),
        });
        self.sync_log_viewer();
        if load_file {
            self.load_log_file(cx);
        }
        if is_delegation {
            // A card row knows its children from the payload; a detached row
            // only has the receipt, which names them by run id.
            let children = match subagent_run.as_ref() {
                Some(run) => run
                    .children
                    .iter()
                    .map(|child| {
                        (
                            child.agent.clone(),
                            child
                                .session_file
                                .as_deref()
                                .map(std::path::PathBuf::from),
                        )
                    })
                    .collect(),
                None => self
                    .session_file
                    .as_deref()
                    .map(|session| subagents::receipt_children(&full_receipt, session))
                    .unwrap_or_default(),
            };
            if let Some(viewer) = self.log_viewer.as_mut() {
                viewer.full_source = Some(FullSource {
                    children,
                    tasks: subagents::child_tasks(&full_args),
                    receipt: full_receipt.clone(),
                    body: false,
                    status_key: None,
                });
            }
            self.start_subagent_tick(cx);
        }
        cx.notify();
    }

    /// Keeps an open subagent view in step with its children's sessions: the
    /// first read lands at once, then once a second while the view stays open,
    /// and the loop ends when the view closes or another one takes its place.
    fn start_subagent_tick(&mut self, cx: &mut Context<Self>) {
        self.subagent_tick += 1;
        let tick_gen = self.subagent_tick;
        let Some(viewer) = self.log_viewer.as_mut() else {
            return;
        };
        viewer._tick = cx.spawn(async move |this, cx| {
            loop {
                let Some((source, cache)) = this
                    .update(cx, |this, _| {
                        // The view is still open on its story while it holds
                        // a source; a child view and a delegation row both do.
                        if this.subagent_tick != tick_gen
                            || this
                                .log_viewer
                                .as_ref()
                                .and_then(|v| v.full_source.as_ref())
                                .is_none()
                        {
                            return None;
                        }
                        this.log_viewer.as_ref().and_then(|v| {
                            Some((v.full_source.clone()?, v.stat_cache.clone()))
                        })
                    })
                    .ok()
                    .flatten()
                else {
                    return;
                };
                let text = cx
                    .background_spawn(async move {
                        subagent_full_text(
                            &source.children,
                            &source.tasks,
                            &source.receipt,
                            &cache,
                        )
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    // The generation guard again: a read that outlived its
                    // pane must not land on the next one's lines.
                    if this.subagent_tick != tick_gen {
                        return;
                    }
                    let Some(viewer) = this
                        .log_viewer
                        .as_mut()
                        .filter(|v| v.full_source.is_some())
                    else {
                        return;
                    };
                    // A file load still in flight owns the loading flag;
                    // the tick's composition must not drop its note.
                    if viewer.file.is_none() {
                        viewer.loading = false;
                    }
                    // The header mark follows the run: a child opened as
                    // running settles with it, a story follows its lanes.
                    if let Some((run_id, child_id)) = source.status_key.clone() {
                        let run = this
                            .subagent_runs
                            .iter()
                            .find(|run| run.id == run_id);
                        let status = match (run, child_id.as_deref()) {
                            (Some(run), Some(child_id)) => run
                                .children
                                .iter()
                                .find(|child| child.id == child_id)
                                .map(|child| {
                                    crate::subagents::status_from_state(&child.state)
                                }),
                            (Some(run), None) if run.children.is_empty() => {
                                Some(crate::subagents::status_from_state(&run.state))
                            }
                            (Some(run), None) => {
                                let live = run.children.iter().any(|child| {
                                    let status =
                                        crate::subagents::status_from_state(&child.state);
                                    status.is_live()
                                        || status == crate::subagents::Status::Paused
                                        || status == crate::subagents::Status::Detached
                                });
                                if live {
                                    Some(crate::subagents::Status::Running)
                                } else if run.children.iter().any(|child| {
                                    matches!(
                                        crate::subagents::status_from_state(&child.state),
                                        crate::subagents::Status::Failed
                                            | crate::subagents::Status::Stopped
                                    )
                                }) {
                                    Some(crate::subagents::Status::Failed)
                                } else {
                                    Some(crate::subagents::Status::Completed)
                                }
                            }
                            _ => None,
                        };
                        if let Some(status) = status {
                            viewer.subagent_status = Some(tool_status_for(status));
                        } else if viewer.subagent_status == Some(ToolStatus::Running) {
                            // The run left the snapshot: whatever was
                            // spinning ended as far as the runner is
                            // concerned, so the mark settles with it.
                            viewer.subagent_status = Some(ToolStatus::Done);
                        }
                    } else if let Some(row) = viewer.status_row
                        && let Some(Row::Tool { status: row_status, .. }) = this.rows.get(row)
                    {
                        // No run id to follow: the tool row that launched
                        // this pane is what settles when the runner
                        // returns it, so the mark follows the row.
                        viewer.subagent_status = Some(*row_status);
                    }
                    // A settled pane over a large transcript would
                    // otherwise rebuild every line and re-splice the list
                    // every second forever: the cache skips the read, this
                    // skips the composition when nothing changed.
                    if source.body && viewer.full.as_deref() != Some(text.as_str()) {
                        let lines: Vec<SharedString> = text
                            .lines()
                            .map(|line| SharedString::from(line.to_string()))
                            .collect();
                        // Appended lines keep the scroll position; a rewritten
                        // view starts over at the top.
                        let previous = viewer.lines.len();
                        let appended = lines.len() >= previous
                            && previous > 0
                            && lines[..previous - 1] == viewer.lines[..previous - 1];
                        if appended {
                            viewer
                                .list
                                .splice(previous - 1..previous, lines.len() - previous + 1);
                        } else {
                            viewer.list.reset(lines.len());
                        }
                        viewer.lines = lines;
                        viewer.text = Arc::from(text.as_str());
                        if viewer.follow {
                            viewer
                                .list
                                .scroll_to_reveal_item(viewer.lines.len().saturating_sub(1));
                        }
                    }
                    viewer.full = Some(Arc::from(text.as_str()));
                    cx.notify();
                });
                cx.background_executor().timer(Duration::from_secs(1)).await;
            }
        });
    }

    /// A child's session file as the transcript: read from the start, not the
    /// end, and formatted into what was asked, answered and called.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_subagent_log(
        &mut self,
        row: usize,
        agent: String,
        file: std::path::PathBuf,
        status: Option<ToolStatus>,
        status_key: Option<(String, Option<String>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_subagent_story(
            vec![(agent, Some(file))],
            Vec::new(),
            None,
            status,
            status_key,
            row,
            window,
            cx,
        );
    }

    /// A whole story in one pane: several sessions in order, each under its
    /// own header. The run panel's parent button opens a fan-out this way,
    /// because a fan-out's story is its lanes.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn open_subagent_story(
        &mut self,
        children: Vec<(String, Option<std::path::PathBuf>)>,
        tasks: Vec<String>,
        title: Option<String>,
        status: Option<ToolStatus>,
        status_key: Option<(String, Option<String>)>,
        highlight: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if highlight != usize::MAX {
            self.card_highlight = Some(highlight);
        }
        let focus = cx.focus_handle();
        window.focus(&focus);
        self.log_viewer = Some(LogViewer {
            row: usize::MAX,
            part: LogPart::Output,
            line_colors: Vec::new(),
            list: ListState::new(0, ListAlignment::Top, px(400.)),
            lines: Vec::new(),
            source: None,
            text: Arc::from(""),
            is_diff: false,
            loading: true,
            cut_bytes: 0,
            stat_cache: Arc::new(std::sync::Mutex::new(StatCache::new())),
            status_row: (highlight != usize::MAX).then_some(highlight),
            error: None,
            subagent: true,
            subagent_status: status,
            story_title: title,
            follow: true,
            full: None,
            full_source: Some(FullSource {
                children,
                tasks,
                receipt: Arc::from(""),
                body: true,
                status_key,
            }),
            file: None,
            focus,
            _load: Task::ready(()),
            _tick: Task::ready(()),
        });
        self.start_subagent_tick(cx);
        cx.notify();
    }

    pub(super) fn close_log(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.log_viewer.take().is_some() {
            self.card_highlight = None;
            window.focus(&self.composer.read(cx).focus_handle(cx));
            cx.notify();
        }
    }

    pub(super) fn log_close(&mut self, _: &LogClose, window: &mut Window, cx: &mut Context<Self>) {
        self.close_log(window, cx);
    }

    /// Takes the row's latest output, unless the full file is shown.
    fn sync_log_viewer(&mut self) {
        let Some(viewer) = &mut self.log_viewer else {
            return;
        };
        // The tool row's own log must never overwrite a child's view: the
        // tick rewrites that pane from the child's session every second.
        if viewer.subagent {
            return;
        }
        let Some(Row::Tool { name, log, .. }) = self.rows.get(viewer.row) else {
            return;
        };
        if viewer.part == LogPart::Call
            || viewer.loading
            || (viewer.source.is_none() && !viewer.lines.is_empty())
            || viewer
                .source
                .as_ref()
                .is_some_and(|source| Arc::ptr_eq(source, &log.text))
        {
            return;
        }
        let lines: Vec<SharedString> = log
            .text
            .lines()
            .map(|line| SharedString::from(line.to_string()))
            .collect();
        let previous = viewer.lines.len();
        // Appended lines keep the scroll position; a moved window (pi sends
        // only the newest lines of a long run) starts over at the bottom.
        let appended = lines.len() >= previous
            && previous > 0
            && lines[..previous - 1] == viewer.lines[..previous - 1];
        if appended {
            viewer
                .list
                .splice(previous - 1..previous, lines.len() - previous + 1);
        } else {
            viewer.list.reset(lines.len());
        }
        viewer.lines = lines;
        viewer.is_diff = crate::highlight::looks_like_diff(&log.text, name == "edit");
        viewer.text = log.text.clone();
        viewer.source = Some(log.text.clone());
    }

    /// Reads the complete output pi saved, in the background.
    pub(super) fn load_log_file(&mut self, cx: &mut Context<Self>) {
        let Some(viewer) = &mut self.log_viewer else {
            return;
        };
        let Some(Row::Tool { name, .. }) = self.rows.get(viewer.row) else {
            return;
        };
        let Some(file) = viewer.file.clone() else {
            return;
        };
        let is_edit = name == "edit";
        viewer.loading = true;
        let row = viewer.row;
        let read = cx.background_spawn(async move { read_tail(&file) });
        viewer._load = cx.spawn(async move |this, cx| {
            let result = read.await;
            this.update(cx, |this, cx| {
                let Some(viewer) = this.log_viewer.as_mut().filter(|viewer| viewer.row == row)
                else {
                    return;
                };
                viewer.loading = false;
                match result {
                    Ok((text, cut_bytes)) => {
                        viewer.lines = text
                            .lines()
                            .map(|line| SharedString::from(line.to_string()))
                            .collect();
                        viewer.list.reset(viewer.lines.len());
                        viewer.is_diff = crate::highlight::looks_like_diff(&text, is_edit);
                        viewer.text = Arc::from(text);
                        viewer.source = None;
                        viewer.cut_bytes = cut_bytes;
                    }
                    // Cleaned up temp files: the row's own output stays.
                    Err(error) => viewer.error = Some(error),
                }
                cx.notify();
            })
            .ok();
        });
    }

    pub(super) fn render_log_viewer(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        // Only a viewer the event is for may consume it: a subagent pane
        // open on its own story must not swallow a tool row's finish.
        if self
            .log_finished
            .as_ref()
            .is_some_and(|row| {
                self.log_viewer.as_ref().is_some_and(|viewer| {
                    viewer.row == *row && viewer.part == LogPart::Output
                })
            })
            && self.log_finished.take().is_some()
        {
            self.load_log_file(cx);
        }
        self.sync_log_viewer();
        let viewer = self.log_viewer.as_ref()?;
        let subagent_view = viewer.subagent;
        let follow = viewer.follow;
        // A run panel opens a child with no row of its own to point at; the
        // header then says what it was told, and the state comes from the
        // card that launched it. A non-subagent viewer with a missing row
        // still hides, as before.
        let (name, detail, call, status, log) = match self.rows.get(viewer.row) {
            Some(Row::Tool {
                name,
                detail,
                call,
                status,
                log,
                ..
            }) => (name.clone(), detail.clone(), call.clone(), *status, log.clone()),
            _ if viewer.subagent => (
                viewer
                    .story_title
                    .clone()
                    .or_else(|| {
                        viewer
                            .full_source
                            .as_ref()
                            .and_then(|source| source.children.first().map(|(agent, _)| agent.clone()))
                    })
                    .unwrap_or_default(),
                String::new(),
                ToolCall {
                    text: Arc::from(""),
                    preview: SharedString::from(""),
                    language: None,
                    args: serde_json::Value::Null,
                },
                viewer.subagent_status.unwrap_or(ToolStatus::Done),
                ToolLog {
                    text: Arc::from(""),
                    file: None,
                    started: None,
                    duration_ms: None,
                },
            ),
            _ => return None,
        };
        let colors = cx.theme().colors.clone();
        let running = status == ToolStatus::Running;
        let row = viewer.row;
        let part = viewer.part;
        let subagent = viewer.subagent;
        let parts = (!call.text.is_empty() && !subagent).then(|| {
            h_flex().flex_none().gap(px(2.)).children(
                [
                    (LogPart::Call, t!("log-call")),
                    (LogPart::Output, t!("log-output")),
                ]
                .map(|(other, label)| {
                    let selected = other == part;
                    div()
                        .id(ElementId::Name(format!("log-part:{label}").into()))
                        .px(px(8.))
                        .py(px(2.))
                        .rounded(px(5.))
                        .cursor_pointer()
                        .when(selected, |this| this.bg(colors.ghost_element_selected))
                        .when(!selected, |this| {
                            this.hover(|style| style.bg(colors.ghost_element_hover))
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_log(row, other, window, cx)
                        }))
                        .child(Label::new(label).size(LabelSize::Small).color(if selected {
                            Color::Default
                        } else {
                            Color::Muted
                        }))
                }),
            )
        });

        // A child's transcript says how long it is and nothing of the tool's
        // own state: the child outlives the receipt row it was opened from.
        let mut facts = if subagent {
            Vec::new()
        } else {
            vec![match status {
                ToolStatus::Running => "running".to_string(),
                ToolStatus::Done => "done".to_string(),
                ToolStatus::Failed => "failed".to_string(),
            }]
        };
        if !subagent {
            match (running, log.started, log.duration_ms) {
                (true, Some(started), _) => {
                    facts.push(t!("duration-s", seconds = started.elapsed().as_secs()))
                }
                (false, _, Some(ms)) => facts.push(format_duration(ms)),
                _ => {}
            }
        }
        facts.push(t!("log-lines", count = viewer.lines.len()));

        // Where the text shown comes from, when it is not everything.
        let note = if subagent {
            if viewer.loading {
                Some(t!("log-loading"))
            } else {
                viewer.error.as_ref().map(|error| t!("log-file-gone", error = error))
            }
        } else if part == LogPart::Call {
            None
        } else if viewer.loading {
            Some(t!("log-loading"))
        } else if let Some(error) = &viewer.error {
            Some(t!("log-file-gone", error = error))
        } else if viewer.cut_bytes > 0 {
            Some(t!(
                "log-showing-the-end",
                megabytes = viewer.cut_bytes >> 20
            ))
        } else if running && log.file.is_some() {
            Some(t!("log-live").to_string())
        } else if !running && viewer.source.is_some() && log.text.contains("Full output: ") {
            Some(t!("log-cut-and-gone"))
        } else {
            None
        };

        let body = if viewer.lines.is_empty() {
            h_flex()
                .flex_1()
                .justify_center()
                .py(px(40.))
                .child(
                    Label::new(if running {
                        t!("log-no-output-yet")
                    } else {
                        t!("log-no-output")
                    })
                    .size(LabelSize::Small)
                    .color(Color::Placeholder),
                )
                .into_any_element()
        } else {
            let font = crate::settings::Settings::get(cx)
                .buffer_font_family
                .clone();
            let is_diff = viewer.is_diff;
            let scrollbar = Scrollbar::new("log-scrollbar", viewer.list.clone());
            let lines = list(
                viewer.list.clone(),
                cx.processor(move |this, index: usize, _, cx| {
                    let Some(line) = this
                        .log_viewer
                        .as_ref()
                        .and_then(|viewer| viewer.lines.get(index))
                    else {
                        return div().into_any_element();
                    };
                    let diff_style = is_diff
                        .then(|| crate::highlight::diff_line_style(line, &cx.theme().colors))
                        .flatten();
                    let text = if line.is_empty() {
                        SharedString::new_static(" ")
                    } else {
                        line.clone()
                    };
                    let spans = diff_style
                        .map(|(color, _)| {
                            vec![(
                                0..text.len(),
                                crate::selectable::SpanStyle {
                                    color: Some(color),
                                    ..Default::default()
                                },
                            )]
                        })
                        .or_else(|| {
                            let colors = this.log_viewer.as_ref()?.line_colors.get(index)?;
                            Some(highlight_spans(colors))
                        })
                        .unwrap_or_default();
                    div()
                        .px(px(14.))
                        .when_some(diff_style.and_then(|(_, bg)| bg), |this, bg| this.bg(bg))
                        .child(
                            SelectableText::new(
                                SharedString::from(format!("log:{row}:{index}")),
                                text,
                                &this.selection,
                            )
                            .spans(spans)
                            .size(LabelSize::XSmall)
                            .monospace(),
                        )
                        .into_any_element()
                }),
            )
            .font_family(font)
            .size_full()
            .py(px(8.));
            div()
                .relative()
                .flex_1()
                .min_h(px(0.))
                .child(lines)
                .child(scrollbar)
                .into_any_element()
        };

        // A delegation row copies and opens as its whole story, not one part.
        let copy_text = viewer
            .full
            .clone()
            .unwrap_or_else(|| viewer.text.clone());
        // Until the first composition lands, a story pane holds only the
        // receipt: the buttons wait instead of handing over half a story.
        let composing =
            viewer.subagent && viewer.full_source.is_some() && viewer.full.is_none();
        let file = log
            .file
            .clone()
            .filter(|_| {
                part == LogPart::Output
                    && viewer.source.is_none()
                    && !viewer.subagent
                    // A pane with a composed story opens the story in the
                    // editor, like its copy button, not the raw receipt.
                    && viewer.full_source.is_none()
            });
        let editor_text = copy_text.clone();
        Some(
            div()
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .bottom_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(gpui::black().opacity(0.45))
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.close_log(window, cx)),
                )
                .child(
                    v_flex()
                        .key_context(LOG_CONTEXT)
                        .track_focus(&viewer.focus)
                        .w(px(980.))
                        .max_w(relative(0.94))
                        .h(relative(0.86))
                        .rounded(px(10.))
                        .border_1()
                        .border_color(colors.border)
                        .bg(colors.editor_background)
                        .shadow_lg()
                        .overflow_hidden()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            h_flex()
                                .flex_none()
                                .gap(px(8.))
                                .px(px(14.))
                                .py(px(8.))
                                .border_b_1()
                                .border_color(colors.border_variant)
                                .bg(colors.panel_background)
                                .child(match status {
                                    ToolStatus::Running => Spinner::new()
                                        .size(IconSize::XSmall)
                                        .color(Color::Accent)
                                        .into_any_element(),
                                    ToolStatus::Done => Icon::new(IconName::Check)
                                        .size(IconSize::XSmall)
                                        .color(Color::Success)
                                        .into_any_element(),
                                    ToolStatus::Failed => Icon::new(IconName::Close)
                                        .size(IconSize::XSmall)
                                        .color(Color::Error)
                                        .into_any_element(),
                                })
                                .child(Label::new(name.clone()).weight(FontWeight::MEDIUM))
                                .child(
                                    div().flex_1().min_w(px(0.)).child(
                                        Label::new(attachments::display_text(&detail))
                                            .size(LabelSize::Small)
                                            .color(Color::Muted)
                                            .monospace()
                                            .truncate(),
                                    ),
                                )
                                .children(parts)
                                .child(
                                    Label::new(facts.join(" · "))
                                        .size(LabelSize::XSmall)
                                        .color(Color::Placeholder),
                                )
                                .children(subagent_view.then(|| {
                                    IconButton::new("log-follow", IconName::ArrowDown)
                                        .size(ButtonSize::Compact)
                                        .icon_size(IconSize::XSmall)
                                        .icon_color(if follow {
                                            Color::Accent
                                        } else {
                                            Color::Muted
                                        })
                                        .tooltip(Tooltip::text(t!("log-follow-toggle")))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(viewer) = this.log_viewer.as_mut() {
                                                viewer.follow = !viewer.follow;
                                            }
                                            cx.notify();
                                        }))
                                }))
                                .child(
                                    IconButton::new("log-copy", IconName::Copy)
                                        .size(ButtonSize::Compact)
                                        .icon_size(IconSize::XSmall)
                                        .disabled(composing)
                                        .tooltip(Tooltip::text(match part {
                                            LogPart::Call => t!("log-copy-the-call"),
                                            LogPart::Output => t!("log-copy-the-log"),
                                        }))
                                        .on_click(move |_, _, cx| {
                                            crate::platform::write_clipboard(
                                                cx,
                                                copy_text.to_string(),
                                            )
                                        }),
                                )
                                .child(
                                    IconButton::new("log-open", IconName::File)
                                        .size(ButtonSize::Compact)
                                        .icon_size(IconSize::XSmall)
                                        .disabled(composing)
                                        .tooltip(Tooltip::text(t!("log-open-in-editor")))
                                        .on_click(move |_, _, _| {
                                            open_log_in_editor(file.as_deref(), &editor_text)
                                        }),
                                )
                                .child(
                                    IconButton::new("log-close", IconName::Close)
                                        .size(ButtonSize::Compact)
                                        .icon_size(IconSize::XSmall)
                                        .tooltip(Tooltip::with_keys(t!("log-close"), "Esc"))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.close_log(window, cx)
                                        })),
                                ),
                        )
                        .children(note.map(|note| {
                            h_flex()
                                .flex_none()
                                .gap(px(6.))
                                .px(px(14.))
                                .py(px(5.))
                                .border_b_1()
                                .border_color(colors.border_variant)
                                .child(
                                    Icon::new(IconName::Info)
                                        .size(IconSize::XSmall)
                                        .color(Color::Muted),
                                )
                                .child(Label::new(note).size(LabelSize::XSmall).color(Color::Muted))
                        }))
                        .child(body),
                )
                .into_any_element(),
        )
    }
}

/// What a live subagent view re-reads while it stays open: its children's
/// sessions, the tasks the row asked for, and the receipt closing the story.
#[derive(Clone)]
struct FullSource {
    children: Vec<(String, Option<std::path::PathBuf>)>,
    tasks: Vec<String>,
    receipt: Arc<str>,
    /// The body shows the combined text (a child's own view), not only the
    /// copy (a delegation row's parts).
    body: bool,
    /// Which live run (and which lane of it, when one) this pane tells the
    /// header mark to follow; the tick refreshes the mark from it.
    status_key: Option<(String, Option<String>)>,
}

/// The delegation row's whole story: each child's section — the task standing
/// in when the child's session cannot carry it yet, its transcript when it can
/// — then the receipt closing the story.
fn subagent_full_text(
    children: &[(String, Option<std::path::PathBuf>)],
    tasks: &[String],
    receipt: &str,
    cache: &std::sync::Mutex<StatCache>,
) -> String {
    let mut out = String::new();
    if children.is_empty() {
        // A receipt without children names nothing; the tasks are the only
        // part of the story the row still holds.
        for task in tasks {
            if !task.is_empty() {
                out.push_str(&format!("> {task}\n"));
            }
        }
        out.push('\n');
    }
    for (index, (agent, file)) in children.iter().enumerate() {
        out.push_str(&format!("== {agent} ==\n"));
        let mut transcript = String::new();
        let mut cut = 0;
        if let Some(file) = file {
            // A lane whose file has not grown or changed since the last
            // tick is not read and parsed again: its formatted text is in
            // the cache under the stamp it was read at.
            let stamp = crate::place::metadata(file)
                .ok()
                .map(|meta| (meta.len, meta.modified));
            let cached = {
                let cache = cache.lock().unwrap_or_else(|error| error.into_inner());
                stamp.is_some_and(|(len, modified)| {
                    cache.get(file).is_some_and(|(c_len, c_modified, _, _)| {
                        *c_len == len && *c_modified == modified
                    })
                })
                .then(|| cache.get(file).cloned())
                .flatten()
            };
            match (cached, stamp) {
                (Some((_, _, cached_text, cached_cut)), _) => {
                    transcript = cached_text;
                    cut = cached_cut;
                }
                _ => match read_head(file) {
                    Ok((text, head_cut)) => {
                        cut = head_cut;
                        transcript = crate::subagents::format_transcript(&text);
                        if let Some((len, modified)) = stamp {
                            cache
                                .lock()
                                .unwrap_or_else(|error| error.into_inner())
                                .insert(file.to_path_buf(), (len, modified, transcript.clone(), cut));
                        }
                    }
                    // A missing or unreadable session must not pass for an
                    // empty child: say so in the pane.
                    Err(error) => {
                        out.push_str(&format!("{}\n", t!("log-child-gone", error = error)));
                    }
                },
            }
        }
        // The child's own session opens with the task it was given, so the
        // call's copy of it would only repeat it; it stands in when the
        // session is not there (yet). The pairing is positional: the receipt
        // names the lanes, and its line order is all that ties a task to a
        // lane — see `receipt_children` for the assumption.
        if transcript.is_empty()
            && let Some(task) = tasks.get(index)
            && !task.is_empty()
        {
            out.push_str(&format!("> {task}\n"));
        }
        out.push_str(&transcript);
        if cut > 0 {
            // The head is all that fits; say so rather than let the pane
            // pass its opening lines for a whole session.
            out.push_str(&format!("{}\n", t!("log-cut-head", megabytes = cut >> 20)));
        }
        out.push('\n');
    }
    out.push_str(receipt);
    out
}

/// Reads a file from its start, up to what the viewer shows.
fn read_head(path: &Path) -> Result<(String, u64), String> {
    let size = crate::place::metadata(path)
        .map_err(|error| error.to_string())?
        .len;
    let bytes =
        crate::place::read_from(path, 0, MAX_FILE_BYTES).map_err(|error| error.to_string())?;
    let cut = size.saturating_sub(bytes.len() as u64);
    Ok((String::from_utf8_lossy(&bytes).into_owned(), cut))
}

/// The file, or its last `MAX_FILE_BYTES` and how many bytes came before.
fn read_tail(path: &Path) -> Result<(String, u64), String> {
    let size = crate::place::metadata(path)
        .map_err(|error| error.to_string())?
        .len;
    let skip = size.saturating_sub(MAX_FILE_BYTES);
    let bytes =
        crate::place::read_from(path, skip, MAX_FILE_BYTES).map_err(|error| error.to_string())?;
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    // Start at a whole line when the head was skipped.
    if skip > 0
        && let Some(newline) = text.find('\n')
    {
        text.drain(..=newline);
    }
    Ok((text, skip))
}

/// The log file itself, or the text in one stable file of the app's cache:
/// editors take a path, and a timestamp per click would litter the temp dir.
fn open_log_in_editor(file: Option<&Path>, text: &str) {
    if let Some(file) = file.filter(|file| !crate::remote_path::is_remote(file)) {
        crate::platform::open_in_editor(file);
        return;
    }
    let path = crate::sessions::app_cache_directory()
        .unwrap_or_else(std::env::temp_dir)
        .join("pi-gpui-transcript.log");
    if let Some(dir) = path.parent()
        && std::fs::create_dir_all(dir).is_err()
    {
        eprintln!("pi-gpui: could not create {}", dir.display());
        return;
    }
    match std::fs::write(&path, text) {
        Ok(()) => crate::platform::open_in_editor(&path),
        Err(error) => eprintln!("pi-gpui: could not write {}: {error}", path.display()),
    }
}

/// Splits the colors of a text into those of its lines, as `str::lines` cuts
/// them.
fn colors_by_line(
    text: &str,
    colors: &[(std::ops::Range<usize>, gpui::Hsla)],
) -> Vec<Vec<(std::ops::Range<usize>, gpui::Hsla)>> {
    let mut start = 0;
    let mut next = 0;
    text.split_inclusive('\n')
        .map(|line| {
            let end = start + line.trim_end_matches(['\r', '\n']).len();
            let mut of_line = Vec::new();
            while let Some((range, color)) = colors.get(next).filter(|(range, _)| range.start < end)
            {
                let cut = range.start.max(start) - start..range.end.min(end) - start;
                if !cut.is_empty() {
                    of_line.push((cut, *color));
                }
                // A color that goes on is looked at again on the next line.
                if range.end > end {
                    break;
                }
                next += 1;
            }
            start += line.len();
            while colors
                .get(next)
                .is_some_and(|(range, _)| range.end <= start)
            {
                next += 1;
            }
            of_line
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_full_story_carries_each_child_and_the_receipt() {
        let dir = std::env::temp_dir().join(format!("pi-gpui-full-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let child = dir.join("session.jsonl");
        std::fs::write(
            &child,
            r#"{"message":{"role":"user","content":[{"type":"text","text":"do it"}]}}"#,
        )
        .unwrap();
        let cache = std::sync::Mutex::new(StatCache::new());
        let text = subagent_full_text(
            &[("scout".into(), Some(child.clone()))],
            &["do it".to_string()],
            "receipt",
            &cache,
        );
        // The child's session carries the task itself, so the call's copy is
        // not repeated; the receipt still closes the story.
        assert!(text.starts_with("== scout ==\n"));
        assert_eq!(text.matches("> do it").count(), 1);
        assert!(text.ends_with("receipt"));
        // Without a readable session, the pane says the session is gone and
        // the task stands in, once.
        let missing = subagent_full_text(
            &[("scout".into(), Some(dir.join("gone.jsonl")))],
            &["do it".to_string()],
            "",
            &cache,
        );
        let Err(error) = read_head(&dir.join("gone.jsonl")) else {
            panic!("the gone session reads?");
        };
        assert_eq!(
            missing,
            format!(
                "== scout ==\n{}\n> do it\n\n",
                t!("log-child-gone", error = error)
            )
        );
        // A receipt without children falls back to the tasks alone.
        assert_eq!(
            subagent_full_text(&[], &["do it".to_string()], "receipt", &cache),
            "> do it\n\nreceipt"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_lane_is_read_again_only_when_its_file_changes() {
        let dir = std::env::temp_dir().join(format!("pi-gpui-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let child = dir.join("session.jsonl");
        std::fs::write(
            &child,
            r#"{"message":{"role":"user","content":[{"type":"text","text":"do it"}]}}"#,
        )
        .unwrap();
        let cache = std::sync::Mutex::new(StatCache::new());
        let children = [("scout".to_string(), Some(child.clone()))];
        let first = subagent_full_text(&children, &[], "", &cache);
        assert!(first.contains("do it"));
        // The read left its stamp behind, so the next tick can reuse it.
        assert!(cache.lock().unwrap().contains_key(&child));
        // A grown file is read again; the stale text does not survive.
        std::fs::write(
            &child,
            r#"{"message":{"role":"user","content":[{"type":"text","text":"done now"}]}}"#,
        )
        .unwrap();
        let second = subagent_full_text(&children, &[], "", &cache);
        assert!(second.contains("done now"));
        assert!(!second.contains("do it"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
