//! The Changes panel: staged and unstaged `git diff` of the active session's
//! project against HEAD, untracked files included, with single-hunk and file
//! staging/unstaging. Git is run directly with separate arguments, never
//! through a shell with user text.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, App, ClickEvent, Context, ElementId, Entity, EventEmitter, Focusable, FontWeight,
    Global, HighlightStyle, Hsla, KeyBinding, ScrollHandle, SharedString, StyledText, Subscription,
    Task, Window, div, px,
};

use crate::chat::Submit;
use crate::place;
use crate::remote_path;
use crate::sessions;
use crate::settings::Settings;
use crate::text_input::TextInput;
use crate::ui::prelude::*;
use crate::ui::{AnimationTicker, SyntaxColors};

gpui::actions!(pi_gpui, [CancelComment]);

/// The box where a comment on a line is written.
const COMMENT_CONTEXT: &str = "ReviewComment";
const FILE_GROUP: &str = "diff-file-row";
const LINE_GROUP: &str = "diff-line";
const SPLIT_LEFT_GROUP: &str = "diff-split-left";
const SPLIT_RIGHT_GROUP: &str = "diff-split-right";

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([KeyBinding::new(
        "escape",
        CancelComment,
        Some(COMMENT_CONTEXT),
    )]);
}

/// Events emitted by the Changes panel to `HubView`.
pub enum DiffEvent {
    /// Send the comments to the active chat; `review_sent` follows when it
    /// took them.
    SendReview(String),
    /// Two columns were chosen in a panel too narrow for them.
    Widen { window_width: f32 },
    /// Open a changed file in a file tab, optionally jumping to a 1-based line.
    OpenFile { path: PathBuf, line: Option<u32> },
}

/// Whether the changes show in two columns when there is room, for the whole
/// app. Remembered by the hub.
pub struct SplitChanges(pub bool);

impl Global for SplitChanges {}

/// Narrower than this, both columns would be mostly wrapped lines. Zed does
/// the same (`minimum_split_diff_width`). The left dock gets no wider.
const SPLIT_MIN_WIDTH: f32 = 480.;
/// What a narrower panel is widened to, when there is room.
const SPLIT_WIDTH: f32 = 640.;

/// Lines drawn per file; the rest is summarized. Keeps a huge generated
/// file from building thousands of elements.
const MAX_LINES_PER_FILE: usize = 1_500;
/// Untracked files larger than this are listed without content.
const MAX_UNTRACKED_BYTES: u64 = 512 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileStatus {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
}

