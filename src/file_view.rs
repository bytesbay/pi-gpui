//! A read-only file tab: the file read in the background, shown as text with
//! syntax highlighting in a virtualized list, or as Markdown or an image.
//! SVG files also preview as an image, rendered from their source.

use std::io::Read as _;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use gpui::{
    AnyElement, App, Asset as _, Context, Entity, FocusHandle, Focusable, Hsla, KeyBinding,
    ListAlignment, ListState, ScrollHandle, SharedString, Subscription, Task, Window, actions, div,
    list, px,
};

use crate::markdown;
use crate::selectable::{SelectableText, SpanStyle, TextSelection};
use crate::ui::AnimationTicker;
use crate::ui::prelude::*;

actions!(file_view, [CopySelection]);

const KEY_CONTEXT: &str = "FileView";
/// Larger files are not read into memory for the text view.
const MAX_TEXT_BYTES: u64 = 2 * 1024 * 1024;
/// Larger images are not decoded.
const MAX_IMAGE_BYTES: u64 = 50 * 1024 * 1024;
/// How often the file is looked for changes on disk.
const WATCH_TICK: Duration = Duration::from_secs(1);
const WATCH_CHECK_TICKS: u32 = 5;

pub fn bind_keys(cx: &mut gpui::App) {
    cx.bind_keys([KeyBinding::new(
        &crate::keys::binding("cmd-c"),
        CopySelection,
        Some(KEY_CONTEXT),
    )]);
}

#[derive(Clone, Debug, PartialEq)]
enum Preview {
    Text(String),
    Binary,
    TooLarge { bytes: u64 },
    Failed(String),
    Image(Arc<gpui::RenderImage>),
    ImageFailed(String),
}

/// What tells whether a file changed on disk: its modification time and size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    length: u64,
}

