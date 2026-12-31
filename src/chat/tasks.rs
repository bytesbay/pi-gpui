//! Background tasks in the chat (see `crate::tasks`): a line for each in the
//! row of the tool call that started it, the ones that still run above the
//! message field, and the panel with all of them.

use super::task_viewer::TaskViewer;
use super::*;
use crate::tasks::{ActionKind, Task, TaskAction, TaskList, TaskState};

pub(super) const MESSAGE_CONTEXT: &str = "TaskMessage";

/// Where a task is drawn. The same one can be in several places at once.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    Row,
    Strip,
    Panel,
}

/// Tasks are known by their source, the end of its status key, and their id.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct TaskKey {
    pub source: String,
    pub id: String,
}

/// What pi was asked to do with tasks, until it answered.
pub(super) struct TaskOrder {
    /// Of the RPC request.
    request: String,
    task: TaskKey,
    action: String,
}

/// The field for a message to a task. The message field of the session, with
/// its draft, is another one.
pub(super) struct TaskMessage {
    task: TaskKey,
    title: String,
    action: TaskAction,
    input: Entity<TextInput>,
}

impl ChatView {
    /// A `setStatus` of [`crate::tasks::STATUS_KEY`]; without a text the
    /// source takes its tasks back.
    pub(super) fn apply_tasks(
        &mut self,
        source: &str,
        text: Option<&str>,
        changed: &mut Vec<usize>,
        cx: &mut Context<Self>,
    ) {
        let list = match text {
            None => None,
            // A broken report says nothing about the tasks: the last one stays.
            Some(text) => match TaskList::parse(text) {
                Some(list) => Some(list),
                None => {
                    eprintln!("pi-gpui: tasks of {source}: not a report");
                    return;
                }
            },
        };
        if self.task_lists.get(source) == list.as_ref() {
            return;
        }
        // Rows of the calls get another height, also those that lose theirs.
        changed.extend(self.rows_with_tasks());
        match list {
            Some(list) => self.task_lists.insert(source.to_string(), list),
            None => self.task_lists.remove(source),
        };
        changed.extend(self.rows_with_tasks());
        changed.sort_unstable();
        changed.dedup();
        cx.emit(ChatEvent::TasksChanged);
        cx.notify();
    }

    /// pi ended or starts over: what it told about tasks is out of date.
    pub(super) fn forget_tasks(&mut self, cx: &mut Context<Self>) {
        self.task_orders.clear();
        if self.task_lists.is_empty() {
            return;
        }
        let rows = self.rows_with_tasks();
        self.task_lists.clear();
        for row in rows {
            remeasure_chat_row(&self.list_state, row);
        }
        cx.emit(ChatEvent::TasksChanged);
    }

    fn rows_with_tasks(&self) -> Vec<usize> {
        self.task_lists
            .values()
            .flat_map(|list| &list.tasks)
            .filter_map(|task| self.tool_rows.get(task.call_id.as_ref()?).copied())
            .collect()
    }

    /// Whether anything reports tasks here, also when there are none now.
    pub fn has_task_source(&self) -> bool {
        !self.task_lists.is_empty()
    }

    pub fn live_tasks(&self) -> usize {
        self.all_tasks()
            .filter(|(_, task)| task.state.is_live())
            .count()
    }

    fn all_tasks(&self) -> impl Iterator<Item = (&String, &Task)> {
        self.task_lists
            .iter()
            .flat_map(|(source, list)| list.tasks.iter().map(move |task| (source, task)))
    }

    pub(super) fn task(&self, key: &TaskKey) -> Option<&Task> {
        self.task_lists.get(&key.source)?.find(&key.id)
    }

    // What the person asks for.

    /// Hands an action to the extension that reported the task. The app's own
    /// extension in pi passes it on.
    fn order_task(
        &mut self,
        task: &TaskKey,
        action: &str,
        text: Option<&str>,
        cx: &mut Context<Self>,
    ) -> bool {
        let is_offered = self
            .task(task)
            .is_some_and(|task| task.actions.iter().any(|offered| offered.id == action));
        if !is_offered || !self.can_order_tasks {
            return false;
        }
        let order = json!({
            "source": task.source,
            "task": task.id,
            "action": action,
            "text": text,
        });
        let message = format!("/{} {order}", pi::TASK_COMMAND);
        cx.notify();
        match self.send(json!({ "type": "prompt", "message": message })) {
            Ok(request) => {
                self.task_orders.push(TaskOrder {
                    request,
                    task: task.clone(),
                    action: action.to_string(),
                });
                true
            }
            Err(error) => {
                self.push_notice(Tone::Error, error);
                false
            }
        }
    }

