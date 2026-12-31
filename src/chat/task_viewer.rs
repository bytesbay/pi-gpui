//! What was said in the sessions of a task, in an overlay: to read, never to
//! write. While the task works the text grows, and stays at its end until the
//! person scrolls up.

use std::path::PathBuf;
use std::time::SystemTime;

use gpui::relative;

use super::tasks::{TaskKey, task_icon};
use super::*;
use crate::tasks::{Task as BackgroundTask, TaskState};
use crate::{place, session_refs};

pub(super) const VIEWER_CONTEXT: &str = "TaskViewer";
/// Of every session, the newest part.
const SESSION_BYTES: usize = 256 * 1024;
const REFRESH: Duration = Duration::from_secs(1);

pub(super) struct TaskViewer {
    key: TaskKey,
    title: String,
    /// As last seen: the task can be gone from the reports before the overlay.
    state: TaskState,
    text: Arc<str>,
    lines: Vec<SharedString>,
    loading: bool,
    list: ListState,
    focus: FocusHandle,
    _read: Task<()>,
}

/// One session of the story.
#[derive(Clone)]
struct Part {
    title: String,
    description: Option<String>,
    session: Option<String>,
}

/// What was read, and what the file looked like then.
type Known = HashMap<PathBuf, (u64, Option<SystemTime>, String)>;

impl TaskViewer {
    pub(super) fn open(
        chat: &ChatView,
        key: &TaskKey,
        window: &mut Window,
        cx: &mut Context<ChatView>,
    ) -> Option<Self> {
        let task = chat.task(key)?;
        let focus = cx.focus_handle();
        window.focus(&focus);
        Some(Self {
            key: key.clone(),
            title: task.title.clone(),
            state: task.state,
            text: Arc::from(""),
            lines: Vec::new(),
            loading: true,
            list: ListState::new(0, ListAlignment::Top, px(400.)),
            focus,
            _read: Self::follow(cx),
        })
    }

    /// Reads now and, while the task works, every second. Once more after it
    /// ended, for its last words.
    fn follow(cx: &mut Context<ChatView>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            let mut known = Known::default();
            loop {
                let Ok(Some((parts, parent, is_live))) =
                    this.update(cx, |chat, _| chat.task_story())
                else {
                    return;
                };
                let read = cx
                    .background_spawn(async move {
                        let text = story(&parts, parent.as_deref(), &mut known);
                        (text, known)
                    })
                    .await;
                known = read.1;
                let shown = this.update(cx, |chat, cx| {
                    if let Some(viewer) = &mut chat.task_viewer {
                        viewer.show(&read.0);
                        cx.notify();
                    }
                });
                if shown.is_err() || !is_live {
                    return;
                }
                cx.background_executor().timer(REFRESH).await;
            }
        })
    }

    fn show(&mut self, text: &str) {
        self.loading = false;
        if *self.text == *text {
            return;
        }
        let lines: Vec<SharedString> = text
            .lines()
            .map(|line| SharedString::from(line.to_string()))
            .collect();
        // Lines that stay keep their place under the reader's eyes.
        let same = self
            .lines
            .iter()
            .zip(&lines)
            .take_while(|(old, new)| old == new)
            .count();
        let at_the_end = self.at_the_end();
        self.list.splice(same..self.lines.len(), lines.len() - same);
        self.lines = lines;
        if at_the_end {
            self.list.scroll_to(gpui::ListOffset {
                item_ix: self.lines.len(),
                offset_in_item: px(0.),
            });
        }
        self.text = Arc::from(text);
    }

    /// Whether the last line is on screen, or there was none yet.
    fn at_the_end(&self) -> bool {
        let Some(last) = self.lines.len().checked_sub(1) else {
            return true;
        };
        let bottom = self.list.viewport_bounds().bottom();
        let last = self.list.bounds_for_item(last);
        last.is_some_and(|last| last.bottom() <= bottom + px(1.))
    }

    pub(super) fn remeasure(&self) {
        self.list.reset(self.lines.len());
    }
}