impl FileStamp {
    fn read(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            modified: metadata.modified().ok(),
            length: metadata.len(),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
enum State {
    Loading,
    Text,
    Binary,
    TooLarge { bytes: u64 },
    Failed(String),
    Image(Arc<gpui::RenderImage>),
    ImageFailed(String),
}

pub struct FileView {
    path: PathBuf,
    state: State,
    text: SharedString,
    lines: Vec<SharedString>,
    spans: Vec<Vec<(Range<usize>, SpanStyle)>>,
    list: ListState,
    selection: Entity<TextSelection>,
    focus_handle: FocusHandle,
    generation: u64,
    /// Monotonic id of the newest file read; older reads are ignored.
    load_id: u64,
    stamp: Option<FileStamp>,
    preview: bool,
    markdown_nodes: Vec<markdown::Node>,
    markdown_scroll: ScrollHandle,
    animation: AnimationTicker,
    _load: Task<()>,
    _svg: Task<()>,
    _markdown: Task<()>,
    _watch: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl FileView {
    pub fn new(path: PathBuf, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        let link_base = path.parent().unwrap_or(Path::new("")).to_path_buf();
        let selection =
            cx.new(|_| TextSelection::new(focus_handle.clone()).with_link_base(link_base));
        let subscriptions = vec![
            cx.observe(&selection, |_, _, cx| cx.notify()),
            cx.observe_global::<crate::ui::Theme>(|this, cx| {
                this.rehighlight(cx);
                cx.notify();
            }),
            cx.observe_global::<crate::settings::Settings>(|_, cx| cx.notify()),
            cx.on_release(|this, cx| {
                if let State::Image(frame) = &this.state {
                    let frame = frame.clone();
                    cx.drop_image(frame, None);
                }
            }),
        ];
        let preview = is_svg(&path);
        let mut this = Self {
            path,
            state: State::Loading,
            text: SharedString::default(),
            lines: Vec::new(),
            spans: Vec::new(),
            list: ListState::new(0, ListAlignment::Top, px(400.)),
            selection,
            focus_handle,
            generation: 0,
            load_id: 0,
            stamp: None,
            preview,
            markdown_nodes: Vec::new(),
            markdown_scroll: ScrollHandle::new(),
            animation: AnimationTicker::default(),
            _load: Task::ready(()),
            _svg: Task::ready(()),
            _markdown: Task::ready(()),
            _watch: Task::ready(()),
            _subscriptions: subscriptions,
        };
        this.request_read(true, cx);
        this.start_watch(cx);
        this
    }

    fn request_read(&mut self, show_loading: bool, cx: &mut Context<Self>) {
        self.load_id += 1;
        let load_id = self.load_id;
        if show_loading {
            self.state = State::Loading;
        }
        let path = self.path.clone();
        let load = cx.background_spawn(async move { read_with_stamp(&path) });
        self._load = cx.spawn(async move |this, cx| {
            let (stamp, preview) = load.await;
            this.update(cx, |this, cx| {
                if !read_is_current(load_id, this.load_id) {
                    return;
                }
                this.stamp = stamp;
                this.apply(preview, cx);
                cx.notify();
            })
            .ok();
        });
        cx.notify();
    }

    /// Checks the file every few seconds and shows new content when it changes.
    fn start_watch(&mut self, cx: &mut Context<Self>) {
        self._watch = cx.spawn(async move |this, cx| {
            let mut ticks = 0u32;
            loop {
                cx.background_executor().timer(WATCH_TICK).await;
                ticks += 1;
                if !ticks.is_multiple_of(WATCH_CHECK_TICKS) {
                    continue;
                }
                let Ok(path) = this.update(cx, |this, _| this.path.clone()) else {
                    return;
                };
                let check = cx.background_spawn({
                    let path = path.clone();
                    async move { FileStamp::read(&path) }
                });
                let stamp = check.await;
                let changed = this
                    .update(cx, |this, _| stamp != this.stamp)
                    .unwrap_or(false);
                if !changed {
                    continue;
                }
                if this
                    .update(cx, |this, cx| this.request_read(false, cx))
                    .is_err()
                {
                    return;
                }
            }
        });
    }

    fn apply(&mut self, preview: Preview, cx: &mut Context<Self>) {
        let scroll = self.list.logical_scroll_top();
        let previous_image = match &self.state {
            State::Image(frame) => Some(frame.clone()),
            _ => None,
        };
        self.generation += 1;
        self._svg = Task::ready(());
        self._markdown = Task::ready(());
        self.selection
            .update(cx, |selection, cx| selection.clear(cx));
        match preview {
            Preview::Text(text) => {
                self.lines = split_lines(&text)
                    .into_iter()
                    .map(|line| SharedString::from(line.to_string()))
                    .collect();
                self.text = SharedString::from(text);
                self.state = State::Text;
                self.list.reset(self.lines.len());
                self.list.scroll_to(scroll);
                self.rehighlight(cx);
                if self.preview && is_svg(&self.path) && !self.lines.is_empty() {
                    self.render_svg(cx);
                } else if self.preview && is_markdown(&self.path) {
                    self.render_markdown(cx);
                }
            }
            Preview::Binary => {
                self.text = SharedString::default();
                self.lines.clear();
                self.spans.clear();
                self.state = State::Binary;
                self.list.reset(0);
            }
            Preview::TooLarge { bytes } => {
                self.text = SharedString::default();
                self.lines.clear();
                self.spans.clear();
                self.state = State::TooLarge { bytes };
                self.list.reset(0);
            }
            Preview::Failed(error) => {
                self.text = SharedString::default();
                self.lines.clear();
                self.spans.clear();
                self.state = State::Failed(error);
                self.list.reset(0);
            }
            Preview::Image(frame) => {
                self.text = SharedString::default();
                self.lines.clear();
                self.spans.clear();
                self.state = State::Image(frame);
                self.list.reset(0);
            }
            Preview::ImageFailed(error) => {
                self.text = SharedString::default();
                self.lines.clear();
                self.spans.clear();
                self.state = State::ImageFailed(error);
                self.list.reset(0);
            }
        }
        if let Some(frame) = previous_image {
            cx.drop_image(frame, None);
        }
    }

    /// Parses the Markdown in the background; the loading view shows meanwhile.
    fn render_markdown(&mut self, cx: &mut Context<Self>) {
        let generation = self.generation;
        self.state = State::Loading;
        let text = self.text.clone();
        self._markdown = cx.spawn(async move |this, cx| {
            let nodes = cx
                .background_spawn(async move { markdown::parse(text.as_ref()) })
                .await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.markdown_nodes = nodes;
                this.state = State::Text;
                cx.notify();
            })
            .ok();
        });
        cx.notify();
    }

    /// Renders the SVG source in the background and shows the picture, or the
    /// error that stopped it; the source stays in `self.text` for Source view.
    fn render_svg(&mut self, cx: &mut Context<Self>) {
        let generation = self.generation;
        self.state = State::Loading;
        // GPUI's own image loader renders SVG with usvg at 2x and converts to
        // the BGRA texture format, with the right scale factor.
        let load = gpui::ImageAssetLoader::load(gpui::Resource::from(self.path.clone()), cx);
        self._svg = cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(load).await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.state = match result {
                    Ok(frame) => State::Image(frame),
                    Err(error) => State::ImageFailed(error.to_string()),
                };
                cx.notify();
            })
            .ok();
        });
        cx.notify();
    }

    fn set_preview(&mut self, preview: bool, cx: &mut Context<Self>) {
        if self.preview == preview {
            return;
        }
        self.preview = preview;
        self._svg = Task::ready(());
        self._markdown = Task::ready(());
        self.generation += 1;
        self.selection
            .update(cx, |selection, cx| selection.clear(cx));
        match &self.state {
            State::Image(frame) => {
                let frame = frame.clone();
                self.state = State::Text;
                cx.drop_image(frame, None);
            }
            State::ImageFailed(_) if is_svg(&self.path) => {
                self.state = State::Text;
            }
            State::Loading if is_svg(&self.path) || is_markdown(&self.path) => {
                self.state = State::Text;
            }
            _ => {}
        }
        if preview {
            if is_svg(&self.path) && !self.lines.is_empty() {
                self.render_svg(cx);
            } else if is_markdown(&self.path) {
                self.render_markdown(cx);
            }
        }
        cx.notify();
    }

    fn rehighlight(&mut self, cx: &App) {
        if self.lines.is_empty() {
            self.spans.clear();
            return;
        }
        let language = self
            .path
            .extension()
            .and_then(|extension| extension.to_str());
        let highlights =
            crate::highlight::highlight(self.text.as_ref(), language, &cx.theme().colors.syntax);
        self.spans = match highlights {
            Some(spans) => line_spans(self.text.as_ref(), &spans)
                .into_iter()
                .map(|line| {
                    line.into_iter()
                        .map(|(range, color)| {
                            (
                                range,
                                SpanStyle {
                                    color: Some(color),
                                    ..SpanStyle::default()
                                },
                            )
                        })
                        .collect()
                })
                .collect(),
            None => vec![Vec::new(); self.lines.len()],
        };
    }

    fn copy_selection(&mut self, _: &CopySelection, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.selection.read(cx).selected_text() {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
        }
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let path = self.path.clone();
        let preview_toggle = (is_markdown(&self.path) || is_svg(&self.path)).then(|| {
            h_flex()
                .gap(px(2.))
                .child(
                    Button::new("file-preview-toggle", t!("file-preview"))
                        .size(ButtonSize::Compact)
                        .toggle_state(self.preview)
                        .on_click(cx.listener(|this, _, _, cx| this.set_preview(true, cx))),
                )
                .child(
                    Button::new("file-source-toggle", t!("file-source"))
                        .size(ButtonSize::Compact)
                        .toggle_state(!self.preview)
                        .on_click(cx.listener(|this, _, _, cx| this.set_preview(false, cx))),
                )
        });
        h_flex()
            .flex_none()
            .h(px(34.))
            .px(px(12.))
            .gap(px(8.))
            .border_b_1()
            .border_color(colors.border_variant)
            .bg(colors.panel_background)
            .child(
                div().flex_1().min_w(px(0.)).child(
                    Label::new(crate::sessions::display_path(&self.path))
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                ),
            )
            .children(preview_toggle)
            .child(
                Button::new("file-open-in-editor", t!("files-open-in-editor"))
                    .icon(IconName::File)
                    .on_click(move |_, _, _| crate::platform::open_in_editor(&path)),
            )
            .into_any_element()
    }

    fn render_body(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match &self.state {
            State::Loading => v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .gap(px(10.))
                .child(Spinner::new().size(IconSize::Large).color(Color::Muted))
                .child(LoadingLabel::new(t!("file-loading")))
                .into_any_element(),
            State::Binary => message(t!("file-binary")),
            State::TooLarge { .. } => message(t!(
                "file-too-large",
                megabytes = if crate::attachments::is_image(&self.path) {
                    MAX_IMAGE_BYTES
                } else {
                    MAX_TEXT_BYTES
                } / (1024 * 1024)
            )),
            State::Failed(error) => message(t!("file-read-failed", error = error)),
            State::ImageFailed(error) => message(t!("file-image-failed", error = error)),
            State::Image(frame) => div()
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .flex()
                .items_center()
                .justify_center()
                .p(px(12.))
                .child(
                    gpui::img(gpui::ImageSource::Render(frame.clone()))
                        .size_full()
                        .object_fit(gpui::ObjectFit::Contain),
                )
                .into_any_element(),
            State::Text if self.lines.is_empty() => message(t!("file-empty")),
            State::Text if is_markdown(&self.path) && self.preview => {
                let content = div().px(px(16.)).py(px(12.)).child(markdown::render(
                    &format!("file-md:{}", self.generation),
                    &self.markdown_nodes,
                    &self.selection,
                    self.path.parent(),
                    window,
                    cx,
                ));
                div()
                    .relative()
                    .flex_1()
                    .min_h(px(0.))
                    .child(
                        div()
                            .id("file-markdown-scroll")
                            .track_scroll(&self.markdown_scroll)
                            .size_full()
                            .overflow_y_scroll()
                            .child(content),
                    )
                    .child(Scrollbar::new(
                        "file-markdown-scrollbar",
                        self.markdown_scroll.clone(),
                    ))
                    .into_any_element()
            }
            State::Text => {
                let settings = crate::settings::Settings::get(cx);
                let font_size = px(settings.buffer_font_size);
                let line_height = px(settings.buffer_line_height());
                let lines = list(
                    self.list.clone(),
                    cx.processor(move |this, index: usize, _, _| {
                        let line = this.lines.get(index).cloned().unwrap_or_default();
                        let spans = this.spans.get(index).cloned().unwrap_or_default();
                        let text = if line.is_empty() {
                            SharedString::new_static(" ")
                        } else {
                            line
                        };
                        div()
                            .px(px(14.))
                            .child(
                                SelectableText::new(
                                    SharedString::from(format!(
                                        "file:{}:{}",
                                        this.generation, index
                                    )),
                                    text,
                                    &this.selection,
                                )
                                .text_size(font_size, line_height)
                                .monospace()
                                .spans(spans),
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
                    .child(Scrollbar::new("file-view-scrollbar", self.list.clone()))
                    .into_any_element()
            }
        }
    }
}

fn message(text: String) -> AnyElement {
    v_flex()
        .flex_1()
        .items_center()
        .justify_center()
        .px(px(24.))
        .child(
            div().text_center().child(
                Label::new(text)
                    .size(LabelSize::Small)
                    .color(Color::Placeholder),
            ),
        )
        .into_any_element()
}

impl Focusable for FileView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for FileView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors.clone();
        self.animation
            .set_active(matches!(self.state, State::Loading), cx);
        v_flex()
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::copy_selection))
            .size_full()
            .text_color(colors.text)
            .child(self.render_toolbar(cx))
            .child(self.render_body(window, cx))
    }
}