impl FileStatus {
    fn letter(self) -> &'static str {
        match self {
            FileStatus::Modified => "M",
            FileStatus::Added => "A",
            FileStatus::Deleted => "D",
            FileStatus::Renamed => "R",
            FileStatus::Untracked => "U",
        }
    }

    pub fn color(self) -> Color {
        match self {
            FileStatus::Modified | FileStatus::Renamed => Color::Warning,
            FileStatus::Added | FileStatus::Untracked => Color::Success,
            FileStatus::Deleted => Color::Error,
        }
    }

    fn description(self) -> String {
        match self {
            FileStatus::Modified => t!("changes-modified"),
            FileStatus::Added => t!("changes-added"),
            FileStatus::Deleted => t!("changes-deleted"),
            FileStatus::Renamed => t!("changes-renamed"),
            FileStatus::Untracked => t!("changes-untracked"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Hunk,
    Context,
    Added,
    Removed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: LineKind,
    pub text: String,
    /// 1-based line number in the old (HEAD) file, when present.
    pub old_line: Option<u32>,
    /// 1-based line number in the new (working-tree) file, when present.
    pub new_line: Option<u32>,
}

impl DiffLine {
    /// The number a comment on this line gets, and in which of the two files.
    fn comment_target(&self) -> Option<(u32, CommentSide)> {
        match self.kind {
            LineKind::Hunk => None,
            LineKind::Context | LineKind::Added => self.new_line.map(|n| (n, CommentSide::New)),
            LineKind::Removed => self.old_line.map(|n| (n, CommentSide::Old)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommentSide {
    Old,
    New,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewComment {
    pub id: u64,
    pub place: CommentPlace,
    pub body: String,
}

/// The line a comment is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommentPlace {
    pub path: String,
    pub line: u32,
    pub side: CommentSide,
    /// The line itself. Finds it again when the diff changes.
    pub text: String,
    /// In the staged changes. The same file can be in both sections, and its
    /// line numbers differ there.
    pub staged: bool,
    /// The line is not in the diff any more.
    pub lost: bool,
}

impl CommentPlace {
    /// Looks the line up in a newer diff: the agent changes files while the
    /// comments wait, and the numbers move. A line that was staged meanwhile
    /// takes its comment along.
    fn follow<'a>(&mut self, files: impl IntoIterator<Item = &'a FileDiff>) {
        let nearest = files
            .into_iter()
            .filter(|file| file.path == self.path)
            .flat_map(|file| file.lines.iter().map(move |line| (file.staged, line)))
            .filter(|(_, line)| line.text == self.text)
            .filter_map(|(staged, line)| Some((staged, line.kind, line.comment_target()?)))
            .filter(|(_, _, (_, side))| *side == self.side)
            .min_by_key(|(staged, kind, (number, _))| {
                (
                    *staged != self.staged,
                    // The change itself, not the same line around another one.
                    *staged != self.staged && *kind == LineKind::Context,
                    number.abs_diff(self.line),
                )
            });
        self.lost = nearest.is_none();
        if let Some((staged, _, (number, _))) = nearest {
            self.staged = staged;
            self.line = number;
        }
    }

    /// Whether this is the line `target` of `file`.
    fn is_at(&self, file: &FileDiff, target: (u32, CommentSide)) -> bool {
        !self.lost
            && self.staged == file.staged
            && self.path == file.path
            && (self.line, self.side) == target
    }

    fn label(&self) -> String {
        match self.side {
            CommentSide::Old => format!("−{}", self.line),
            CommentSide::New => self.line.to_string(),
        }
    }
}

#[derive(Clone, Debug)]
struct ActiveComment {
    place: CommentPlace,
    editing_id: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiff {
    pub path: String,
    pub old_path: Option<String>,
    pub status: FileStatus,
    pub staged: bool,
    pub binary: bool,
    pub additions: usize,
    pub deletions: usize,
    pub lines: Vec<DiffLine>,
    /// Verbatim diff header lines before the first `@@` hunk.
    patch_header: String,
    /// Verbatim raw hunk text for each `@@` hunk in order (preserving CRLF and
    /// `\ No newline at end of file` markers).
    raw_hunks: Vec<String>,
}

impl FileDiff {
    /// Builds a self-contained unified patch for a single hunk. `None` when
    /// only the whole file can be staged: a hunk would take the rename along,
    /// and text that is not UTF-8 was already changed by reading it.
    pub fn hunk_patch(&self, hunk_ix: usize) -> Option<String> {
        let hunk = self.raw_hunks.get(hunk_ix)?;
        if self.patch_header.is_empty()
            || self.old_path.is_some()
            || hunk.contains(char::REPLACEMENT_CHARACTER)
        {
            return None;
        }
        let mut patch = String::with_capacity(self.patch_header.len() + hunk.len() + 1);
        patch.push_str(&self.patch_header);
        patch.push_str(hunk);
        if !patch.ends_with('\n') {
            patch.push('\n');
        }
        Some(patch)
    }

    /// The 1-based line in the working-tree file to jump to when opening this
    /// diff from its file header, or `None` to open at the top.
    fn first_changed_line(&self) -> Option<u32> {
        if matches!(
            self.status,
            FileStatus::Added | FileStatus::Deleted | FileStatus::Untracked
        ) {
            return None;
        }
        self.lines
            .iter()
            .find(|line| matches!(line.kind, LineKind::Added | LineKind::Removed))
            .and_then(|line| line.new_line)
            .or_else(|| self.lines.iter().find_map(|line| line.new_line))
    }
}

#[derive(Clone, Debug)]
pub struct Changes {
    pub root: PathBuf,
    pub staged: Vec<FileDiff>,
    pub unstaged: Vec<FileDiff>,
}

impl Changes {
    fn is_empty(&self) -> bool {
        self.staged.is_empty() && self.unstaged.is_empty()
    }

    fn all_files(&self) -> impl Iterator<Item = &FileDiff> {
        self.staged.iter().chain(self.unstaged.iter())
    }
}

type HighlightSpan = (Range<usize>, Hsla);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum DiffLayout {
    #[default]
    Unified,
    Split,
}

/// One visual row in the side-by-side diff view, indexing into `FileDiff::lines`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SplitRow {
    Hunk(usize),
    Pair {
        left: Option<usize>,
        right: Option<usize>,
    },
}

enum State {
    /// No session is open, so there is no project to look at.
    NoProject,
    Loading,
    NotARepository,
    Failed(String),
    Loaded(Changes),
}

pub struct DiffPanel {
    workspace: Option<PathBuf>,
    state: State,
    /// A refresh is in flight while the previous result stays on screen.
    refreshing: bool,
    /// A stage/unstage git operation is in flight.
    staging: bool,
    stage_error: Option<String>,
    comment_input: Entity<TextInput>,
    _comment_subscription: Subscription,
    _language_subscription: Subscription,
    review_comments: Vec<ReviewComment>,
    /// Unsent comments of the other projects.
    comments_elsewhere: HashMap<PathBuf, Vec<ReviewComment>>,
    next_comment_id: u64,
    active_comment: Option<ActiveComment>,
    expanded: HashSet<(bool, String)>,
    /// Width of the dock the panel is in, set by the hub before it draws.
    width: f32,
    scroll: ScrollHandle,
    _task: Task<()>,
    animation: AnimationTicker,
}

impl EventEmitter<DiffEvent> for DiffPanel {}

impl DiffPanel {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let comment_input =
            cx.new(|cx| TextInput::new(t!("changes-review-comment-placeholder"), cx));
        let comment_subscription = cx.observe(&comment_input, |_, _, cx| cx.notify());
        let language_subscription = cx.observe_global::<crate::i18n::UserLanguages>(|this, cx| {
            this.comment_input.update(cx, |input, cx| {
                input.set_placeholder(t!("changes-review-comment-placeholder"), cx)
            });
            cx.notify();
        });
        Self {
            workspace: None,
            state: State::NoProject,
            refreshing: false,
            staging: false,
            stage_error: None,
            comment_input,
            _comment_subscription: comment_subscription,
            _language_subscription: language_subscription,
            review_comments: Vec::new(),
            comments_elsewhere: HashMap::new(),
            next_comment_id: 0,
            active_comment: None,
            expanded: HashSet::new(),
            width: 0.,
            scroll: ScrollHandle::new(),
            _task: Task::ready(()),
            animation: AnimationTicker::default(),
        }
    }

    /// Follows the active session's project. Returns true when it changed.
    pub fn set_workspace(&mut self, workspace: Option<PathBuf>, cx: &mut Context<Self>) -> bool {
        if self.workspace == workspace {
            return false;
        }
        self.save_active_comment(cx);
        self.active_comment = None;
        let comments = std::mem::take(&mut self.review_comments);
        if let Some(left) = self.workspace.take()
            && !comments.is_empty()
        {
            self.comments_elsewhere.insert(left, comments);
        }
        self.workspace = workspace;
        self.review_comments = self
            .workspace
            .as_ref()
            .and_then(|workspace| self.comments_elsewhere.remove(workspace))
            .unwrap_or_default();
        self.expanded.clear();
        self.state = if self.workspace.is_some() {
            State::Loading
        } else {
            State::NoProject
        };
        self._task = Task::ready(());
        self.refreshing = false;
        self.staging = false;
        self.stage_error = None;
        cx.notify();
        true
    }

    pub fn workspace(&self) -> Option<&Path> {
        self.workspace.as_deref()
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.clone() else {
            return;
        };
        if self.refreshing || self.staging {
            return;
        }
        self.refreshing = true;
        self.stage_error = None;
        let load = cx.background_spawn(async move { load_changes(&workspace) });
        self._task = cx.spawn(async move |this, cx| {
            let result = load.await;
            this.update(cx, |this, cx| {
                this.refreshing = false;
                this.apply_loaded(result, cx);
            })
            .ok();
        });
        cx.notify();
    }

    fn apply_loaded(&mut self, result: Result<Option<Changes>, String>, cx: &mut Context<Self>) {
        if let Ok(Some(changes)) = &result {
            let writing = self
                .active_comment
                .iter_mut()
                .map(|active| &mut active.place);
            let written = self.review_comments.iter_mut();
            for place in written.map(|comment| &mut comment.place).chain(writing) {
                place.follow(changes.all_files());
            }
        }
        self.state = match result {
            Ok(Some(changes)) => State::Loaded(changes),
            Ok(None) => State::NotARepository,
            Err(error) => {
                eprintln!("pi-gpui: git diff failed: {error}");
                State::Failed(error)
            }
        };
        cx.notify();
    }

    fn run_stage_action(
        &mut self,
        action: impl FnOnce(&Path) -> Result<(), String> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        if self.staging {
            return;
        }
        let (Some(workspace), State::Loaded(changes)) = (self.workspace.clone(), &self.state)
        else {
            return;
        };
        let root = changes.root.clone();
        self.staging = true;
        // This takes the place of a refresh that is still on its way.
        self.refreshing = false;
        self.stage_error = None;
        let run = cx.background_spawn(async move {
            // Read again after a failure too: pi may have changed the file.
            (action(&root), load_changes(&workspace))
        });
        self._task = cx.spawn(async move |this, cx| {
            let (done, loaded) = run.await;
            this.update(cx, |this, cx| {
                this.staging = false;
                this.stage_error = done.err();
                this.apply_loaded(loaded, cx);
            })
            .ok();
        });
        cx.notify();
    }

    fn run_hunk_stage(&mut self, patch: String, reverse: bool, cx: &mut Context<Self>) {
        self.run_stage_action(move |root| apply_hunk(root, &patch, reverse), cx);
    }

    fn run_file_stage(
        &mut self,
        path: String,
        old_path: Option<String>,
        staged: bool,
        cx: &mut Context<Self>,
    ) {
        self.run_stage_action(
            move |root| {
                if staged {
                    unstage_file(root, &path, old_path.as_deref())
                } else {
                    stage_file(root, &path)
                }
            },
            cx,
        );
    }

    /// "3 files  +12 −4" for the panel header.
    pub fn summary(&self) -> Option<String> {
        let State::Loaded(changes) = &self.state else {
            return None;
        };
        if changes.is_empty() {
            return None;
        }
        let unique_paths: HashSet<&str> =
            changes.all_files().map(|file| file.path.as_str()).collect();
        let additions: usize = changes.all_files().map(|file| file.additions).sum();
        let deletions: usize = changes.all_files().map(|file| file.deletions).sum();
        let files = t!("changes-files", count = unique_paths.len());
        Some(format!("{files}  +{additions} −{deletions}"))
    }

    fn toggle_file(&mut self, staged: bool, path: &str, cx: &mut Context<Self>) {
        let key = (staged, path.to_string());
        if !self.expanded.remove(&key) {
            self.expanded.insert(key);
        }
        cx.notify();
    }

    /// The hub draws again when a dock is resized, and this panel with it.
    pub fn set_width(&mut self, width: f32) {
        self.width = width;
    }

    fn is_too_narrow(&self) -> bool {
        self.width < SPLIT_MIN_WIDTH
    }

    /// Two columns, if they were chosen and there is room.
    fn layout(&self, cx: &App) -> DiffLayout {
        if split_chosen(cx) && !self.is_too_narrow() {
            DiffLayout::Split
        } else {
            DiffLayout::Unified
        }
    }

    fn choose_split(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.is_too_narrow() {
            cx.emit(DiffEvent::Widen {
                window_width: f32::from(window.viewport_size().width),
            });
        }
        cx.set_global(SplitChanges(true));
        cx.notify();
    }

    /// Opens the box under a line. What was typed for another line is kept.
    fn start_comment(&mut self, place: CommentPlace, window: &mut Window, cx: &mut Context<Self>) {
        self.save_active_comment(cx);
        self.write_comment(place, None, String::new(), window, cx);
    }

    fn edit_comment(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.save_active_comment(cx);
        let Some(comment) = self.review_comments.iter().find(|c| c.id == id).cloned() else {
            return;
        };
        self.write_comment(comment.place, Some(id), comment.body, window, cx);
    }

    fn write_comment(
        &mut self,
        place: CommentPlace,
        editing_id: Option<u64>,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_comment = Some(ActiveComment { place, editing_id });
        self.comment_input
            .update(cx, |input, cx| input.set_text(text, cx));
        window.focus(&self.comment_input.focus_handle(cx));
        cx.notify();
    }

    fn cancel_comment(&mut self, _: &CancelComment, _: &mut Window, cx: &mut Context<Self>) {
        self.active_comment = None;
        cx.notify();
    }

    fn save_active_comment(&mut self, cx: &mut Context<Self>) {
        let body = self.comment_input.read(cx).text().trim().to_string();
        if body.is_empty() {
            return;
        }
        let Some(active) = self.active_comment.take() else {
            return;
        };
        if let Some(editing_id) = active.editing_id {
            if let Some(existing) = self
                .review_comments
                .iter_mut()
                .find(|comment| comment.id == editing_id)
            {
                existing.body = body;
            }
        } else {
            self.next_comment_id += 1;
            self.review_comments.push(ReviewComment {
                id: self.next_comment_id,
                place: active.place,
                body,
            });
        }
        self.comment_input.update(cx, |input, cx| input.clear(cx));
        cx.notify();
    }

    fn delete_comment(&mut self, id: u64, cx: &mut Context<Self>) {
        self.review_comments.retain(|comment| comment.id != id);
        if self
            .active_comment
            .as_ref()
            .is_some_and(|active| active.editing_id == Some(id))
        {
            self.active_comment = None;
        }
        cx.notify();
    }

    fn send_review_comments(&mut self, cx: &mut Context<Self>) {
        self.save_active_comment(cx);
        if !self.review_comments.is_empty() {
            let prompt = format_review_prompt(&self.review_comments);
            cx.emit(DiffEvent::SendReview(prompt));
        }
    }

    pub fn review_sent(&mut self, cx: &mut Context<Self>) {
        self.review_comments.clear();
        self.active_comment = None;
        cx.notify();
    }

    fn render_message(&self, message: String) -> AnyElement {
        v_flex()
            .flex_1()
            .items_center()
            .justify_center()
            .px(px(24.))
            .child(
                div().text_center().child(
                    Label::new(message)
                        .size(LabelSize::Small)
                        .color(Color::Placeholder),
                ),
            )
            .into_any_element()
    }

    fn render_file(&self, file: &FileDiff, root: &Path, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let staged = file.staged;
        let section_tag = if staged { "s" } else { "u" };
        let expanded = self.expanded.contains(&(staged, file.path.clone()));
        let (directory, name) = match file.path.rsplit_once('/') {
            Some((directory, name)) => (format!("{directory}/"), name.to_string()),
            None => (String::new(), file.path.clone()),
        };
        let path = file.path.clone();
        let stage_path = file.path.clone();
        let stage_old_path = file.old_path.clone();
        let full_path = root.join(&file.path);
        let tooltip = match &file.old_path {
            Some(old_path) => t!("changes-renamed-from", path = old_path),
            None => format!(
                "{}: {}",
                file.status.description(),
                sessions::display_path(&full_path)
            ),
        };

        let comment_count = self
            .review_comments
            .iter()
            .filter(|comment| {
                comment.place.path == file.path && comment.place.staged == file.staged
            })
            .count();

        let stage_label = if staged {
            t!("changes-unstage")
        } else {
            t!("changes-stage")
        };
        let always_show_stage = file.hunk_patch(0).is_none();
        let can_open = file.status != FileStatus::Deleted;

        let header = h_flex()
            .group(FILE_GROUP)
            .h(ui_px(28., cx))
            .pr(px(4.))
            .gap(px(4.))
            .rounded(px(5.))
            .hover(|style| style.bg(colors.element_hover))
            .child(
                h_flex()
                    .id(ElementId::Name(
                        format!("diff-file:{section_tag}:{}", file.path).into(),
                    ))
                    .flex_1()
                    .min_w(px(0.))
                    .h_full()
                    .pl(px(8.))
                    .pr(px(4.))
                    .gap(px(6.))
                    .cursor_pointer()
                    .tooltip(Tooltip::text(tooltip))
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.toggle_file(staged, &path, cx)),
                    )
                    .child(
                        Icon::new(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                    )
                    .child(
                        // One scaled letter.
                        div().flex_none().w(ui_px(12., cx)).child(
                            Label::new(file.status.letter())
                                .size(LabelSize::XSmall)
                                .weight(FontWeight::MEDIUM)
                                .color(file.status.color()),
                        ),
                    )
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w(px(0.))
                            .gap(px(4.))
                            .overflow_hidden()
                            .child(
                                div()
                                    .flex_none()
                                    .child(Label::new(name).size(LabelSize::Small)),
                            )
                            .child(
                                div().min_w(px(0.)).child(
                                    Label::new(directory)
                                        .size(LabelSize::XSmall)
                                        .color(Color::Placeholder)
                                        .truncate(),
                                ),
                            ),
                    )
                    .when(comment_count > 0, |this| {
                        this.child(
                            h_flex()
                                .flex_none()
                                .h(ui_px(16., cx))
                                .px(px(5.))
                                .gap(px(3.))
                                .rounded_full()
                                .bg(colors.text_accent.opacity(0.18))
                                .child(
                                    Icon::new(IconName::Message)
                                        .size(IconSize::XSmall)
                                        .color(Color::Accent),
                                )
                                .child(
                                    Label::new(format!("{comment_count}"))
                                        .size(LabelSize::XSmall)
                                        .color(Color::Accent),
                                ),
                        )
                    })
                    .when(file.additions > 0, |this| {
                        this.child(
                            Label::new(format!("+{}", file.additions))
                                .size(LabelSize::XSmall)
                                .color(Color::Success),
                        )
                    })
                    .when(file.deletions > 0, |this| {
                        this.child(
                            Label::new(format!("−{}", file.deletions))
                                .size(LabelSize::XSmall)
                                .color(Color::Error),
                        )
                    }),
            )
            .when(can_open, |this| {
                let open_path = full_path.clone();
                let open_line = file.first_changed_line();
                this.child(
                    div()
                        .flex_none()
                        .opacity(0.)
                        .group_hover(FILE_GROUP, |style| style.opacity(1.))
                        .child(
                            IconButton::new(
                                ElementId::Name(
                                    format!("diff-open-file:{section_tag}:{}", file.path).into(),
                                ),
                                IconName::File,
                            )
                            .size(ButtonSize::Compact)
                            .icon_size(IconSize::XSmall)
                            .tooltip(Tooltip::text(t!("changes-open-file")))
                            .on_click(cx.listener(
                                move |_, _, _, cx| {
                                    cx.emit(DiffEvent::OpenFile {
                                        path: open_path.clone(),
                                        line: open_line,
                                    });
                                },
                            )),
                        ),
                )
            })
            .child(
                div()
                    .flex_none()
                    .when(!always_show_stage, |this| {
                        this.opacity(0.)
                            .group_hover(FILE_GROUP, |style| style.opacity(1.))
                    })
                    .child(
                        Button::new(
                            ElementId::Name(
                                format!("diff-stage-file:{section_tag}:{}", file.path).into(),
                            ),
                            stage_label,
                        )
                        .size(ButtonSize::Compact)
                        .style(ButtonStyle::Subtle)
                        .disabled(self.staging)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.run_file_stage(
                                stage_path.clone(),
                                stage_old_path.clone(),
                                staged,
                                cx,
                            );
                        })),
                    ),
            );

        let body = expanded.then(|| self.render_file_lines(file, &full_path, cx));
        v_flex().child(header).children(body).into_any_element()
    }

    /// The comments `here` accepts, and the box if it is open there.
    fn render_comments(
        &self,
        here: impl Fn(&CommentPlace) -> bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let colors = cx.theme().colors.clone();
        let mut elements = Vec::new();
        for comment in self.review_comments.iter().filter(|c| here(&c.place)) {
            if self
                .active_comment
                .as_ref()
                .is_some_and(|active| active.editing_id == Some(comment.id))
            {
                continue;
            }
            let comment_id = comment.id;
            // The line is above it, or gone: then its name has to do.
            let tag = comment
                .place
                .lost
                .then(|| format!("{}:{}", comment.place.path, comment.place.label()));
            elements.push(
                h_flex()
                    .items_start()
                    .mx(px(8.))
                    .my(px(3.))
                    .px(px(8.))
                    .py(px(5.))
                    .gap(px(6.))
                    .rounded(px(5.))
                    .border_1()
                    .border_color(colors.text_accent.opacity(0.35))
                    .bg(colors.elevated_surface_background)
                    .font_family(Settings::get(cx).ui_font_family.clone())
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(px(0.))
                            .children(tag.map(|tag| {
                                div().w_full().child(
                                    Label::new(tag)
                                        .size(LabelSize::XSmall)
                                        .color(Color::Muted)
                                        .truncate(),
                                )
                            }))
                            .child(Label::new(comment.body.clone()).size(LabelSize::Small)),
                    )
                    .child(
                        IconButton::new(
                            ElementId::Name(format!("edit-comment:{comment_id}").into()),
                            IconName::Pencil,
                        )
                        .size(ButtonSize::Compact)
                        .icon_size(IconSize::XSmall)
                        .tooltip(Tooltip::text(t!("changes-review-edit")))
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.edit_comment(comment_id, window, cx);
                            },
                        )),
                    )
                    .child(
                        IconButton::new(
                            ElementId::Name(format!("delete-comment:{comment_id}").into()),
                            IconName::Close,
                        )
                        .size(ButtonSize::Compact)
                        .icon_size(IconSize::XSmall)
                        .tooltip(Tooltip::text(t!("changes-review-delete")))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.delete_comment(comment_id, cx);
                        })),
                    )
                    .into_any_element(),
            );
        }

        if let Some(active) = &self.active_comment
            && here(&active.place)
        {
            let can_save = !self.comment_input.read(cx).text().trim().is_empty();
            elements.push(
                v_flex()
                    .key_context(COMMENT_CONTEXT)
                    .on_action(cx.listener(Self::cancel_comment))
                    .mx(px(8.))
                    .my(px(4.))
                    .p(px(6.))
                    .gap(px(6.))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(colors.text_accent.opacity(0.5))
                    .bg(colors.panel_background)
                    .font_family(Settings::get(cx).ui_font_family.clone())
                    .on_action(cx.listener(|this, _: &Submit, _, cx| this.save_active_comment(cx)))
                    .child(
                        div()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(colors.border)
                            .bg(colors.editor_background)
                            .child(self.comment_input.clone()),
                    )
                    .child(
                        h_flex()
                            .justify_end()
                            .gap(px(6.))
                            .child(
                                Button::new("cancel-review-comment", t!("hub-cancel"))
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Subtle)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.cancel_comment(&CancelComment, window, cx);
                                    })),
                            )
                            .child(
                                Button::new("save-review-comment", t!("changes-review-save"))
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Tinted(TintColor::Accent))
                                    .disabled(!can_save)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.save_active_comment(cx);
                                    })),
                            ),
                    )
                    .into_any_element(),
            );
        }

        elements
    }

    fn render_review_tray(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.review_comments.is_empty() {
            return None;
        }
        let colors = cx.theme().colors.clone();
        let count = self.review_comments.len();
        Some(
            h_flex()
                .flex_none()
                .h(ui_px(30., cx))
                .px(px(8.))
                .gap(px(6.))
                .border_t_1()
                .border_color(colors.text_accent.opacity(0.35))
                .bg(colors.info_background.opacity(0.55))
                .child(
                    Icon::new(IconName::Message)
                        .size(IconSize::XSmall)
                        .color(Color::Accent),
                )
                .child(
                    div().flex_1().min_w(px(0.)).child(
                        Label::new(t!("changes-review-count", count = count))
                            .size(LabelSize::XSmall)
                            .weight(FontWeight::MEDIUM)
                            .color(Color::Default)
                            .truncate(),
                    ),
                )
                .child(
                    Button::new("send-review-comments", t!("changes-review-send"))
                        .icon(IconName::Sparkle)
                        .size(ButtonSize::Compact)
                        .style(ButtonStyle::Tinted(TintColor::Accent))
                        .on_click(cx.listener(|this, _, _, cx| this.send_review_comments(cx))),
                )
                .child(
                    IconButton::new("clear-review-comments", IconName::Trash)
                        .size(ButtonSize::Compact)
                        .icon_size(IconSize::XSmall)
                        .tooltip(Tooltip::text(t!("changes-review-clear")))
                        .on_click(cx.listener(|this, _, _, cx| this.review_sent(cx))),
                )
                .into_any_element(),
        )
    }

    fn render_file_lines(
        &self,
        file: &FileDiff,
        full_path: &Path,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let font = Settings::get(cx).buffer_font_family.clone();
        if file.binary {
            return div()
                .px(px(28.))
                .py(px(4.))
                .child(
                    Label::new(t!("changes-binary-file"))
                        .size(LabelSize::XSmall)
                        .color(Color::Placeholder),
                )
                .into_any_element();
        }
        if file.lines.is_empty() {
            return div()
                .px(px(28.))
                .py(px(4.))
                .child(
                    Label::new(t!("changes-no-text-changes"))
                        .size(LabelSize::XSmall)
                        .color(Color::Placeholder),
                )
                .into_any_element();
        }
        let hidden = file.lines.len().saturating_sub(MAX_LINES_PER_FILE);
        let shown = &file.lines[..file.lines.len().min(MAX_LINES_PER_FILE)];
        let texts: Vec<String> = shown
            .iter()
            .map(|line| line.text.replace('\t', "    "))
            .collect();
        let highlights = line_highlights(&file.path, shown, &texts, &colors.syntax);
        let mut lines: Vec<AnyElement> = Vec::with_capacity(shown.len());
        let path = SharedString::from(file.path.clone());
        let can_open = file.status != FileStatus::Deleted;
        let section_tag = if file.staged { "s" } else { "u" };
        let commented = self
            .review_comments
            .iter()
            .map(|comment| &comment.place)
            .chain(self.active_comment.iter().map(|active| &active.place))
            .any(|place| place.path == file.path && place.staged == file.staged);
        let line_id_prefix = if file.staged {
            "diff-staged-line"
        } else {
            "diff-line-number"
        };
        match self.layout(cx) {
            DiffLayout::Unified => {
                let mut hunk_ix = 0usize;
                for (line_ix, ((line, text), spans)) in
                    shown.iter().zip(texts).zip(highlights).enumerate()
                {
                    if line.kind == LineKind::Hunk {
                        lines.push(self.render_hunk_row(
                            file,
                            full_path,
                            hunk_ix,
                            line.new_line,
                            text,
                            cx,
                        ));
                        hunk_ix += 1;
                        continue;
                    }
                    let comment_target = line.comment_target();
                    let open_line = can_open.then_some(line.new_line).flatten();
                    let (sign, background, text_color) = match line.kind {
                        LineKind::Hunk => unreachable!(),
                        LineKind::Context => (" ", None, colors.text_muted),
                        LineKind::Added => ("+", Some(colors.success.opacity(0.14)), colors.text),
                        LineKind::Removed => ("−", Some(colors.error.opacity(0.14)), colors.text),
                    };
                    let comment_place = comment_target.map(|(line_no, side)| CommentPlace {
                        path: path.to_string(),
                        line: line_no,
                        side,
                        text: line.text.clone(),
                        staged: file.staged,
                        lost: false,
                    });
                    let row = h_flex()
                        .group(LINE_GROUP)
                        .items_start()
                        .when_some(background, |this, background| this.bg(background))
                        .child(self.render_line_gutter(
                            (line_id_prefix, line_ix).into(),
                            LINE_GROUP,
                            ui_px(34., cx),
                            comment_target.map(|(n, _)| n),
                            comment_place,
                            cx,
                        ))
                        .child(
                            div()
                                .flex_none()
                                // One character of the diff's scaled font.
                                .w(ui_px(16., cx))
                                .text_center()
                                .text_color(colors.text_placeholder)
                                .child(sign),
                        )
                        .child(
                            div()
                                .id(ElementId::Name(
                                    format!("diff-code:{section_tag}:{}:{line_ix}", file.path)
                                        .into(),
                                ))
                                .flex_1()
                                .min_w(px(0.))
                                .pr(px(6.))
                                .text_color(text_color)
                                .when_some(open_line, |this, line_no| {
                                    let open_path = full_path.to_path_buf();
                                    this.on_click(cx.listener(
                                        move |_, event: &ClickEvent, _, cx| {
                                            if event.click_count() >= 2 {
                                                cx.emit(DiffEvent::OpenFile {
                                                    path: open_path.clone(),
                                                    line: Some(line_no),
                                                });
                                            }
                                        },
                                    ))
                                })
                                // Keeps empty lines one line tall.
                                .child(render_code_text(text, spans)),
                        )
                        .into_any_element();
                    lines.push(row);
                    if commented && let Some(target) = comment_target {
                        lines.extend(self.render_comments(|place| place.is_at(file, target), cx));
                    }
                }
            }
            DiffLayout::Split => {
                let mut hunk_ix = 0usize;
                for (row_ix, split_row) in pair_split_rows(shown).into_iter().enumerate() {
                    match split_row {
                        SplitRow::Hunk(line_ix) => {
                            lines.push(self.render_hunk_row(
                                file,
                                full_path,
                                hunk_ix,
                                shown[line_ix].new_line,
                                texts[line_ix].clone(),
                                cx,
                            ));
                            hunk_ix += 1;
                        }
                        SplitRow::Pair { left, right } => {
                            let left_cell = self.render_split_cell(
                                row_ix,
                                true,
                                left.map(|ix| {
                                    (&shown[ix], texts[ix].as_str(), highlights[ix].as_slice())
                                }),
                                file,
                                full_path,
                                cx,
                            );
                            let right_cell = self.render_split_cell(
                                row_ix,
                                false,
                                right.map(|ix| {
                                    (&shown[ix], texts[ix].as_str(), highlights[ix].as_slice())
                                }),
                                file,
                                full_path,
                                cx,
                            );
                            lines.push(
                                div()
                                    .flex()
                                    .flex_row()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .border_r_1()
                                            .border_color(colors.border_variant)
                                            .child(left_cell),
                                    )
                                    .child(div().flex_1().min_w(px(0.)).child(right_cell))
                                    .into_any_element(),
                            );
                            if commented {
                                if let Some(ix) = left
                                    && shown[ix].kind == LineKind::Removed
                                    && let Some(target) = shown[ix].comment_target()
                                {
                                    lines.extend(
                                        self.render_comments(|place| place.is_at(file, target), cx),
                                    );
                                }
                                if let Some(ix) = right
                                    && let Some(target) = shown[ix].comment_target()
                                {
                                    lines.extend(
                                        self.render_comments(|place| place.is_at(file, target), cx),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        v_flex()
            .mx(px(4.))
            .mb(px(6.))
            .py(px(2.))
            .rounded(px(4.))
            .overflow_hidden()
            .bg(colors.editor_background)
            .border_1()
            .border_color(colors.border_variant)
            .font_family(font)
            .text_size(ui_px(11.5, cx))
            .line_height(ui_px(17., cx))
            .children(lines)
            .when(hidden > 0, |this| {
                this.child(
                    div().px(px(16.)).py(px(4.)).child(
                        Label::new(t!("changes-more-lines", count = hidden))
                            .size(LabelSize::XSmall)
                            .color(Color::Placeholder),
                    ),
                )
            })
            .into_any_element()
    }

    fn render_hunk_row(
        &self,
        file: &FileDiff,
        full_path: &Path,
        hunk_ix: usize,
        hunk_line: Option<u32>,
        text: String,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let patch = file.hunk_patch(hunk_ix);
        let staged = file.staged;
        let section_tag = if staged { "s" } else { "u" };
        let label = if staged {
            t!("changes-unstage")
        } else {
            t!("changes-stage")
        };
        let id = ElementId::Name(format!("hunk:{section_tag}:{}:{hunk_ix}", file.path).into());
        let open_line = (file.status != FileStatus::Deleted)
            .then_some(hunk_line)
            .flatten();
        h_flex()
            .items_center()
            .bg(colors.info_background.opacity(0.5))
            .pl(px(8.))
            .pr(px(4.))
            .py(px(1.))
            .gap(px(6.))
            .child(
                div()
                    .id(ElementId::Name(
                        format!("hunk-open:{section_tag}:{}:{hunk_ix}", file.path).into(),
                    ))
                    .flex_1()
                    .min_w(px(0.))
                    .overflow_hidden()
                    .text_color(colors.text_muted)
                    .when_some(open_line, |this, line| {
                        let open_path = full_path.to_path_buf();
                        this.cursor_pointer()
                            .hover(|style| style.text_color(colors.text))
                            .tooltip(Tooltip::text(t!("changes-open-file-at", line = line)))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(DiffEvent::OpenFile {
                                    path: open_path.clone(),
                                    line: Some(line),
                                });
                            }))
                    })
                    .child(StyledText::new(text)),
            )
            .when_some(patch, |this, patch| {
                this.child(
                    div()
                        .flex_none()
                        .font_family(Settings::get(cx).ui_font_family.clone())
                        .child(
                            Button::new(id, label)
                                .size(ButtonSize::Compact)
                                .style(ButtonStyle::Subtle)
                                .disabled(self.staging)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.run_hunk_stage(patch.clone(), staged, cx);
                                })),
                        ),
                )
            })
            .into_any_element()
    }

    fn render_section_header(&self, title: String) -> AnyElement {
        div()
            .px(px(8.))
            .pt(px(8.))
            .pb(px(2.))
            .child(
                Label::new(title)
                    .size(LabelSize::XSmall)
                    .weight(FontWeight::MEDIUM)
                    .color(Color::Muted),
            )
            .into_any_element()
    }

    fn render_line_gutter(
        &self,
        id: ElementId,
        group: &'static str,
        width: gpui::Pixels,
        display_number: Option<u32>,
        comment_place: Option<CommentPlace>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors.clone();
        div()
            .id(id)
            .relative()
            .flex_none()
            .w(width)
            .pr(px(2.))
            .text_right()
            .text_color(colors.text_placeholder)
            .when_some(display_number, |this, number| {
                this.child(number.to_string())
            })
            .when_some(comment_place, |this, place| {
                this.cursor_pointer()
                    .tooltip(Tooltip::text(t!("changes-review-add-comment")))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.start_comment(place.clone(), window, cx);
                    }))
                    // Takes the place of the number under the pointer.
                    .child(
                        h_flex()
                            .absolute()
                            .inset_0()
                            .justify_center()
                            .rounded(px(3.))
                            .bg(colors.element_background)
                            .opacity(0.)
                            .group_hover(group, |style| style.opacity(1.))
                            .child(
                                Icon::new(IconName::Plus)
                                    .size(IconSize::XSmall)
                                    .color(Color::Accent),
                            ),
                    )
            })
            .into_any_element()
    }

    fn render_split_cell(
        &self,
        row_ix: usize,
        is_left: bool,
        cell: Option<(&DiffLine, &str, &[HighlightSpan])>,
        file: &FileDiff,
        full_path: &Path,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let Some((line, text, spans)) = cell else {
            return h_flex()
                .size_full()
                .items_start()
                .bg(colors.panel_background.opacity(0.45))
                .child(div().flex_none().w(ui_px(30., cx)))
                .child(div().flex_1().min_w(px(0.)).child(StyledText::new(" ")))
                .into_any_element();
        };
        let group = if is_left {
            SPLIT_LEFT_GROUP
        } else {
            SPLIT_RIGHT_GROUP
        };
        let gutter_id: ElementId = match (file.staged, is_left) {
            (true, true) => ("diff-staged-split-left", row_ix).into(),
            (true, false) => ("diff-staged-split-right", row_ix).into(),
            (false, true) => ("diff-split-left", row_ix).into(),
            (false, false) => ("diff-split-right", row_ix).into(),
        };
        let open_line = (file.status != FileStatus::Deleted)
            .then_some(line.new_line)
            .flatten();
        let (display_number, comment_target, background, text_color) = match (is_left, line.kind) {
            (true, LineKind::Removed) => (
                line.old_line,
                line.comment_target(),
                Some(colors.error.opacity(0.14)),
                colors.text,
            ),
            (true, _) => (line.old_line, None, None, colors.text_muted),
            (false, LineKind::Added) => (
                line.new_line,
                line.comment_target(),
                Some(colors.success.opacity(0.14)),
                colors.text,
            ),
            (false, _) => (
                line.new_line,
                line.comment_target(),
                None,
                colors.text_muted,
            ),
        };
        let comment_place = comment_target.map(|(line_no, side)| CommentPlace {
            path: file.path.clone(),
            line: line_no,
            side,
            text: line.text.clone(),
            staged: file.staged,
            lost: false,
        });
        h_flex()
            .group(group)
            .size_full()
            .items_start()
            .when_some(background, |this, background| this.bg(background))
            .child(self.render_line_gutter(
                gutter_id,
                group,
                ui_px(30., cx),
                display_number,
                comment_place,
                cx,
            ))
            .child(
                div()
                    .id(ElementId::Name(
                        format!(
                            "diff-split-code:{}:{}:{}:{row_ix}",
                            if file.staged { "s" } else { "u" },
                            if is_left { "l" } else { "r" },
                            file.path
                        )
                        .into(),
                    ))
                    .flex_1()
                    .min_w(px(0.))
                    .pl(px(4.))
                    .pr(px(6.))
                    .text_color(text_color)
                    .when_some(open_line, |this, line_no| {
                        let open_path = full_path.to_path_buf();
                        this.on_click(cx.listener(move |_, event: &ClickEvent, _, cx| {
                            if event.click_count() >= 2 {
                                cx.emit(DiffEvent::OpenFile {
                                    path: open_path.clone(),
                                    line: Some(line_no),
                                });
                            }
                        }))
                    })
                    .child(render_code_text(text.to_string(), spans.to_vec())),
            )
            .into_any_element()
    }
}

