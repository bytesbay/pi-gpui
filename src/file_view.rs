//! A read-only file tab: the file read in the background, shown as text with
//! syntax highlighting in a virtualized list.

use std::io::Read as _;
use std::ops::Range;
use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, Hsla, KeyBinding, ListAlignment,
    ListState, SharedString, Subscription, Task, Window, actions, div, list, px,
};

use crate::selectable::{SelectableText, SpanStyle, TextSelection};
use crate::ui::AnimationTicker;
use crate::ui::prelude::*;

actions!(file_view, [CopySelection]);

const KEY_CONTEXT: &str = "FileView";
/// Larger files are not read into memory for the text view.
const MAX_TEXT_BYTES: u64 = 2 * 1024 * 1024;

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
}

#[derive(Clone, Debug, PartialEq)]
enum State {
    Loading,
    Text,
    Binary,
    TooLarge { bytes: u64 },
    Failed(String),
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
    animation: AnimationTicker,
    _load: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl FileView {
    pub fn new(path: PathBuf, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        let selection = cx.new(|_| TextSelection::new(focus_handle.clone()));
        let subscriptions = vec![
            cx.observe(&selection, |_, _, cx| cx.notify()),
            cx.observe_global::<crate::ui::Theme>(|this, cx| {
                this.rehighlight(cx);
                cx.notify();
            }),
            cx.observe_global::<crate::settings::Settings>(|_, cx| cx.notify()),
        ];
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
            animation: AnimationTicker::default(),
            _load: Task::ready(()),
            _subscriptions: subscriptions,
        };
        this.load(cx);
        this
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        self.state = State::Loading;
        let path = self.path.clone();
        let load = cx.background_spawn(async move { read_preview(&path) });
        self._load = cx.spawn(async move |this, cx| {
            let preview = load.await;
            this.update(cx, |this, cx| {
                this.apply(preview, cx);
                cx.notify();
            })
            .ok();
        });
        cx.notify();
    }

    fn apply(&mut self, preview: Preview, cx: &mut Context<Self>) {
        self.generation += 1;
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
                self.rehighlight(cx);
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
        }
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

    fn render_toolbar(&self, cx: &App) -> AnyElement {
        let colors = cx.theme().colors.clone();
        let path = self.path.clone();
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
            .child(
                Button::new("file-open-in-editor", t!("files-open-in-editor"))
                    .icon(IconName::File)
                    .on_click(move |_, _, _| crate::platform::open_in_editor(&path)),
            )
            .into_any_element()
    }

    fn render_body(&self, cx: &mut Context<Self>) -> AnyElement {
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
                megabytes = MAX_TEXT_BYTES / (1024 * 1024)
            )),
            State::Failed(error) => message(t!("file-read-failed", error = error)),
            State::Text if self.lines.is_empty() => message(t!("file-empty")),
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
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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
            .child(self.render_body(cx))
    }
}

/// What the viewer shows of a file read in the background.
fn read_preview(path: &Path) -> Preview {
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
        assert!(matches!(
            read_preview(&directory.join("missing.txt")),
            Preview::Failed(_)
        ));
        let _ = std::fs::remove_dir_all(&directory);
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