/// Whether a read started under `request` is still the newest one.
fn read_is_current(request: u64, latest: u64) -> bool {
    request == latest
}

fn is_markdown(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(extension.to_ascii_lowercase().as_str(), "md" | "markdown")
        })
}

fn is_svg(path: &Path) -> bool {
    crate::attachments::is_svg(path)
}

/// The file's stamp before reading it, and what the viewer shows of it.
fn read_with_stamp(path: &Path) -> (Option<FileStamp>, Preview) {
    let stamp = FileStamp::read(path);
    (stamp, read_preview(path))
}

/// What the viewer shows of a file read in the background.
fn read_preview(path: &Path) -> Preview {
    if crate::attachments::is_image(path) {
        return read_image(path);
    }
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) => return Preview::Failed(error.to_string()),
    };
    let length = match file.metadata() {
        Ok(metadata) => metadata.len(),
        Err(error) => return Preview::Failed(error.to_string()),
    };
    if length > MAX_TEXT_BYTES {
        return Preview::TooLarge { bytes: length };
    }
    let mut bytes = Vec::with_capacity(length as usize);
    if let Err(error) = file.take(MAX_TEXT_BYTES + 1).read_to_end(&mut bytes) {
        return Preview::Failed(error.to_string());
    }
    if bytes.len() as u64 > MAX_TEXT_BYTES {
        return Preview::TooLarge {
            bytes: bytes.len() as u64,
        };
    }
    if bytes.contains(&0) {
        return Preview::Binary;
    }
    Preview::Text(String::from_utf8_lossy(&bytes).into_owned())
}