fn split_chosen(cx: &App) -> bool {
    cx.try_global::<SplitChanges>()
        .is_some_and(|chosen| chosen.0)
}

/// The width a dock gets for two columns when it can take `room` at most.
/// It stays as it is when even that is too narrow.
pub fn widened(now: f32, room: f32) -> f32 {
    if room < SPLIT_MIN_WIDTH {
        return now;
    }
    now.max(SPLIT_WIDTH.min(room))
}

fn render_code_text(text: String, spans: Vec<(Range<usize>, Hsla)>) -> StyledText {
    if text.is_empty() {
        StyledText::new(" ")
    } else {
        StyledText::new(text).with_highlights(spans.into_iter().map(|(range, color)| {
            let style = HighlightStyle {
                color: Some(color),
                ..HighlightStyle::default()
            };
            (range, style)
        }))
    }
}

/// Lines side by side: a removed block next to the added one after it.
fn pair_split_rows(lines: &[DiffLine]) -> Vec<SplitRow> {
    let mut rows = Vec::with_capacity(lines.len());
    let mut index = 0;
    while index < lines.len() {
        match lines[index].kind {
            LineKind::Hunk => {
                rows.push(SplitRow::Hunk(index));
                index += 1;
            }
            LineKind::Context => {
                rows.push(SplitRow::Pair {
                    left: Some(index),
                    right: Some(index),
                });
                index += 1;
            }
            LineKind::Removed => {
                let removed_start = index;
                while index < lines.len() && lines[index].kind == LineKind::Removed {
                    index += 1;
                }
                let added_start = index;
                while index < lines.len() && lines[index].kind == LineKind::Added {
                    index += 1;
                }
                let removed_len = added_start - removed_start;
                let added_len = index - added_start;
                for offset in 0..removed_len.max(added_len) {
                    rows.push(SplitRow::Pair {
                        left: (offset < removed_len).then_some(removed_start + offset),
                        right: (offset < added_len).then_some(added_start + offset),
                    });
                }
            }
            LineKind::Added => {
                rows.push(SplitRow::Pair {
                    left: None,
                    right: Some(index),
                });
                index += 1;
            }
        }
    }
    rows
}