/// The sessions one after the other, each under its name and what it was
/// asked. Blocks on the filesystem.
fn story(parts: &[Part], parent: Option<&Path>, known: &mut Known) -> String {
    let mut text = String::new();
    for part in parts {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&format!("# {}\n\n", part.title));
        let read = part.session.as_deref().map(|claimed| {
            let parent = parent.ok_or_else(|| t!("task-session-none"))?;
            let file = crate::tasks::session_file(claimed, parent)?;
            read_session(&file, known)
        });
        match read {
            Some(Ok(said)) if !said.trim().is_empty() => text.push_str(said.trim_end()),
            // Nothing said yet: then at least what it is for.
            other => {
                text.push_str(part.description.as_deref().unwrap_or_default());
                if let Some(Err(reason)) = other {
                    text.push_str(&format!("\n\n({reason})"));
                }
            }
        }
        text.push('\n');
    }
    text
}

fn read_session(file: &Path, known: &mut Known) -> Result<String, String> {
    let error = |error: std::io::Error| t!("task-session-unreadable", error = error);
    let metadata = place::metadata(file).map_err(error)?;
    if let Some((len, modified, text)) = known.get(file)
        && *len == metadata.len
        && *modified == metadata.modified
    {
        return Ok(text.clone());
    }
    let text = session_refs::transcript(file, SESSION_BYTES).map_err(error)?;
    let state = (metadata.len, metadata.modified, text.clone());
    known.insert(file.to_path_buf(), state);
    Ok(text)
}

/// The text in a new file only the person can read, for their editor.
fn write_copy(title: &str, text: &str) -> std::io::Result<PathBuf> {
    let folder = std::env::temp_dir()
        .join("pi-gpui-tasks")
        .join(attachments::unique_id());
    std::fs::create_dir_all(&folder)?;
    let name: String = title
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .take(60)
        .collect();
    let path = folder.join(format!("{name}.md"));
    let mut options = std::fs::OpenOptions::new();
    // Never over something that is there, also not through a link.
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    std::io::Write::write_all(&mut options.open(&path)?, text.as_bytes())?;
    Ok(path)
}

impl ChatView {
    /// What the open viewer reads: its task as it is now.
    #[allow(clippy::type_complexity)]
    fn task_story(&mut self) -> Option<(Vec<Part>, Option<PathBuf>, bool)> {
        let key = self.task_viewer.as_ref()?.key.clone();
        let part = |task: &BackgroundTask| Part {
            title: task.title.clone(),
            description: task.description.clone(),
            session: task.session.clone(),
        };
        let task = self.task(&key)?;
        let state = task.state;
        let mut parts = Vec::new();
        if task.session.is_some() || task.tasks.is_empty() {
            parts.push(part(task));
        }
        parts.extend(task.tasks.iter().map(part));
        self.task_viewer.as_mut()?.state = state;
        Some((parts, self.session_file.clone(), state.is_live()))
    }