fn read_image(path: &Path) -> Preview {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) => return Preview::Failed(error.to_string()),
    };
    let length = match file.metadata() {
        Ok(metadata) => metadata.len(),
        Err(error) => return Preview::Failed(error.to_string()),
    };
    if length > MAX_IMAGE_BYTES {
        return Preview::TooLarge { bytes: length };
    }
    let mut bytes = Vec::with_capacity(length as usize);
    if let Err(error) = file.take(MAX_IMAGE_BYTES + 1).read_to_end(&mut bytes) {
        return Preview::Failed(error.to_string());
    }
    if bytes.len() as u64 > MAX_IMAGE_BYTES {
        return Preview::TooLarge {
            bytes: bytes.len() as u64,
        };
    }
    let decoded = match image::load_from_memory(&bytes) {
        Ok(decoded) => decoded,
        Err(error) => return Preview::ImageFailed(error.to_string()),
    };
    let mut pixels = decoded.into_rgba8();
    // GPUI textures are BGRA.
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Preview::Image(Arc::new(gpui::RenderImage::new(vec![image::Frame::new(
        pixels,
    )])))
}

/// Splits text into lines without the line endings; a trailing newline ends
/// the last line instead of starting an empty one.
fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let body = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text);
    body.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect()
}

/// The syntax color ranges of each line, relative to that line.
fn line_spans(text: &str, spans: &[(Range<usize>, Hsla)]) -> Vec<Vec<(Range<usize>, Hsla)>> {
    let mut result = Vec::new();
    let mut offset = 0;
    for line in split_lines(text) {
        let start = offset;
        let end = start + line.len();
        let first = spans.partition_point(|(range, _)| range.end <= start);
        result.push(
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
                .collect(),
        );
        offset = end;
        if text[offset..].starts_with("\r\n") {
            offset += 2;
        } else if text[offset..].starts_with('\n') {
            offset += 1;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let directory = std::env::temp_dir().join(format!(
            "pi-gpui-view-{}-{nanos}-{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn preview_reads_text_and_rejects_binary_and_large_files() {
        let directory = temp_dir("preview");
        let text = directory.join("notes.txt");
        std::fs::write(&text, "hello\nworld\n").unwrap();
        assert_eq!(read_preview(&text), Preview::Text("hello\nworld\n".into()));
        let binary = directory.join("image.bin");
        std::fs::write(&binary, b"abc\0def").unwrap();
        assert_eq!(read_preview(&binary), Preview::Binary);
        let big = directory.join("big.txt");
        std::fs::write(&big, vec![b'a'; (MAX_TEXT_BYTES + 1) as usize]).unwrap();
        assert_eq!(
            read_preview(&big),
            Preview::TooLarge {
                bytes: MAX_TEXT_BYTES + 1
            }
        );
        let svg = directory.join("icon.svg");
        let source =
            "<svg xmlns=\"http://www.w3.org/2000/svg\"><rect width=\"4\" height=\"4\"/></svg>\n";
        std::fs::write(&svg, source).unwrap();
        assert_eq!(read_preview(&svg), Preview::Text(source.into()));
        assert!(matches!(
            read_preview(&directory.join("missing.txt")),
            Preview::Failed(_)
        ));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn stamp_changes_with_the_file_on_disk() {
        let directory = temp_dir("stamp");
        let file = directory.join("log.txt");
        std::fs::write(&file, "one").unwrap();
        let first = FileStamp::read(&file).unwrap();
        std::fs::write(&file, "one two").unwrap();
        let second = FileStamp::read(&file).unwrap();
        assert_ne!(first, second);
        let _ = std::fs::remove_file(&file);
        assert_eq!(FileStamp::read(&file), None);
        assert_ne!(FileStamp::read(&file), Some(second));
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn older_reads_are_stale() {
        assert!(read_is_current(3, 3));
        assert!(!read_is_current(2, 3));
    }

    #[test]
    fn lines_ignore_line_endings_and_the_last_newline() {
        assert_eq!(split_lines(""), Vec::<&str>::new());
        assert_eq!(split_lines("a\nb\n"), vec!["a", "b"]);
        assert_eq!(split_lines("a\r\nb\r\n"), vec!["a", "b"]);
        assert_eq!(split_lines("\n"), vec![""]);
        assert_eq!(split_lines("a\n\nb"), vec!["a", "", "b"]);
    }

    #[test]
    fn rust_code_lines_keep_their_syntax_colors() {
        let colors = crate::ui::SyntaxColors::github_dark();
        let code = "// note\nfn main() { let s = \"hi\"; }\n";
        let spans = crate::highlight::highlight(code, Some("rust"), &colors).unwrap();
        let lines = line_spans(code, spans.as_slice());
        assert_eq!(lines.len(), 2);
        let color_at = |spans: &[(Range<usize>, Hsla)], offset: usize| {
            spans
                .iter()
                .find(|(range, _)| range.contains(&offset))
                .map(|(_, color)| *color)
        };
        assert_eq!(color_at(&lines[0], 3), Some(colors.comment));
        assert_eq!(color_at(&lines[1], 0), Some(colors.keyword));
    }
}