impl Render for DiffPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let loading = matches!(self.state, State::Loading);
        self.animation.set_active(loading || self.refreshing, cx);
        let colors = cx.theme().colors.clone();
        let content =
            match &self.state {
                State::NoProject => self.render_message(t!("changes-no-session")),
                State::Loading => h_flex()
                    .flex_1()
                    .justify_center()
                    .gap(px(8.))
                    .child(Spinner::new().size(IconSize::Small).color(Color::Muted))
                    .child(LoadingLabel::new(t!("changes-reading-git-diff")).size(LabelSize::Small))
                    .into_any_element(),
                State::NotARepository => self.render_message(t!("changes-not-a-repository")),
                State::Failed(error) => {
                    self.render_message(t!("changes-git-diff-failed", error = error))
                }
                State::Loaded(changes) if changes.is_empty() && self.review_comments.is_empty() => {
                    self.render_message(t!("changes-none"))
                }
                State::Loaded(changes) => {
                    let root = changes.root.clone();
                    let lost = self.render_comments(|place| place.lost, cx);
                    let mut rows: Vec<AnyElement> = Vec::new();
                    if let Some(error) = &self.stage_error {
                        rows.push(
                            h_flex()
                                .mx(px(4.))
                                .mt(px(6.))
                                .mb(px(2.))
                                .px(px(8.))
                                .py(px(4.))
                                .gap(px(6.))
                                .rounded(px(4.))
                                .border_1()
                                .border_color(colors.error.opacity(0.45))
                                .bg(colors.error.opacity(0.1))
                                .child(
                                    div().flex_1().min_w(px(0.)).child(
                                        Label::new(error.clone())
                                            .size(LabelSize::XSmall)
                                            .color(Color::Error),
                                    ),
                                )
                                .child(
                                    IconButton::new("dismiss-stage-error", IconName::Close)
                                        .size(ButtonSize::Compact)
                                        .icon_size(IconSize::XSmall)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.stage_error = None;
                                            cx.notify();
                                        })),
                                )
                                .into_any_element(),
                        );
                    }
                    let has_staged = !changes.staged.is_empty();
                    if has_staged {
                        rows.push(self.render_section_header(t!(
                            "changes-staged",
                            count = changes.staged.len()
                        )));
                        rows.extend(
                            changes
                                .staged
                                .iter()
                                .map(|file| self.render_file(file, &root, cx)),
                        );
                    }
                    if !changes.unstaged.is_empty() {
                        if has_staged {
                            rows.push(self.render_section_header(t!(
                                "changes-unstaged",
                                count = changes.unstaged.len()
                            )));
                        }
                        rows.extend(
                            changes
                                .unstaged
                                .iter()
                                .map(|file| self.render_file(file, &root, cx)),
                        );
                    }
                    div()
                        .relative()
                        .flex_1()
                        .min_h(px(0.))
                        .child(
                            div()
                                .id("diff-files")
                                .track_scroll(&self.scroll)
                                .size_full()
                                .overflow_y_scroll()
                                .px(px(6.))
                                .pb(px(10.))
                                .children(lost)
                                .children(rows),
                        )
                        .child(Scrollbar::new("diff-scrollbar", self.scroll.clone()))
                        .into_any_element()
                }
            };
        let split = split_chosen(cx);
        let style = |chosen: bool| {
            if chosen {
                ButtonStyle::Tinted(TintColor::Accent)
            } else {
                ButtonStyle::Subtle
            }
        };
        let toolbar =
            self.workspace.is_some().then(|| {
                h_flex()
                    .flex_none()
                    .h(ui_px(30., cx))
                    .pl(px(12.))
                    .pr(px(6.))
                    .gap(px(6.))
                    .border_b_1()
                    .border_color(colors.border_variant)
                    .child(
                        div().flex_1().min_w(px(0.)).child(
                            Label::new(self.summary().unwrap_or_else(|| t!("changes-title")))
                                .size(LabelSize::XSmall)
                                .color(Color::Muted)
                                .truncate(),
                        ),
                    )
                    .child(
                        h_flex()
                            .gap(px(2.))
                            .child(
                                Button::new("diff-layout-unified", t!("changes-unified"))
                                    .size(ButtonSize::Compact)
                                    .style(style(!split))
                                    .on_click(cx.listener(|_, _, _, cx| {
                                        cx.set_global(SplitChanges(false));
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("diff-layout-split", t!("changes-split"))
                                    .size(ButtonSize::Compact)
                                    .style(style(split))
                                    .when(self.is_too_narrow(), |this| {
                                        this.tooltip(Tooltip::text(t!("changes-split-needs-room")))
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.choose_split(window, cx)
                                    })),
                            ),
                    )
                    .child(
                        IconButton::new("refresh-diff", IconName::Refresh)
                            .size(ButtonSize::Compact)
                            .icon_size(IconSize::XSmall)
                            .loading(self.refreshing)
                            .tooltip(Tooltip::text(t!("changes-refresh")))
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    )
            });
        let review_tray = self.render_review_tray(cx);
        v_flex()
            .size_full()
            .children(toolbar)
            .child(content)
            // At the bottom, so the lines stay where they are when it appears.
            .children(review_tray)
    }
}