    /// `true` when the answer was for an order. How it went is for the
    /// extension to say.
    pub(super) fn finish_task_order(&mut self, request: Option<&str>) -> bool {
        let before = self.task_orders.len();
        self.task_orders
            .retain(|order| Some(order.request.as_str()) != request);
        self.task_orders.len() != before
    }

    fn start_task_action(
        &mut self,
        task: &TaskKey,
        action: &TaskAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action.kind {
            ActionKind::Stop => {
                self.order_task(task, &action.id, None, cx);
            }
            ActionKind::Message => self.write_to_task(task, action, window, cx),
        }
    }

    fn write_to_task(
        &mut self,
        key: &TaskKey,
        action: &TaskAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(title) = self.task(key).map(|task| task.title.clone()) else {
            return;
        };
        // The text of a message to the same task stays.
        let input = match self.task_message.take() {
            Some(message) if message.task == *key => message.input,
            _ => {
                let input = cx.new(|cx| TextInput::single_line(t!("task-message-placeholder"), cx));
                cx.observe(&input, |_, _, cx| cx.notify()).detach();
                input
            }
        };
        window.focus(&input.read(cx).focus_handle(cx));
        self.task_message = Some(TaskMessage {
            task: key.clone(),
            title,
            action: action.clone(),
            input,
        });
        cx.notify();
    }