    fn close_task_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.task_viewer.take().is_some() {
            window.focus(&self.composer.read(cx).focus_handle(cx));
            cx.notify();
        }
    }

    /// The task's session in a tab, where one can go on with it.
    fn open_task_session(&mut self, cx: &mut Context<Self>) {
        let session = self
            .task_viewer
            .as_ref()
            .and_then(|viewer| self.task(&viewer.key))
            .and_then(|task| task.session.clone());
        let (Some(claimed), Some(parent)) = (session, self.session_file.clone()) else {
            return;
        };
        let inspect = cx.background_spawn(async move {
            let file = crate::tasks::session_file(&claimed, &parent)?;
            match session_links::inspect(&file) {
                LinkState::Session { workspace, .. } => Ok((workspace, file)),
                LinkState::Unavailable { long, .. } => Err(long),
                LinkState::Checking => Err(String::new()),
            }
        });
        cx.spawn(async move |this, cx| {
            let found = inspect.await;
            this.update(cx, |this, cx| {
                let projects = cx.try_global::<KnownProjects>();
                let found = found.and_then(|(workspace, file)| {
                    match projects.and_then(|projects| projects.find(&workspace)) {
                        Some(project) => Ok((project.clone(), file)),
                        None => Err(t!(
                            "chat-link-add-project",
                            folder = sessions::display_path(&workspace)
                        )),
                    }
                });
                match found {
                    Ok((workspace, file)) => {
                        this.task_viewer = None;
                        cx.emit(ChatEvent::OpenSession { workspace, file });
                    }
                    Err(reason) => {
                        this.task_viewer = None;
                        this.push_notice(Tone::Warning, reason);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn render_task_viewer(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let viewer = self.task_viewer.as_ref()?;
        let colors = cx.theme().colors.clone();
        let task = self.task(&viewer.key);
        let state = task.map_or(viewer.state, |task| task.state);
        // While it works another pi writes to that session.
        let can_open = task.is_some_and(|task| task.session.is_some()) && !state.is_live();
        let body = if viewer.lines.is_empty() {
            h_flex()
                .flex_1()
                .justify_center()
                .child(
                    Label::new(if viewer.loading {
                        t!("task-reading")
                    } else {
                        t!("task-session-none")
                    })
                    .size(LabelSize::Small)
                    .color(Color::Placeholder),
                )
                .into_any_element()
        } else {
            let lines = list(
                viewer.list.clone(),
                cx.processor(|this, index: usize, _, cx| {
                    let line = this
                        .task_viewer
                        .as_ref()
                        .and_then(|viewer| viewer.lines.get(index));
                    let Some(line) = line.cloned() else {
                        return div().into_any_element();
                    };
                    let heading = line.starts_with("# ") || line.starts_with("## ");
                    let text = match line.is_empty() {
                        true => SharedString::new_static(" "),
                        false => line,
                    };
                    let spans = match heading {
                        true => vec![(
                            0..text.len(),
                            crate::selectable::SpanStyle {
                                color: Some(cx.theme().colors.text_accent),
                                ..Default::default()
                            },
                        )],
                        false => Vec::new(),
                    };
                    div()
                        .px(px(14.))
                        .child(
                            SelectableText::new(
                                SharedString::from(format!("task-story:{index}")),
                                text,
                                &this.selection,
                            )
                            .spans(spans)
                            .size(LabelSize::Small),
                        )
                        .into_any_element()
                }),
            )
            .size_full()
            .py(px(8.));
            div()
                .relative()
                .flex_1()
                .min_h(px(0.))
                .child(lines)
                .child(Scrollbar::new("task-story-scrollbar", viewer.list.clone()))
                .into_any_element()
        };
        let copy = viewer.text.clone();
        let (title, text) = (viewer.title.clone(), viewer.text.clone());
        let button = |id: &'static str, icon, tooltip: String| {
            IconButton::new(id, icon)
                .size(ButtonSize::Compact)
                .icon_size(IconSize::XSmall)
                .tooltip(Tooltip::text(tooltip))
        };
        let header = h_flex()
            .flex_none()
            .gap(px(8.))
            .px(px(14.))
            .py(px(8.))
            .border_b_1()
            .border_color(colors.border_variant)
            .bg(colors.panel_background)
            .child(task_icon(state))
            .child(Label::new(viewer.title.clone()).weight(FontWeight::MEDIUM))
            .child(
                div().flex_1().min_w(px(0.)).child(
                    Label::new(state.label())
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                ),
            )
            .when(can_open, |this| {
                this.child(
                    Button::new("task-story-open", t!("task-open-session"))
                        .size(ButtonSize::Compact)
                        .on_click(cx.listener(|this, _, _, cx| this.open_task_session(cx))),
                )
            })
            .child(
                button("task-story-copy", IconName::Copy, t!("task-copy")).on_click(
                    move |_, _, cx| crate::platform::write_clipboard(cx, copy.to_string()),
                ),
            )
            .child(
                button("task-story-edit", IconName::File, t!("log-open-in-editor")).on_click(
                    move |_, _, cx| {
                        let (title, text) = (title.clone(), text.clone());
                        cx.background_spawn(async move {
                            match write_copy(&title, &text) {
                                Ok(path) => crate::platform::open_in_editor(&path),
                                Err(error) => eprintln!("pi-gpui: could not write a copy: {error}"),
                            }
                        })
                        .detach();
                    },
                ),
            )
            .child(
                IconButton::new("task-story-close", IconName::Close)
                    .size(ButtonSize::Compact)
                    .icon_size(IconSize::XSmall)
                    .tooltip(Tooltip::with_keys(t!("log-close"), "Esc"))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.close_task_viewer(window, cx)),
                    ),
            );
        Some(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(gpui::black().opacity(0.45))
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.close_task_viewer(window, cx)),
                )
                .child(
                    v_flex()
                        .key_context(VIEWER_CONTEXT)
                        .track_focus(&viewer.focus)
                        .on_action(cx.listener(|this, _: &TaskViewerClose, window, cx| {
                            this.close_task_viewer(window, cx)
                        }))
                        .w(px(860.))
                        .max_w(relative(0.94))
                        .h(relative(0.86))
                        .rounded(px(10.))
                        .border_1()
                        .border_color(colors.border)
                        .bg(colors.editor_background)
                        .shadow_lg()
                        .overflow_hidden()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(header)
                        .child(body),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_story_has_every_session_and_says_what_is_missing() {
        let home = std::env::temp_dir().join(format!("pi-gpui-story-{}", attachments::unique_id()));
        std::fs::create_dir_all(home.join("one/a")).unwrap();
        let parent = home.join("one.jsonl");
        std::fs::write(&parent, "").unwrap();
        let session = home.join("one/a/session.jsonl");
        let entry = |id: &str, text: &str| {
            json!({ "type": "message", "id": id, "message": { "role": "user", "content": text } })
                .to_string()
        };
        std::fs::write(&session, entry("1", "Look around")).unwrap();
        let outside = home.join("two.jsonl");
        std::fs::write(&outside, entry("1", "somebody else's")).unwrap();
        let part = |title: &str, session: Option<&Path>| Part {
            title: title.to_string(),
            description: Some(format!("task of {title}")),
            session: session.map(|session| session.display().to_string()),
        };
        let parts = [
            part("scout", Some(&session)),
            part("thief", Some(&outside)),
            part("waiting", None),
        ];
        let mut known = Known::default();
        let text = story(&parts, Some(&parent), &mut known);
        assert!(text.contains("# scout\n\n## User"), "{text}");
        assert!(text.contains("Look around"));
        assert!(!text.contains("somebody else's"));
        assert!(text.contains("task of thief\n\n("));
        assert!(text.contains("# waiting\n\ntask of waiting"));
        // Read again only when it changed.
        assert_eq!(known.len(), 1);
        let both = format!(
            "{}\n{}\n",
            entry("1", "Look around"),
            entry("2", "And again")
        );
        std::fs::write(&session, both).unwrap();
        assert!(story(&parts, Some(&parent), &mut known).contains("And again"));
        // A session nobody saved has no folder to look in.
        assert!(!story(&parts, None, &mut known).contains("Look around"));
        std::fs::remove_dir_all(home).ok();
    }

    #[test]
    fn a_copy_never_replaces_a_file() {
        let one = write_copy("../a b", "one").unwrap();
        let two = write_copy("../a b", "two").unwrap();
        assert_ne!(one, two);
        assert_eq!(one.file_name().unwrap(), "---a-b.md");
        assert_eq!(std::fs::read_to_string(&one).unwrap(), "one");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&one).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        for file in [one, two] {
            std::fs::remove_dir_all(file.parent().unwrap()).ok();
        }
    }
}