/// The comments as a message, by file. Plain text: the chat shows messages as
/// they were written.
pub fn format_review_prompt(comments: &[ReviewComment]) -> String {
    let mut out = String::from("Review comments on the uncommitted changes:\n\n");
    let mut by_file: Vec<(&str, Vec<&ReviewComment>)> = Vec::new();
    for comment in comments {
        let path = comment.place.path.as_str();
        match by_file.iter_mut().find(|(known, _)| *known == path) {
            Some((_, list)) => list.push(comment),
            None => by_file.push((path, vec![comment])),
        }
    }
    for (path, mut list) in by_file {
        list.sort_by_key(|comment| comment.place.line);
        let mention = if path.contains(char::is_whitespace) {
            format!("@\"{path}\"")
        } else {
            format!("@{path}")
        };
        out.push_str(&format!("{mention}\n"));
        for comment in list {
            let place = &comment.place;
            let side_note = match place.side {
                CommentSide::Old => format!("line {} (removed)", place.line),
                CommentSide::New => format!("line {}", place.line),
            };
            // Further lines of a comment stay in its list item.
            let body = comment.body.trim().replace('\n', "\n  ");
            let snippet = place.text.trim();
            if snippet.is_empty() {
                out.push_str(&format!("- {side_note}: {body}\n"));
            } else {
                let compact = if snippet.len() > 120 {
                    let mut end = 120;
                    while end > 0 && !snippet.is_char_boundary(end) {
                        end -= 1;
                    }
                    format!("{}…", &snippet[..end])
                } else {
                    snippet.to_string()
                };
                out.push_str(&format!(
                    "- {side_note}, `{}`: {body}\n",
                    compact.replace('`', "'")
                ));
            }
        }
        out.push('\n');
    }
    out.truncate(out.trim_end().len());
    out
}

/// `Ok(None)` when the folder is not inside a git work tree.
fn load_changes(workspace: &Path) -> Result<Option<Changes>, String> {
    let root = match git(workspace, &["rev-parse", "--show-toplevel"]) {
        Ok(output) => remote_path::beside(workspace, output.trim_end_matches(['\n', '\r'])),
        Err(GitError::Failed(_)) => return Ok(None),
        Err(GitError::Spawn(error)) => return Err(error),
    };
    let base = head_base(&root).map_err(GitError::message)?;
    let staged_diff = patch_diff(&root, &["--cached", &base])?;
    let mut staged = parse_diff(&staged_diff);
    for file in &mut staged {
        file.staged = true;
    }
    staged.sort_by(|left, right| left.path.cmp(&right.path));

    let unstaged_diff = patch_diff(&root, &[])?;
    let mut unstaged = parse_diff(&unstaged_diff);
    let untracked = git(&root, &["ls-files", "--others", "--exclude-standard", "-z"])
        .map_err(GitError::message)?;
    for path in untracked.split('\0').filter(|path| !path.is_empty()) {
        unstaged.push(untracked_file(&root, path));
    }
    unstaged.extend(conflicts(&root, &base)?);
    unstaged.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(Some(Changes {
        root,
        staged,
        unstaged,
    }))
}

/// Files with a merge conflict against HEAD, as they are on disk. The diffs
/// above have them in a form of their own or not at all. Only a whole file can
/// be staged, which is how git is told that the conflict is solved.
fn conflicts(root: &Path, base: &str) -> Result<Vec<FileDiff>, String> {
    let names =
        git(root, &["diff", "--name-only", "--diff-filter=U", "-z"]).map_err(GitError::message)?;
    let mut paths: Vec<&str> = names.split('\0').filter(|path| !path.is_empty()).collect();
    paths.dedup();
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut against = vec![base, "--"];
    against.extend(paths);
    let mut files = parse_diff(&patch_diff(root, &against)?);
    for file in &mut files {
        file.patch_header.clear();
    }
    Ok(files)
}

/// A diff `git apply` can take back, whatever the person's git settings are:
/// no other prefixes, no converted text, and lines around each change.
fn patch_diff(root: &Path, against: &[&str]) -> Result<String, String> {
    let mut arguments = vec![
        "--literal-pathspecs",
        "-c",
        "core.quotePath=false",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--unified=3",
        "--find-renames",
    ];
    arguments.extend(against);
    git(root, &arguments).map_err(GitError::message)
}

fn apply_hunk(root: &Path, patch: &str, reverse: bool) -> Result<(), String> {
    // `apply.whitespace` could refuse the hunk or change it.
    let mut args = vec!["--cached", "--whitespace=nowarn"];
    if reverse {
        args.push("--reverse");
    }
    let output = place::git_apply(root, &args, patch.as_bytes()).map_err(|error| {
        if place::is_offline(&error) {
            error.to_string()
        } else {
            t!("changes-could-not-run-git", error = error)
        }
    })?;
    if output.success {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(if stderr.is_empty() {
        t!("changes-git-exited-with", status = output.status)
    } else {
        stderr
    })
}

fn stage_file(root: &Path, path: &str) -> Result<(), String> {
    git_literal(root, &["add", "--", path])
}

fn unstage_file(root: &Path, path: &str, old_path: Option<&str>) -> Result<(), String> {
    let has_head = git(root, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_ok();
    if !has_head {
        return git_literal(root, &["rm", "--cached", "-q", "--", path]);
    }
    let mut arguments = vec!["reset", "-q", "HEAD", "--"];
    arguments.extend(old_path);
    arguments.push(path);
    git_literal(root, &arguments)
}

/// `[id].tsx` is a name, not a pattern that also takes `i.tsx`.
fn git_literal(root: &Path, arguments: &[&str]) -> Result<(), String> {
    let mut all = vec!["--literal-pathspecs"];
    all.extend(arguments);
    git(root, &all).map(|_| ()).map_err(GitError::message)
}

/// What to diff against: HEAD, or the empty tree in a fresh repository.
fn head_base(root: &Path) -> Result<String, GitError> {
    match git(root, &["rev-parse", "--verify", "--quiet", "HEAD"]) {
        Ok(_) => Ok("HEAD".to_string()),
        Err(_) => Ok(git(root, &["hash-object", "-t", "tree", "/dev/null"])?
            .trim()
            .to_string()),
    }
}

/// A change of one kind since HEAD, as lines of the new file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Changed,
    Deleted,
}

/// One hunk of a file's diff since HEAD. `first_line` is the 1-based new-file
/// line the hunk starts at; a deletion sits at the boundary before that line.
/// `lines` is the number of changed new lines, or deleted old lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeBlock {
    pub first_line: u32,
    pub lines: u32,
    pub kind: ChangeKind,
}

/// Reads the `@@ -old +new @@` hunk headers of a `-U0` diff.
pub fn parse_change_blocks(patch: &str) -> Vec<ChangeBlock> {
    let mut blocks = Vec::new();
    for line in patch.lines() {
        let Some(rest) = line.strip_prefix("@@ ") else {
            continue;
        };
        let Some((old, rest)) = rest.split_once(' ') else {
            continue;
        };
        let Some((new, _)) = rest.split_once(' ') else {
            continue;
        };
        let Some((_, old_len)) = parse_range(old.strip_prefix('-')) else {
            continue;
        };
        let Some((new_start, new_len)) = parse_range(new.strip_prefix('+')) else {
            continue;
        };
        let block = match (old_len, new_len) {
            (0, lines) => ChangeBlock {
                first_line: new_start,
                lines,
                kind: ChangeKind::Added,
            },
            (lines, 0) => ChangeBlock {
                first_line: new_start + 1,
                lines,
                kind: ChangeKind::Deleted,
            },
            (_, lines) => ChangeBlock {
                first_line: new_start,
                lines,
                kind: ChangeKind::Changed,
            },
        };
        blocks.push(block);
    }
    blocks
}

/// `5,3` as `(5, 3)`; a range without a count has one line, unless it starts at 0.
fn parse_range(range: Option<&str>) -> Option<(u32, u32)> {
    let range = range?;
    let (start, len) = match range.split_once(',') {
        Some((start, len)) => (start, Some(len)),
        None => (range, None),
    };
    let start: u32 = start.parse().ok()?;
    let len = match len {
        Some(len) => len.parse().ok()?,
        None => u32::from(start > 0),
    };
    Some((start, len))
}

/// The log git appends to whenever HEAD of the file's repository moves (a
/// commit, a checkout, a reset), or `None` outside a repository.
pub fn head_log(file: &Path) -> Option<PathBuf> {
    let (directory, _) = location(file)?;
    let git_directory = file_git(&directory, &["rev-parse", "--absolute-git-dir"]).ok()?;
    let git_directory = git_directory.trim_end_matches(['\n', '\r']);
    Some(remote_path::beside(file, git_directory).join("logs/HEAD"))
}