    fn send_task_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(message) = &self.task_message else {
            return;
        };
        let text = message.input.read(cx).text().trim().to_string();
        let (task, action) = (message.task.clone(), message.action.id.clone());
        // A task that ended meanwhile takes nothing: the text stays.
        if !text.is_empty() && self.order_task(&task, &action, Some(&text), cx) {
            self.close_task_message(window, cx);
        }
    }

    fn close_task_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.task_message.take().is_some() {
            window.focus(&self.composer.read(cx).focus_handle(cx));
            cx.notify();
        }
    }

    /// Scrolls to the call that started the task.
    fn show_task_call(&mut self, call: &str, cx: &mut Context<Self>) {
        if let Some(row) = self.tool_rows.get(call).copied() {
            self.list_state.scroll_to(gpui::ListOffset {
                item_ix: row,
                offset_in_item: px(0.),
            });
            cx.notify();
        }
    }

    // Drawing.

    /// The tasks the call of this row started.
    pub(super) fn render_row_tasks(
        &self,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let lines: Vec<AnyElement> = self
            .all_tasks()
            .filter(|(_, task)| {
                let call = task.call_id.as_ref();
                call.and_then(|call| self.tool_rows.get(call)) == Some(&index)
            })
            .map(|(source, task)| self.render_task(Place::Row, source, task, cx))
            .collect();
        (!lines.is_empty()).then(|| {
            v_flex()
                .gap(px(2.))
                .pl(px(8.))
                .pr(px(4.))
                .py(px(4.))
                .border_t_1()
                .border_color(cx.theme().colors.border_variant)
                .children(lines)
                .into_any_element()
        })
    }

    /// The tasks that go on in the background, above the message field.
    pub(super) fn render_task_strip(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let live: Vec<(&String, &Task)> = self
            .all_tasks()
            .filter(|(_, task)| task.background && task.state.is_live())
            .collect();
        if live.is_empty() {
            return None;
        }
        let colors = cx.theme().colors.clone();
        let title = t!("task-strip-title", count = live.len());
        let lines: Vec<AnyElement> = live
            .into_iter()
            .map(|(source, task)| {
                div()
                    .pl(px(8.))
                    .pr(px(4.))
                    .py(px(2.))
                    .rounded(px(5.))
                    .bg(colors.element_background)
                    .child(self.render_task_line(Place::Strip, source, task, cx))
                    .into_any_element()
            })
            .collect();
        Some(
            v_flex()
                .gap(px(4.))
                .child(
                    h_flex()
                        .gap(px(6.))
                        .child(
                            div().flex_1().min_w(px(0.)).child(
                                Label::new(title)
                                    .size(LabelSize::XSmall)
                                    .color(Color::Placeholder),
                            ),
                        )
                        .child(
                            Button::new("tasks-show-all", t!("task-show-all"))
                                .size(ButtonSize::Compact)
                                .on_click(cx.listener(|_, _, _, cx| cx.emit(ChatEvent::ShowTasks))),
                        ),
                )
                // Many of them must not push the message field off the screen.
                .child(
                    v_flex()
                        .id("task-strip")
                        .gap(px(2.))
                        .max_h(ui_px(132., cx))
                        .overflow_y_scroll()
                        .children(lines),
                )
                .into_any_element(),
        )
    }

    /// Everything the session's extensions report, for the Tasks panel.
    pub fn render_task_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let several = self.task_lists.len() > 1;
        let mut lists = Vec::new();
        for (source, list) in &self.task_lists {
            // What still goes on first; the rest keeps its order.
            let (live, ended): (Vec<&Task>, Vec<&Task>) =
                list.tasks.iter().partition(|task| task.state.is_live());
            let mut lines = Vec::new();
            for task in live.into_iter().chain(ended) {
                lines.push(self.render_task(Place::Panel, source, task, cx));
            }
            if lines.is_empty() {
                continue;
            }
            lists.push(
                v_flex()
                    .gap(px(4.))
                    .when(several, |this| {
                        this.child(
                            Label::new(list.title.clone())
                                .size(LabelSize::XSmall)
                                .color(Color::Placeholder),
                        )
                    })
                    .children(lines),
            );
        }
        let is_empty = lists.is_empty();
        v_flex()
            .id("tasks-panel")
            .size_full()
            .gap(px(12.))
            .pl(px(12.))
            .pr(px(8.))
            .pb(px(8.))
            .overflow_y_scroll()
            .children(lists)
            .when(is_empty, |this| {
                this.child(
                    Label::new(t!("task-none"))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .into_any_element()
    }

    /// A task and, below it, the ones inside.
    fn render_task(
        &self,
        place: Place,
        source: &str,
        task: &Task,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let line = self.render_task_line(place, source, task, cx);
        if task.tasks.is_empty() {
            return line;
        }
        let inside: Vec<AnyElement> = task
            .tasks
            .iter()
            .map(|task| self.render_task_line(place, source, task, cx))
            .collect();
        v_flex()
            .gap(px(2.))
            .child(line)
            .child(v_flex().gap(px(2.)).pl(px(18.)).children(inside))
            .into_any_element()
    }

    fn render_task_line(
        &self,
        place: Place,
        source: &str,
        task: &Task,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = TaskKey {
            source: source.to_string(),
            id: task.id.clone(),
        };
        let name = match place {
            Place::Row => "row",
            Place::Strip => "strip",
            Place::Panel => "panel",
        };
        let id =
            |part: &str| ElementId::Name(format!("task-{name}-{part}:{source}:{}", task.id).into());
        // The line itself leads to the call. In its row it is there already.
        let call = task
            .call_id
            .clone()
            .filter(|call| place != Place::Row && self.tool_rows.contains_key(call));
        let summary = task.summary();
        let state = task.state.label();
        let tooltip = match summary == state {
            true => state,
            false => format!("{state}: {summary}"),
        };
        let about = h_flex()
            .id(id("line"))
            .flex_1()
            .min_w(px(0.))
            .gap(px(6.))
            .child(task_icon(task.state))
            .child(
                div().flex_none().max_w(px(180.)).child(
                    Label::new(task.title.clone())
                        .size(LabelSize::Small)
                        .weight(FontWeight::MEDIUM)
                        .truncate(),
                ),
            )
            .child(
                div().flex_1().min_w(px(0.)).child(
                    Label::new(summary.clone())
                        .size(LabelSize::XSmall)
                        .color(Color::Muted)
                        .truncate(),
                ),
            )
            .tooltip(Tooltip::text(tooltip))
            .when_some(call, |this, call| {
                this.cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| this.show_task_call(&call, cx)))
            });
        // A dock is narrow, and there the numbers are only in the way.
        let facts = (place != Place::Panel)
            .then(|| task_facts(task))
            .filter(|facts| !facts.is_empty());
        let has_story =
            task.session.is_some() || task.tasks.iter().any(|task| task.session.is_some());
        let story = has_story.then(|| {
            let key = key.clone();
            IconButton::new(id("story"), IconName::File)
                .size(ButtonSize::Compact)
                .icon_size(IconSize::XSmall)
                .tooltip(Tooltip::text(t!("task-read")))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.task_viewer = TaskViewer::open(this, &key, window, cx);
                    cx.notify();
                }))
        });
        let actions = task.actions.iter().map(|action| {
            let is_ordered = self
                .task_orders
                .iter()
                .any(|order| order.task == key && order.action == action.id);
            let icon = match action.kind {
                ActionKind::Stop => IconName::Stop,
                ActionKind::Message => IconName::Message,
            };
            let (key, action) = (key.clone(), action.clone());
            IconButton::new(id(&action.id), icon)
                .size(ButtonSize::Compact)
                .icon_size(IconSize::XSmall)
                .tooltip(Tooltip::text(action.title()))
                .disabled(is_ordered || !self.can_order_tasks)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.start_task_action(&key, &action, window, cx)
                }))
        });
        h_flex()
            .min_h(ui_px(22., cx))
            .gap(px(4.))
            .child(about)
            .children(facts.map(|facts| {
                div().flex_none().child(
                    Label::new(facts)
                        .size(LabelSize::XSmall)
                        .color(Color::Placeholder),
                )
            }))
            .children(story)
            .children(actions)
            .into_any_element()
    }

    /// The field for a message to a task, above the one of the session.
    pub(super) fn render_task_message(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let message = self.task_message.as_ref()?;
        let colors = cx.theme().colors.clone();
        let task = self.task(&message.task);
        let can_send = self.can_order_tasks
            && task.is_some_and(|task| {
                let mut offered = task.actions.iter();
                offered.any(|offered| offered.id == message.action.id)
            });
        let title = match task.filter(|task| !task.state.is_live()) {
            Some(task) => t!(
                "task-message-too-late",
                task = message.title,
                state = task.state.label()
            ),
            None if can_send => t!("task-message-to", task = message.title),
            None => t!("task-message-gone", task = message.title),
        };
        let is_empty = message.input.read(cx).text().trim().is_empty();
        Some(
            v_flex()
                .key_context(MESSAGE_CONTEXT)
                .on_action(
                    cx.listener(|this, _: &Submit, window, cx| this.send_task_message(window, cx)),
                )
                .on_action(cx.listener(|this, _: &TaskMessageClose, window, cx| {
                    this.close_task_message(window, cx)
                }))
                .gap(px(4.))
                .pl(px(10.))
                .pr(px(4.))
                .py(px(4.))
                .rounded(px(8.))
                .border_1()
                .border_color(if can_send {
                    colors.border_focused
                } else {
                    colors.border
                })
                .bg(colors.panel_background)
                .child(
                    h_flex()
                        .gap(px(6.))
                        .child(
                            div().flex_1().min_w(px(0.)).child(
                                Label::new(title)
                                    .size(LabelSize::XSmall)
                                    .color(if can_send {
                                        Color::Muted
                                    } else {
                                        Color::Warning
                                    })
                                    .truncate(),
                            ),
                        )
                        .child(
                            IconButton::new("task-message-close", IconName::Close)
                                .size(ButtonSize::Compact)
                                .icon_size(IconSize::XSmall)
                                .tooltip(Tooltip::with_keys(t!("task-message-close"), "Esc"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.close_task_message(window, cx)
                                })),
                        ),
                )
                .child(
                    h_flex()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .rounded(px(6.))
                                .bg(colors.editor_background)
                                .child(message.input.clone()),
                        )
                        .child(
                            Button::new("task-message-send", t!("task-message-send"))
                                .style(ButtonStyle::Tinted(TintColor::Accent))
                                .disabled(is_empty || !can_send)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.send_task_message(window, cx)
                                })),
                        ),
                )
                .into_any_element(),
        )
    }
}

pub(super) fn task_icon(state: TaskState) -> AnyElement {
    let (icon, color) = match state {
        TaskState::Running => {
            return Spinner::new()
                .size(IconSize::XSmall)
                .color(Color::Accent)
                .into_any_element();
        }
        TaskState::Done => (IconName::Check, Color::Success),
        TaskState::Failed => (IconName::Close, Color::Error),
        TaskState::Stopped => (IconName::Stop, Color::Muted),
        TaskState::Pending | TaskState::Paused => (IconName::Dash, Color::Muted),
    };
    Icon::new(icon)
        .size(IconSize::XSmall)
        .color(color)
        .into_any_element()
}

fn task_facts(task: &Task) -> String {
    let mut facts = Vec::new();
    if task.tool_calls > 0 {
        facts.push(t!("task-tool-calls", count = task.tool_calls));
    }
    if task.tokens > 0 {
        facts.push(t!("task-tokens", tokens = format_tokens(task.tokens)));
    }
    if task.duration_ms > 0 {
        facts.push(format_duration(task.duration_ms));
    }
    facts.join(" · ")
}