/// The changes since HEAD of a file with `line_count` lines, from top to
/// bottom. Empty when it is unchanged, ignored, binary or not in a work tree.
pub fn file_changes(file: &Path, line_count: u32) -> Vec<ChangeBlock> {
    let Some((directory, name)) = location(file) else {
        return Vec::new();
    };
    let Ok(base) = head_base(&directory) else {
        return Vec::new();
    };
    let Ok(patch) = file_git(
        &directory,
        &[
            "diff",
            "--no-color",
            "--no-ext-diff",
            // Its output has other line numbers than the file.
            "--no-textconv",
            "--inter-hunk-context=0",
            "-U0",
            &base,
            "--",
            &name,
        ],
    ) else {
        return Vec::new();
    };
    let blocks = parse_change_blocks(&patch);
    if !blocks.is_empty() {
        return blocks;
    }
    let untracked = file_git(
        &directory,
        &["ls-files", "--others", "--exclude-standard", "--", &name],
    )
    .is_ok_and(|output| !output.is_empty());
    if !untracked {
        return Vec::new();
    }
    vec![ChangeBlock {
        first_line: 1,
        lines: line_count,
        kind: ChangeKind::Added,
    }]
}

/// The folder and name of a file behind any symlinks. Git runs in that folder,
/// so a file outside the project is compared in its own repository.
fn location(file: &Path) -> Option<(PathBuf, String)> {
    let file = place::canonical(file).ok()?;
    let name = file.file_name()?.to_str()?.to_string();
    Some((file.parent()?.to_path_buf(), name))
}

/// Git for one open file. It runs on its own while pi works in the same
/// repository, so it takes no locks. As in Zed, no fsmonitor hook is started.
fn file_git(directory: &Path, arguments: &[&str]) -> Result<String, GitError> {
    let mut all = vec![
        "--no-optional-locks",
        // `[id].tsx` is a name, not a pattern.
        "--literal-pathspecs",
        "-c",
        "core.fsmonitor=false",
        // Keeps the patch small when HEAD has a huge version of the file.
        "-c",
        "core.bigFileThreshold=16m",
    ];
    all.extend(arguments);
    git(directory, &all)
}

enum GitError {
    Spawn(String),
    Failed(String),
}

impl GitError {
    fn message(self) -> String {
        match self {
            GitError::Spawn(message) | GitError::Failed(message) => message,
        }
    }
}

fn git(directory: &Path, arguments: &[&str]) -> Result<String, GitError> {
    let output = place::git(directory, arguments).map_err(|error| {
        GitError::Spawn(if place::is_offline(&error) {
            error.to_string()
        } else {
            t!("changes-could-not-run-git", error = error)
        })
    })?;
    if !output.success {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(GitError::Failed(if stderr.is_empty() {
            t!("changes-git-exited-with", status = output.status)
        } else {
            stderr
        }));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn untracked_file(root: &Path, path: &str) -> FileDiff {
    let mut file = FileDiff {
        path: path.to_string(),
        old_path: None,
        status: FileStatus::Untracked,
        staged: false,
        binary: false,
        additions: 0,
        deletions: 0,
        lines: Vec::new(),
        patch_header: String::new(),
        raw_hunks: Vec::new(),
    };
    let full_path = root.join(path);
    let too_big =
        place::metadata(&full_path).is_ok_and(|metadata| metadata.len > MAX_UNTRACKED_BYTES);
    match place::read(&full_path, MAX_UNTRACKED_BYTES) {
        Ok(bytes) if !too_big && !bytes.contains(&0) => {
            let text = String::from_utf8_lossy(&bytes);
            file.lines = text
                .lines()
                .enumerate()
                .map(|(ix, line)| DiffLine {
                    kind: LineKind::Added,
                    text: line.to_string(),
                    old_line: None,
                    new_line: Some((ix + 1) as u32),
                })
                .collect();
            file.additions = file.lines.len();
        }
        _ => file.binary = true,
    }
    file
}

/// Parses `git diff` output (unified format, no color).
pub fn parse_diff(output: &str) -> Vec<FileDiff> {
    let mut files: Vec<FileDiff> = Vec::new();
    let mut in_hunk = false;
    let mut skipping = false;
    let mut next_old_line: Option<u32> = None;
    let mut next_new_line: Option<u32> = None;
    for raw_line in output.split_inclusive('\n') {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        if let Some(rest) = line.strip_prefix("diff --git ") {
            in_hunk = false;
            next_old_line = None;
            next_new_line = None;
            let path = rest
                .split_once(" b/")
                .map(|(_, path)| path)
                .unwrap_or(rest)
                .to_string();
            files.push(FileDiff {
                path,
                old_path: None,
                status: FileStatus::Modified,
                staged: false,
                binary: false,
                additions: 0,
                deletions: 0,
                lines: Vec::new(),
                patch_header: raw_line.to_string(),
                raw_hunks: Vec::new(),
            });
            skipping = false;
            continue;
        }
        // A file with a merge conflict: see `conflicts`.
        skipping |= ["diff --cc ", "diff --combined ", "* Unmerged path "]
            .iter()
            .any(|start| line.starts_with(start));
        if skipping {
            continue;
        }
        let Some(file) = files.last_mut() else {
            continue;
        };
        if line.starts_with("@@") {
            in_hunk = true;
            file.raw_hunks.push(raw_line.to_string());
            let (hunk_old, hunk_new) =
                parse_hunk_starts(line).map_or((None, None), |(old, new)| (Some(old), Some(new)));
            next_old_line = hunk_old;
            next_new_line = hunk_new;
            file.lines.push(DiffLine {
                kind: LineKind::Hunk,
                text: line.to_string(),
                old_line: hunk_old.map(|n| n.max(1)),
                new_line: hunk_new.map(|n| n.max(1)),
            });
            continue;
        }
        if !in_hunk {
            file.patch_header.push_str(raw_line);
            if line.starts_with("new file mode") {
                file.status = FileStatus::Added;
            } else if line.starts_with("deleted file mode") {
                file.status = FileStatus::Deleted;
            } else if let Some(from) = line.strip_prefix("rename from ") {
                file.status = FileStatus::Renamed;
                file.old_path = Some(from.to_string());
            } else if let Some(to) = line.strip_prefix("rename to ") {
                file.path = to.to_string();
            } else if line.starts_with("Binary files ") {
                file.binary = true;
            } else if let Some(path) = line.strip_prefix("+++ b/") {
                file.path = path.to_string();
            }
            continue;
        }
        if let Some(hunk) = file.raw_hunks.last_mut() {
            hunk.push_str(raw_line);
        }
        let (kind, text) = match line.as_bytes().first() {
            Some(b'+') => (LineKind::Added, &line[1..]),
            Some(b'-') => (LineKind::Removed, &line[1..]),
            Some(b' ') => (LineKind::Context, &line[1..]),
            // "\ No newline at end of file" and anything unexpected.
            _ => continue,
        };
        let (old_line, new_line) = match kind {
            LineKind::Added => {
                file.additions += 1;
                let current = next_new_line;
                if let Some(n) = &mut next_new_line {
                    *n = n.saturating_add(1);
                }
                (None, current.map(|n| n.max(1)))
            }
            LineKind::Removed => {
                file.deletions += 1;
                let current_old = next_old_line;
                if let Some(n) = &mut next_old_line {
                    *n = n.saturating_add(1);
                }
                (
                    current_old.map(|n| n.max(1)),
                    next_new_line.map(|n| n.max(1)),
                )
            }
            LineKind::Context => {
                let current_old = next_old_line;
                if let Some(n) = &mut next_old_line {
                    *n = n.saturating_add(1);
                }
                let current_new = next_new_line;
                if let Some(n) = &mut next_new_line {
                    *n = n.saturating_add(1);
                }
                (current_old.map(|n| n.max(1)), current_new.map(|n| n.max(1)))
            }
            LineKind::Hunk => (None, None),
        };
        file.lines.push(DiffLine {
            kind,
            text: text.to_string(),
            old_line,
            new_line,
        });
    }
    files
}

fn parse_hunk_starts(header: &str) -> Option<(u32, u32)> {
    let rest = header.strip_prefix("@@ ")?;
    let (old_part, rest) = rest.split_once(' ')?;
    let (new_part, _) = rest.split_once(' ')?;
    let (old_start, _) = parse_range(old_part.strip_prefix('-'))?;
    let (new_start, _) = parse_range(new_part.strip_prefix('+'))?;
    Some((old_start, new_start))
}

/// Syntax colors for each diff line, as ranges within the line's text. The
/// new side (context and added lines) and the old side (context and removed
/// lines) are highlighted as two continuous texts, so strings and comments
/// that span lines keep their colors. Hunk headers stay plain.
fn line_highlights(
    path: &str,
    lines: &[DiffLine],
    texts: &[String],
    colors: &SyntaxColors,
) -> Vec<Vec<(Range<usize>, Hsla)>> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let language = name
        .rsplit_once('.')
        .map_or(name, |(_, extension)| extension);
    let mut new_side = String::new();
    let mut old_side = String::new();
    // For each line: which side it is read from, and where it starts there.
    let mut places = Vec::with_capacity(lines.len());
    for (line, text) in lines.iter().zip(texts) {
        let place = match line.kind {
            LineKind::Hunk => None,
            LineKind::Context => {
                old_side.push_str(text);
                old_side.push('\n');
                Some((true, push_line(&mut new_side, text)))
            }
            LineKind::Added => Some((true, push_line(&mut new_side, text))),
            LineKind::Removed => Some((false, push_line(&mut old_side, text))),
        };
        places.push(place);
    }
    let new_spans = crate::highlight::highlight(&new_side, Some(language), colors);
    let old_spans = crate::highlight::highlight(&old_side, Some(language), colors);
    places
        .into_iter()
        .zip(texts)
        .map(|(place, text)| {
            let Some((new, start)) = place else {
                return Vec::new();
            };
            let Some(spans) = (if new { &new_spans } else { &old_spans }) else {
                return Vec::new();
            };
            let end = start + text.len();
            let first = spans.partition_point(|(range, _)| range.end <= start);
            spans[first..]
                .iter()
                .take_while(|(range, _)| range.start < end)
                .map(|(range, color)| {
                    (
                        range.start.max(start) - start..range.end.min(end) - start,
                        *color,
                    )
                })
                .filter(|(range, _)| !range.is_empty())
                .collect()
        })
        .collect()
}

/// Appends `text` as a line and returns where it starts.
fn push_line(side: &mut String, text: &str) -> usize {
    let start = side.len();
    side.push_str(text);
    side.push('\n');
    start
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process::Command;

    use super::*;

    #[test]
    fn highlights_each_side_of_a_rust_diff() {
        let lines = vec![
            DiffLine {
                kind: LineKind::Hunk,
                text: "@@ -1,2 +1,2 @@".into(),
                old_line: Some(1),
                new_line: Some(1),
            },
            DiffLine {
                kind: LineKind::Context,
                text: "fn main() {".into(),
                old_line: Some(1),
                new_line: Some(1),
            },
            DiffLine {
                kind: LineKind::Removed,
                text: "    let a = 1;".into(),
                old_line: Some(2),
                new_line: Some(2),
            },
            DiffLine {
                kind: LineKind::Added,
                text: "    let b = \"two\";".into(),
                old_line: None,
                new_line: Some(2),
            },
        ];
        let texts: Vec<String> = lines.iter().map(|line| line.text.clone()).collect();
        let colors = crate::ui::Theme::ayu(true).colors.syntax;
        let spans = line_highlights("src/main.rs", &lines, &texts, &colors);
        assert!(spans[0].is_empty(), "hunk headers stay plain");
        for (spans, text) in spans.iter().zip(&texts).skip(1) {
            assert!(!spans.is_empty(), "no colors in {text:?}");
            for (range, _) in spans {
                assert!(range.end <= text.len());
            }
        }
        let keyword = |index: usize, word: &str| {
            let start = texts[index].find(word).unwrap();
            spans[index].iter().any(|(range, _)| range.contains(&start))
        };
        assert!(keyword(1, "fn"));
        assert!(keyword(2, "let"));
        assert!(keyword(3, "\"two\""));
    }

    #[test]
    fn parses_change_blocks_from_zero_context_hunks() {
        let patch = "\
diff --git a/f.txt b/f.txt
index 1111111..2222222 100644
--- a/f.txt
+++ b/f.txt
@@ -5,3 +5,2 @@ fn main() {
-old
-other
+new
@@ -11,0 +11,2 @@
+added
+lines
@@ -20,2 +19,0 @@
-bye
-gone
\\ No newline at end of file
";
        let blocks = parse_change_blocks(patch);
        assert_eq!(
            blocks,
            [
                ChangeBlock {
                    first_line: 5,
                    lines: 2,
                    kind: ChangeKind::Changed,
                },
                ChangeBlock {
                    first_line: 11,
                    lines: 2,
                    kind: ChangeKind::Added,
                },
                ChangeBlock {
                    first_line: 20,
                    lines: 2,
                    kind: ChangeKind::Deleted,
                },
            ]
        );
        assert_eq!(
            parse_change_blocks("@@ -0,0 +1,3 @@\n+a\n+b\n+c\n"),
            [ChangeBlock {
                first_line: 1,
                lines: 3,
                kind: ChangeKind::Added,
            }]
        );
        assert_eq!(
            parse_change_blocks("@@ -1 +1 @@\nx\n"),
            [ChangeBlock {
                first_line: 1,
                lines: 1,
                kind: ChangeKind::Changed,
            }]
        );
        assert_eq!(
            parse_change_blocks("@@ -1,5 +0,0 @@\n-a\n"),
            [ChangeBlock {
                first_line: 1,
                lines: 5,
                kind: ChangeKind::Deleted,
            }]
        );
        assert!(parse_change_blocks("no hunks here\n+not a header\n").is_empty());
    }

    /// A new empty folder for a test, removed again when dropped.
    struct TestFolder(PathBuf);

    impl TestFolder {
        fn new(name: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            let path =
                std::env::temp_dir().join(format!("pi-gpui-{name}-{}-{nanos}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn write(&self, name: &str, text: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path
        }

        fn git(&self, arguments: &[&str]) {
            let output = Command::new("git")
                .arg("-C")
                .arg(&self.0)
                .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
                .args(["-c", "commit.gpgSign=false"])
                .args(arguments)
                .output()
                .unwrap();
            assert!(output.status.success(), "{arguments:?}: {output:?}");
        }
    }

    impl Drop for TestFolder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn block(kind: ChangeKind, first_line: u32, lines: u32) -> ChangeBlock {
        ChangeBlock {
            first_line,
            lines,
            kind,
        }
    }

    #[test]
    fn file_changes_reads_tracked_untracked_and_ignored_files() {
        use ChangeKind::{Added, Changed, Deleted};
        let repo = TestFolder::new("file-changes");
        repo.git(&["init", "-q"]);
        let file = repo.write("src/f.txt", "1\n2\n3\n4\n5\n");
        // Nothing is committed yet, so every line is new.
        assert_eq!(file_changes(&file, 5), [block(Added, 1, 5)]);
        repo.git(&["add", "."]);
        assert_eq!(file_changes(&file, 5), [block(Added, 1, 5)]);
        repo.git(&["commit", "-qm", "init"]);
        assert_eq!(file_changes(&file, 5), []);

        repo.write("src/f.txt", "1\n2\nX\n4\n");
        assert_eq!(
            file_changes(&file, 4),
            [block(Changed, 3, 1), block(Deleted, 5, 1)]
        );
        // Staged changes are changes since HEAD too.
        repo.git(&["add", "."]);
        assert_eq!(file_changes(&file, 4).len(), 2);

        let new = repo.write("new/new.txt", "a\nb\n");
        assert_eq!(file_changes(&new, 2), [block(Added, 1, 2)]);
        repo.write(".gitignore", "ignored.txt\n");
        let ignored = repo.write("ignored.txt", "x\n");
        assert_eq!(file_changes(&ignored, 1), []);

        let outside = TestFolder::new("file-changes-outside");
        let outside = outside.write("f.txt", "x\n");
        assert_eq!(file_changes(&outside, 1), []);
        assert_eq!(head_log(&outside), None);
        assert_eq!(file_changes(&repo.0.join("missing.txt"), 1), []);
    }

    #[test]
    fn file_changes_takes_the_name_literally() {
        let repo = TestFolder::new("file-changes-names");
        repo.git(&["init", "-q"]);
        // As a pattern `[id].txt` would match `i.txt` as well.
        let names = ["[id].txt", "i.txt", "-dash.txt", "żółw 🐢.txt"];
        for name in names {
            repo.write(name, "1\n2\n3\n");
        }
        repo.git(&["add", "."]);
        repo.git(&["commit", "-qm", "init"]);
        repo.write("i.txt", "changed\n2\n3\n");
        for name in ["[id].txt", "-dash.txt", "żółw 🐢.txt"] {
            assert_eq!(file_changes(&repo.0.join(name), 3), [], "{name}");
            let file = repo.write(name, "1\n2\nX\n");
            assert_eq!(
                file_changes(&file, 3),
                [block(ChangeKind::Changed, 3, 1)],
                "{name}"
            );
        }
    }

    #[test]
    fn file_changes_ignores_diff_settings_and_helpers_of_the_repository() {
        let repo = TestFolder::new("file-changes-config");
        repo.git(&["init", "-q"]);
        repo.write(".gitattributes", "*.txt diff=custom\n");
        let file = repo.write("f.txt", "1\n2\n3\n4\n5\n");
        repo.git(&["add", "."]);
        repo.git(&["commit", "-qm", "init"]);
        for (key, value) in [
            ("diff.interHunkContext", "10"),
            ("diff.custom.textconv", "echo converted; false"),
            ("diff.custom.command", "false"),
            ("diff.external", "false"),
            ("core.fsmonitor", "touch fsmonitor-ran; false"),
            ("color.diff", "always"),
        ] {
            repo.git(&["config", key, value]);
        }
        repo.write("f.txt", "X\n2\n3\n4\nX\n");
        assert_eq!(
            file_changes(&file, 5),
            [
                block(ChangeKind::Changed, 1, 1),
                block(ChangeKind::Changed, 5, 1)
            ]
        );
        assert!(!repo.0.join("fsmonitor-ran").exists());
    }

    #[test]
    fn head_log_changes_with_a_commit_in_a_linked_worktree() {
        let repo = TestFolder::new("head-log");
        repo.git(&["init", "-q"]);
        repo.write("f.txt", "1\n");
        repo.git(&["add", "."]);
        repo.git(&["commit", "-qm", "init"]);
        repo.git(&["worktree", "add", "-q", "linked"]);
        let linked = TestFolder(repo.0.join("linked"));
        let file = linked.write("f.txt", "2\n");
        let log = head_log(&file).unwrap();
        assert_ne!(Some(&log), head_log(&repo.0.join("f.txt")).as_ref());
        let before = fs::metadata(&log).unwrap().len();
        linked.git(&["commit", "-qam", "second"]);
        assert!(fs::metadata(&log).unwrap().len() > before);
        assert_eq!(file_changes(&file, 1), []);
    }

    #[cfg(unix)]
    #[test]
    fn file_changes_follows_a_link_into_another_repository() {
        let repo = TestFolder::new("file-changes-link");
        repo.git(&["init", "-q"]);
        let target = repo.write("f.txt", "1\n2\n");
        repo.git(&["add", "."]);
        repo.git(&["commit", "-qm", "init"]);
        fs::write(&target, "1\n").unwrap();
        let project = TestFolder::new("file-changes-project");
        let link = project.0.join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(file_changes(&link, 1), [block(ChangeKind::Deleted, 2, 1)]);
    }

    #[test]
    fn parses_modified_added_deleted_and_renamed_files() {
        let output = "\
diff --git a/src/main.rs b/src/main.rs
index 1111111..2222222 100644
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,3 +1,3 @@ fn main() {
 keep
-old
+new
\\ No newline at end of file
diff --git a/new.txt b/new.txt
new file mode 100644
index 0000000..3333333
--- /dev/null
+++ b/new.txt
@@ -0,0 +1 @@
+hello
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
diff --git a/a b.txt b/c d.txt
similarity index 100%
rename from a b.txt
rename to c d.txt
diff --git a/logo.png b/logo.png
index 4444444..5555555 100644
Binary files a/logo.png and b/logo.png differ
";
        let files = parse_diff(output);
        assert_eq!(files.len(), 5);
        assert_eq!(files[0].path, "src/main.rs");
        assert_eq!(files[0].status, FileStatus::Modified);
        assert_eq!((files[0].additions, files[0].deletions), (1, 1));
        assert_eq!(files[0].lines.len(), 4);
        assert_eq!(files[0].lines[0].kind, LineKind::Hunk);
        assert_eq!(
            (files[0].lines[1].old_line, files[0].lines[1].new_line),
            (Some(1), Some(1))
        );
        assert_eq!(files[0].lines[2].old_line, Some(2));
        assert_eq!(files[0].lines[3].new_line, Some(2));
        assert_eq!(files[1].status, FileStatus::Added);
        assert_eq!(files[1].additions, 1);
        assert_eq!(files[2].status, FileStatus::Deleted);
        assert_eq!(files[2].path, "gone.txt");
        assert_eq!(files[3].status, FileStatus::Renamed);
        assert_eq!(files[3].path, "c d.txt");
        assert_eq!(files[3].old_path.as_deref(), Some("a b.txt"));
        assert!(files[4].binary);
    }

    #[test]
    fn formats_review_comments_grouped_by_file() {
        let comment = |id, path: &str, line, side, text: &str, body: &str| ReviewComment {
            id,
            place: CommentPlace {
                path: path.into(),
                line,
                side,
                text: text.into(),
                staged: false,
                lost: false,
            },
            body: body.into(),
        };
        let prompt = format_review_prompt(&[
            comment(
                1,
                "src/a.rs",
                42,
                CommentSide::New,
                "  let x = `y`;",
                "Why?\nSay so.",
            ),
            comment(2, "my docs/b.md", 10, CommentSide::Old, "Old", "Keep this"),
            comment(3, "src/a.rs", 7, CommentSide::New, "", "Drop it"),
        ]);
        assert_eq!(
            prompt,
            "Review comments on the uncommitted changes:\n\n\
             @src/a.rs\n\
             - line 7: Drop it\n\
             - line 42, `let x = 'y';`: Why?\n  Say so.\n\n\
             @\"my docs/b.md\"\n\
             - line 10 (removed), `Old`: Keep this"
        );
    }

    #[test]
    fn comments_follow_their_line() {
        let diff = |start: u32, body: &str| {
            parse_diff(&format!(
                "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -{start},2 +{start},3 @@\n{body}"
            ))
        };
        let mut place = CommentPlace {
            path: "a.rs".into(),
            line: 5,
            side: CommentSide::New,
            text: "added".into(),
            staged: false,
            lost: false,
        };
        place.follow(&diff(4, " one\n+added\n two\n"));
        assert_eq!((place.line, place.lost), (5, false));
        // Lines came in above it.
        place.follow(&diff(9, " one\n+added\n two\n"));
        assert_eq!((place.line, place.lost), (10, false));
        // A removed line with the same text is another line.
        place.follow(&diff(9, " one\n-added\n two\n"));
        assert_eq!((place.line, place.lost), (10, true));
        place.follow(&diff(1, "+added\n"));
        assert_eq!((place.line, place.lost), (1, false));
        place.follow(&[]);
        assert!(place.lost);
    }

    #[test]
    fn a_panel_widens_only_when_there_is_room() {
        assert_eq!(widened(360., 900.), SPLIT_WIDTH);
        assert_eq!(widened(360., 500.), 500.);
        assert_eq!(widened(360., 400.), 360.);
        assert_eq!(widened(700., 760.), 700.);
    }

    #[test]
    fn split_rows_pair_removed_and_added_blocks() {
        let diff = parse_diff(
            "diff --git a/a.rs b/a.rs\n\
             --- a/a.rs\n\
             +++ b/a.rs\n\
             @@ -1,4 +1,5 @@\n\
             \x20keep\n\
             -old_a\n\
             -old_b\n\
             +new_a\n\
             \x20mid\n\
             +tail_a\n\
             +tail_b\n",
        );
        let rows = pair_split_rows(&diff[0].lines);
        assert_eq!(
            rows,
            vec![
                SplitRow::Hunk(0),
                SplitRow::Pair {
                    left: Some(1),
                    right: Some(1),
                },
                SplitRow::Pair {
                    left: Some(2),
                    right: Some(4),
                },
                SplitRow::Pair {
                    left: Some(3),
                    right: None,
                },
                SplitRow::Pair {
                    left: Some(5),
                    right: Some(5),
                },
                SplitRow::Pair {
                    left: None,
                    right: Some(6),
                },
                SplitRow::Pair {
                    left: None,
                    right: Some(7),
                },
            ]
        );
    }

    #[test]
    fn hunk_patch_preserves_headers_crlf_and_no_newline() {
        let diff = parse_diff(
            "diff --git a/a.txt b/a.txt\r\n\
             --- a/a.txt\r\n\
             +++ b/a.txt\r\n\
             @@ -1,2 +1,2 @@\r\n\
             -old\r\n\
             +new\r\n\
             \x20tail\r\n\
             \\ No newline at end of file\n",
        );
        let patch = diff[0].hunk_patch(0).expect("hunk 0 patch");
        assert!(patch.contains("diff --git a/a.txt b/a.txt\r\n"));
        assert!(patch.contains("-old\r\n+new\r\n"));
        assert!(patch.contains("\\ No newline at end of file\n"));
        assert!(diff[0].hunk_patch(1).is_none());
    }

    /// A new repository, and git in it.
    fn repository(name: &str) -> (PathBuf, impl Fn(&[&str]) -> String + use<>) {
        let dir = std::env::temp_dir().join(format!("pi-gpui-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let there = dir.clone();
        let run = move |args: &[&str]| {
            let out = place::git(&there, args).expect("git");
            let error = String::from_utf8_lossy(&out.stderr);
            assert!(out.success, "git {args:?} failed: {error}");
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        run(&["init", "-q"]);
        for (key, value) in [
            ("user.name", "Test"),
            ("user.email", "test@example.com"),
            ("core.autocrlf", "false"),
        ] {
            run(&["config", key, value]);
        }
        (dir, run)
    }

    #[test]
    fn stages_and_unstages_single_hunks() {
        let (dir, run) = repository("stage-hunks");

        // Two separated regions in a CRLF file so both LF and Windows CRLF are covered.
        let mut base = String::new();
        for i in 1..=20 {
            base.push_str(&format!("line {i}\r\n"));
        }
        std::fs::write(dir.join("file.txt"), &base).unwrap();
        run(&["add", "file.txt"]);
        run(&["commit", "-m", "init"]);

        let modified = base
            .replace("line 2\r\n", "line 2 edited\r\nline 2b added\r\n")
            .replace("line 19\r\n", "line 19 edited\r\n");
        std::fs::write(dir.join("file.txt"), &modified).unwrap();

        let initial = load_changes(&dir).unwrap().unwrap();
        assert!(initial.staged.is_empty());
        assert_eq!(initial.unstaged.len(), 1);
        assert_eq!(initial.unstaged[0].raw_hunks.len(), 2);

        // Stage the second hunk first (verifies line-offset handling against the index).
        let second_hunk = initial.unstaged[0].hunk_patch(1).unwrap();
        apply_hunk(&initial.root, &second_hunk, false).unwrap();

        let partial = load_changes(&dir).unwrap().unwrap();
        assert_eq!(partial.staged.len(), 1);
        assert_eq!(partial.staged[0].raw_hunks.len(), 1);
        assert_eq!(partial.unstaged.len(), 1);
        assert_eq!(partial.unstaged[0].raw_hunks.len(), 1);

        // Stage the remaining first hunk.
        let first_hunk = partial.unstaged[0].hunk_patch(0).unwrap();
        apply_hunk(&partial.root, &first_hunk, false).unwrap();

        let all_staged = load_changes(&dir).unwrap().unwrap();
        assert_eq!(all_staged.staged.len(), 1);
        assert_eq!(all_staged.staged[0].raw_hunks.len(), 2);
        assert!(all_staged.unstaged.is_empty());

        // Unstage the second hunk back to unstaged.
        let unstage_second = all_staged.staged[0].hunk_patch(1).unwrap();
        apply_hunk(&all_staged.root, &unstage_second, true).unwrap();

        let after_unstage = load_changes(&dir).unwrap().unwrap();
        assert_eq!(after_unstage.staged.len(), 1);
        assert_eq!(after_unstage.staged[0].raw_hunks.len(), 1);
        assert_eq!(after_unstage.unstaged.len(), 1);
        assert_eq!(after_unstage.unstaged[0].raw_hunks.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staging_a_file_takes_its_name_literally() {
        let (dir, run) = repository("stage-names");
        let names = ["[id].ts", "i.ts", "d.ts"];
        let write = |text: &str| {
            for name in names {
                std::fs::write(dir.join(name), text).unwrap();
            }
        };
        let staged = || run(&["diff", "--cached", "--name-only"]);
        write("one\n");
        // Before the first commit too.
        run(&["add", "."]);
        unstage_file(&dir, "[id].ts", None).unwrap();
        assert_eq!(run(&["ls-files"]), "d.ts\ni.ts\n");
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);

        write("two\n");
        stage_file(&dir, "[id].ts").unwrap();
        assert_eq!(staged(), "[id].ts\n");
        run(&["add", "."]);
        unstage_file(&dir, "[id].ts", None).unwrap();
        assert_eq!(staged(), "d.ts\ni.ts\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hunks_stage_whatever_the_git_settings_are() {
        let (dir, run) = repository("stage-settings");
        for (key, value) in [
            ("diff.noprefix", "true"),
            ("diff.context", "0"),
            ("apply.whitespace", "fix"),
            ("diff.up.textconv", "false"),
        ] {
            run(&["config", key, value]);
        }
        std::fs::write(dir.join(".gitattributes"), "*.txt diff=up\n").unwrap();
        std::fs::create_dir_all(dir.join("in")).unwrap();
        std::fs::write(dir.join("in/a.txt"), "one\ntwo\nthree\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);
        std::fs::write(dir.join("in/a.txt"), "one\n2  \nthree\n").unwrap();

        let changes = load_changes(&dir).unwrap().unwrap();
        let patch = changes.unstaged[0].hunk_patch(0).unwrap();
        apply_hunk(&changes.root, &patch, false).unwrap();
        assert_eq!(run(&["show", ":in/a.txt"]), "one\n2  \nthree\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hunk_that_would_stage_something_else_is_left_to_the_file() {
        // Read as UTF-8, the byte of "\u{e9}" in Latin-1 is lost.
        let (dir, run) = repository("stage-latin1");
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);
        std::fs::write(dir.join("a.txt"), b"one\ncaf\xe9\n").unwrap();
        let changes = load_changes(&dir).unwrap().unwrap();
        assert_eq!(changes.unstaged[0].raw_hunks.len(), 1);
        assert_eq!(changes.unstaged[0].hunk_patch(0), None);
        let _ = std::fs::remove_dir_all(&dir);

        let renamed = parse_diff(
            "diff --git a/a.txt b/b.txt\nsimilarity index 90%\nrename from a.txt\n\
             rename to b.txt\n--- a/a.txt\n+++ b/b.txt\n@@ -1 +1 @@\n-one\n+two\n",
        );
        assert_eq!(renamed[0].hunk_patch(0), None);
    }

    #[test]
    fn files_with_a_merge_conflict_stay_in_the_list() {
        let (dir, run) = repository("stage-conflict");
        let write = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
        write("a.txt", "one\n");
        write("b.txt", "one\n");
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);
        run(&["branch", "-m", "ours"]);
        run(&["checkout", "-qb", "theirs"]);
        write("b.txt", "theirs\n");
        run(&["commit", "-qam", "theirs"]);
        run(&["checkout", "-q", "ours"]);
        write("b.txt", "ours\n");
        run(&["commit", "-qam", "ours"]);
        assert!(!place::git(&dir, &["merge", "theirs"]).unwrap().success);
        write("a.txt", "two\n");

        let changes = load_changes(&dir).unwrap().unwrap();
        assert!(changes.staged.is_empty());
        let paths: Vec<_> = changes.unstaged.iter().map(|file| &file.path).collect();
        assert_eq!(paths, ["a.txt", "b.txt"]);
        // The other file's hunk ends where it should.
        assert!(changes.unstaged[0].raw_hunks[0].ends_with("-one\n+two\n"));
        assert!(changes.unstaged[1].additions > 0);
        assert_eq!(changes.unstaged[1].hunk_patch(0), None);
        stage_file(&changes.root, "b.txt").unwrap();
        let solved = load_changes(&dir).unwrap().unwrap();
        assert_eq!(solved.staged[0].path, "b.txt");
        assert_eq!(solved.unstaged.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_comment_goes_along_when_its_line_is_staged() {
        let diff = |staged, body: &str| {
            let mut files = parse_diff(&format!(
                "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,2 +1,3 @@\n{body}"
            ));
            files[0].staged = staged;
            files.remove(0)
        };
        let mut place = CommentPlace {
            path: "a.rs".into(),
            line: 2,
            side: CommentSide::New,
            text: "added".into(),
            staged: false,
            lost: false,
        };
        let staged = diff(true, " one\n+added\n");
        let unstaged = diff(false, " one\n+other\n");
        place.follow([&staged, &unstaged]);
        assert!(place.staged && !place.lost);
        // Line 2 of the other section is another line.
        assert!(place.is_at(&staged, (2, CommentSide::New)));
        assert!(!place.is_at(&unstaged, (2, CommentSide::New)));
    }

    #[test]
    fn first_changed_line_jumps_to_first_edit_and_skips_new_or_deleted_files() {
        let modified = parse_diff(
            "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n\
             @@ -10,3 +10,4 @@\n ctx1\n ctx2\n+added\n ctx3\n",
        );
        assert_eq!(modified[0].lines[0].new_line, Some(10));
        assert_eq!(modified[0].first_changed_line(), Some(12));

        let deletion_only = parse_diff(
            "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n\
             @@ -20,3 +20,2 @@\n ctx\n-gone\n ctx2\n",
        );
        assert_eq!(deletion_only[0].first_changed_line(), Some(21));

        let added = parse_diff(
            "diff --git a/new.rs b/new.rs\nnew file mode 100644\n\
             --- /dev/null\n+++ b/new.rs\n@@ -0,0 +1,2 @@\n+one\n+two\n",
        );
        assert_eq!(added[0].first_changed_line(), None);

        let deleted = parse_diff(
            "diff --git a/old.rs b/old.rs\ndeleted file mode 100644\n\
             --- a/old.rs\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-one\n-two\n",
        );
        assert_eq!(deleted[0].first_changed_line(), None);

        let renamed = parse_diff(
            "diff --git a/a.rs b/b.rs\nsimilarity index 100%\n\
             rename from a.rs\nrename to b.rs\n",
        );
        assert_eq!(renamed[0].first_changed_line(), None);
    }
}
