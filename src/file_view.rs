//! A read-only file tab: the file read in the background, shown as text with
//! syntax highlighting in a virtualized list, or as Markdown or an image.
//! SVG files also preview as an image, rendered from their source.

use std::io::{Cursor, Read as _};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use gpui::{
    AnyElement, App, Asset as _, Context, Entity, FocusHandle, Focusable, Hsla, KeyBinding,
    ListAlignment, ListOffset, ListState, Pixels, ScrollHandle, SharedString, Subscription, Task,
    TextRun, Window, actions, div, list, point, px,
};

use crate::markdown;
use crate::selectable::{SelectableText, SpanStyle, TextSelection};
use crate::ui::prelude::*;
use crate::ui::{AnimationTicker, SyntaxColors};

actions!(file_view, [CopySelection]);

const KEY_CONTEXT: &str = "FileView";
/// Larger files are not read into memory for the text view.
const MAX_TEXT_BYTES: u64 = 2 * 1024 * 1024;
/// Larger images are not decoded.
const MAX_IMAGE_BYTES: u64 = 50 * 1024 * 1024;
/// A wider or taller picture does not fit a texture of gpui's atlas, and
/// decoding it would only take memory.
const MAX_PICTURE_SIDE: f32 = 16_384.;
/// gpui renders an SVG at twice its size (`SMOOTH_SVG_SCALE_FACTOR`).
const SVG_SCALE: f32 = 2.;
/// A longer line is shown as several rows, so a minified file lays out only
/// the rows on screen instead of one huge line.
const MAX_ROW_BYTES: usize = 2_000;
/// How often the file of the tab on screen is looked for changes on disk.
const WATCH_INTERVAL: Duration = Duration::from_secs(2);
/// Left and right padding of a text row.
const ROW_PADDING: f32 = 14.;
/// Extra room beside the widest row when lines scroll sideways.
const UNWRAPPED_WIDTH_SLACK: f32 = 24.;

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
    ImageTooLarge,
    ImageFailed(String),
}

/// Text split into the rows of the list, with the syntax colors of each row.
#[derive(Default)]
struct TextRows {
    rows: Vec<SharedString>,
    spans: Vec<Vec<(Range<usize>, SpanStyle)>>,
    /// Widest row in monospace cells, for the unwrapped width.
    max_columns: usize,
}

impl TextRows {
    /// Splits and highlights `text`; slow for large files, so it runs in the
    /// background.
    fn new(text: &str, language: Option<&str>, colors: &SyntaxColors) -> Self {
        let ranges = row_ranges(text);
        let max_columns = ranges
            .iter()
            .map(|range| display_columns(&text[range.clone()]))
            .max()
            .unwrap_or(0);
        let spans = match crate::highlight::highlight_uncached(text, language, colors) {
            Some(highlights) => row_spans(&ranges, &highlights)
                .into_iter()
                .map(|row| {
                    row.into_iter()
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
            None => vec![Vec::new(); ranges.len()],
        };
        let rows = ranges
            .into_iter()
            .map(|range| SharedString::from(text[range].to_string()))
            .collect();
        Self {
            rows,
            spans,
            max_columns,
        }
    }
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
    ImageTooLarge,
    ImageFailed(String),
}

pub struct FileView {
    path: PathBuf,
    state: State,
    text: SharedString,
    text_rows: TextRows,
    list: ListState,
    selection: Entity<TextSelection>,
    focus_handle: FocusHandle,
    generation: u64,
    /// Monotonic id of the newest file read; older reads are ignored.
    load_id: u64,
    /// A read is in flight: the watch waits for it instead of starting another.
    reading: bool,
    stamp: Option<FileStamp>,
    /// The tab is on screen; only then is the file watched.
    shown: bool,
    preview: bool,
    wrap: bool,
    h_scroll: ScrollHandle,
    /// Measured width of one monospace character: (generation, font size, width).
    character_width: Option<(u64, f32, Pixels)>,
    markdown_nodes: Vec<markdown::Node>,
    /// The Markdown preview: one row per top-level block.
    markdown_list: ListState,
    animation: AnimationTicker,
    _load: Task<()>,
    _highlight: Task<()>,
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
            text_rows: TextRows::default(),
            list: ListState::new(0, ListAlignment::Top, px(400.)),
            selection,
            focus_handle,
            generation: 0,
            load_id: 0,
            reading: false,
            stamp: None,
            shown: false,
            preview,
            wrap: true,
            h_scroll: ScrollHandle::new(),
            character_width: None,
            markdown_nodes: Vec::new(),
            markdown_list: ListState::new(0, ListAlignment::Top, px(400.)),
            animation: AnimationTicker::default(),
            _load: Task::ready(()),
            _highlight: Task::ready(()),
            _svg: Task::ready(()),
            _markdown: Task::ready(()),
            _watch: Task::ready(()),
            _subscriptions: subscriptions,
        };
        this.request_read(true, cx);
        this
    }

    fn request_read(&mut self, show_loading: bool, cx: &mut Context<Self>) {
        self.load_id += 1;
        let load_id = self.load_id;
        self.reading = true;
        if show_loading {
            self.state = State::Loading;
        }
        let path = self.path.clone();
        let colors = cx.theme().colors.syntax;
        let load = cx.background_spawn(async move {
            let (stamp, preview) = read_with_stamp(&path);
            let text_rows = match &preview {
                Preview::Text(text) => TextRows::new(text, language(&path), &colors),
                _ => TextRows::default(),
            };
            (stamp, preview, text_rows)
        });
        self._load = cx.spawn(async move |this, cx| {
            let (stamp, preview, text_rows) = load.await;
            this.update(cx, |this, cx| {
                if !read_is_current(load_id, this.load_id) {
                    return;
                }
                this.reading = false;
                this.stamp = stamp;
                this.apply(preview, text_rows, cx);
                cx.notify();
            })
            .ok();
        });
        cx.notify();
    }

    /// The hub calls this as the tab comes on screen or leaves it. The file is
    /// looked at right away and then every few seconds while on screen, so
    /// hidden tabs never wake the app.
    pub fn set_shown(&mut self, shown: bool, cx: &mut Context<Self>) {
        if self.shown == shown {
            return;
        }
        self.shown = shown;
        self._watch = if shown {
            self.watch(cx)
        } else {
            Task::ready(())
        };
    }

    fn watch(&self, cx: &mut Context<Self>) -> Task<()> {
        let path = self.path.clone();
        cx.spawn(async move |this, cx| {
            loop {
                let check = cx.background_spawn({
                    let path = path.clone();
                    async move { FileStamp::read(&path) }
                });
                let stamp = check.await;
                let watched = this.update(cx, |this, cx| {
                    if !this.reading && stamp != this.stamp {
                        this.request_read(false, cx);
                    }
                });
                if watched.is_err() {
                    return;
                }
                cx.background_executor().timer(WATCH_INTERVAL).await;
            }
        })
    }

    fn apply(&mut self, preview: Preview, text_rows: TextRows, cx: &mut Context<Self>) {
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
                self.text = SharedString::from(text);
                self.text_rows = text_rows;
                self.state = State::Text;
                self.list.reset(self.text_rows.rows.len());
                self.list.scroll_to(scroll);
                if self.preview && is_svg(&self.path) && !self.text_rows.rows.is_empty() {
                    self.render_svg(cx);
                } else if self.preview && is_markdown(&self.path) {
                    self.render_markdown(cx);
                }
            }
            Preview::Binary => {
                self.text = SharedString::default();
                self.text_rows = TextRows::default();
                self.state = State::Binary;
                self.list.reset(0);
            }
            Preview::TooLarge { bytes } => {
                self.text = SharedString::default();
                self.text_rows = TextRows::default();
                self.state = State::TooLarge { bytes };
                self.list.reset(0);
            }
            Preview::Failed(error) => {
                self.text = SharedString::default();
                self.text_rows = TextRows::default();
                self.state = State::Failed(error);
                self.list.reset(0);
            }
            Preview::Image(frame) => {
                self.text = SharedString::default();
                self.text_rows = TextRows::default();
                self.state = State::Image(frame);
                self.list.reset(0);
            }
            Preview::ImageTooLarge => {
                self.text = SharedString::default();
                self.text_rows = TextRows::default();
                self.state = State::ImageTooLarge;
                self.list.reset(0);
            }
            Preview::ImageFailed(error) => {
                self.text = SharedString::default();
                self.text_rows = TextRows::default();
                self.state = State::ImageFailed(error);
                self.list.reset(0);
            }
        }
        if let Some(frame) = previous_image {
            cx.drop_image(frame, None);
        }
    }

    /// Parses the Markdown and finds its pictures in the background; the
    /// loading view shows meanwhile.
    fn render_markdown(&mut self, cx: &mut Context<Self>) {
        let generation = self.generation;
        self.state = State::Loading;
        let text = self.text.clone();
        let base = self.path.parent().unwrap_or(Path::new("")).to_path_buf();
        self._markdown = cx.spawn(async move |this, cx| {
            let nodes = cx
                .background_spawn(async move {
                    let mut nodes = markdown::parse(text.as_ref());
                    markdown::resolve_images(&mut nodes, &mut |source| {
                        local_picture(&base, source)
                    });
                    nodes
                })
                .await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                // A reload keeps the place in the document.
                let scroll = this.markdown_list.logical_scroll_top();
                this.markdown_list.reset(nodes.len());
                this.markdown_list.scroll_to(scroll);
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
        let source = self.text.clone();
        // GPUI's own image loader renders SVG with usvg at 2x and converts to
        // the BGRA texture format, with the right scale factor.
        let load = gpui::ImageAssetLoader::load(gpui::Resource::from(self.path.clone()), cx);
        self._svg = cx.spawn(async move |this, cx| {
            let state = cx
                .background_spawn(async move {
                    match svg_size(source.as_bytes()) {
                        Ok((width, height)) if !picture_fits(width, height) => State::ImageTooLarge,
                        Ok(_) => match load.await {
                            Ok(frame) => State::Image(frame),
                            Err(error) => State::ImageFailed(error.to_string()),
                        },
                        Err(error) => State::ImageFailed(error),
                    }
                })
                .await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.state = state;
                cx.notify();
            })
            .ok();
        });
        cx.notify();
    }

    fn set_wrap(&mut self, wrap: bool, cx: &mut Context<Self>) {
        if self.wrap == wrap {
            return;
        }
        self.wrap = wrap;
        let top = self.list.logical_scroll_top();
        self.h_scroll.set_offset(point(px(0.), px(0.)));
        self.list.reset(self.text_rows.rows.len());
        self.list.scroll_to(ListOffset {
            item_ix: top.item_ix,
            offset_in_item: px(0.),
        });
        cx.notify();
    }

    /// Width of one monospace character in the buffer font, cached per font size.
    fn character_width(&mut self, window: &Window, cx: &App) -> Pixels {
        let settings = crate::settings::Settings::get(cx);
        let size = settings.buffer_font_size;
        if let Some((generation, cached_size, width)) = self.character_width
            && generation == self.generation
            && cached_size == size
        {
            return width;
        }
        let mut font = window.text_style().font();
        font.family = settings.buffer_font_family.clone();
        let run = TextRun {
            len: 1,
            font,
            color: Hsla::default(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let width = window
            .text_system()
            .shape_line(SharedString::new_static("m"), px(size), &[run], None)
            .width;
        self.character_width = Some((self.generation, size, width));
        width
    }

    /// Width of the widest row, with its padding, when lines do not wrap.
    fn unwrapped_width(&mut self, window: &Window, cx: &App) -> Pixels {
        let columns = self.text_rows.max_columns.max(1);
        (self.character_width(window, cx) * columns + px(2. * ROW_PADDING + UNWRAPPED_WIDTH_SLACK))
            .max(px(0.))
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
            State::ImageFailed(_) | State::ImageTooLarge if is_svg(&self.path) => {
                self.state = State::Text;
            }
            State::Loading if is_svg(&self.path) || is_markdown(&self.path) => {
                self.state = State::Text;
            }
            _ => {}
        }
        if preview {
            if is_svg(&self.path) && !self.text_rows.rows.is_empty() {
                self.render_svg(cx);
            } else if is_markdown(&self.path) {
                self.render_markdown(cx);
            }
        }
        cx.notify();
    }

    /// Colors the text again for a new theme, in the background.
    fn rehighlight(&mut self, cx: &mut Context<Self>) {
        if self.text.is_empty() {
            return;
        }
        let load_id = self.load_id;
        let text = self.text.clone();
        let path = self.path.clone();
        let colors = cx.theme().colors.syntax;
        self._highlight = cx.spawn(async move |this, cx| {
            let text_rows = cx
                .background_spawn(
                    async move { TextRows::new(text.as_ref(), language(&path), &colors) },
                )
                .await;
            this.update(cx, |this, cx| {
                // A newer read brings its own colors.
                if this.load_id == load_id {
                    this.text_rows = text_rows;
                    cx.notify();
                }
            })
            .ok();
        });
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
        let wrap_toggle = (matches!(self.state, State::Text)
            && !(is_markdown(&self.path) && self.preview))
            .then(|| {
                Button::new("file-wrap-toggle", t!("file-wrap"))
                    .size(ButtonSize::Compact)
                    .toggle_state(self.wrap)
                    .tooltip(Tooltip::text(if self.wrap {
                        t!("file-wrap-hint-on")
                    } else {
                        t!("file-wrap-hint-off")
                    }))
                    .on_click(cx.listener(|this, _, _, cx| this.set_wrap(!this.wrap, cx)))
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
            .children(wrap_toggle)
            .child(
                Button::new("file-open-in-editor", t!("files-open-in-editor"))
                    .icon(IconName::File)
                    .on_click(move |_, _, _| crate::platform::open_in_editor(&path)),
            )
            .into_any_element()
    }

    fn render_body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let wrap = self.wrap;
        let unwrapped_width = if wrap {
            px(0.)
        } else {
            self.unwrapped_width(window, cx)
        };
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
            State::ImageTooLarge => message(t!("file-image-too-large")),
            State::ImageFailed(error) => message(t!("file-image-failed", error = error)),
            // At its own size, made smaller to fit, never larger.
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
                        .max_w_full()
                        .max_h_full()
                        .object_fit(gpui::ObjectFit::Contain),
                )
                .into_any_element(),
            State::Text if self.text_rows.rows.is_empty() => message(t!("file-empty")),
            State::Text if is_markdown(&self.path) && self.preview => {
                let blocks = list(
                    self.markdown_list.clone(),
                    cx.processor(move |this, index: usize, window, cx| {
                        div()
                            .px(px(16.))
                            .child(markdown::render_node(
                                &format!("file-md:{}", this.generation),
                                &this.markdown_nodes,
                                index,
                                &this.selection,
                                window,
                                cx,
                            ))
                            .into_any_element()
                    }),
                )
                .size_full()
                .py(px(12.));
                div()
                    .relative()
                    .flex_1()
                    .min_h(px(0.))
                    .child(blocks)
                    .child(Scrollbar::new(
                        "file-markdown-scrollbar",
                        self.markdown_list.clone(),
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
                        let line = this.text_rows.rows.get(index).cloned().unwrap_or_default();
                        let spans = this.text_rows.spans.get(index).cloned().unwrap_or_default();
                        let text = if line.is_empty() {
                            SharedString::new_static(" ")
                        } else {
                            line
                        };
                        let text = SelectableText::new(
                            SharedString::from(format!("file:{}:{}", this.generation, index)),
                            text,
                            &this.selection,
                        )
                        .text_size(font_size, line_height)
                        .monospace()
                        .spans(spans);
                        div()
                            .px(px(ROW_PADDING))
                            .child(if wrap { text } else { text.no_wrap() })
                            .into_any_element()
                    }),
                )
                .size_full()
                .py(px(8.));
                if wrap {
                    div()
                        .relative()
                        .flex_1()
                        .min_h(px(0.))
                        .child(lines)
                        .child(Scrollbar::new("file-view-scrollbar", self.list.clone()))
                        .into_any_element()
                } else {
                    let mut scroller = div()
                        .id("file-view-scroll")
                        .size_full()
                        .overflow_x_scroll()
                        .track_scroll(&self.h_scroll)
                        .child(div().h_full().min_w(unwrapped_width).child(lines));
                    // Vertical wheel scrolling must keep moving the list.
                    scroller.style().restrict_scroll_to_axis = Some(true);
                    div()
                        .relative()
                        .flex_1()
                        .min_h(px(0.))
                        .child(scroller)
                        .child(Scrollbar::new("file-view-scrollbar", self.list.clone()))
                        .into_any_element()
                }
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

/// The syntax `crate::highlight` looks up for the file: its extension.
fn language(path: &Path) -> Option<&str> {
    path.extension().and_then(|extension| extension.to_str())
}

/// The file's stamp before reading it, and what the viewer shows of it.
fn read_with_stamp(path: &Path) -> (Option<FileStamp>, Preview) {
    let stamp = FileStamp::read(path);
    (stamp, read_preview(path))
}

/// What the viewer shows of a file read in the background.
fn read_preview(path: &Path) -> Preview {
    // Opening a FIFO or a device could block the reading thread for good.
    match std::fs::metadata(path) {
        Ok(metadata) if !metadata.is_file() => {
            return Preview::Failed("not a regular file".to_string());
        }
        Ok(_) => {}
        Err(error) => return Preview::Failed(error.to_string()),
    }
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
    let reader = |bytes| image::ImageReader::new(Cursor::new(bytes)).with_guessed_format();
    // The header tells the size, before any pixels are decoded.
    match reader(&bytes).map(|reader| reader.into_dimensions()) {
        Ok(Ok((width, height))) if !picture_fits(width as f32, height as f32) => {
            return Preview::ImageTooLarge;
        }
        Ok(Ok(_)) => {}
        Ok(Err(error)) => return Preview::ImageFailed(error.to_string()),
        Err(error) => return Preview::ImageFailed(error.to_string()),
    }
    let decoded = match reader(&bytes).map(|reader| reader.decode()) {
        Ok(Ok(decoded)) => decoded,
        Ok(Err(error)) => return Preview::ImageFailed(error.to_string()),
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

/// Whether a picture of this many pixels can be shown.
fn picture_fits(width: f32, height: f32) -> bool {
    width <= MAX_PICTURE_SIDE && height <= MAX_PICTURE_SIDE
}

/// The size in pixels gpui renders an SVG at. An SVG declares any size it
/// likes, and rendering a huge one would allocate gigabytes.
fn svg_size(source: &[u8]) -> Result<(f32, f32), String> {
    let tree = usvg::Tree::from_data(source, &usvg::Options::default())
        .map_err(|error| error.to_string())?;
    let size = tree.size();
    Ok((size.width() * SVG_SCALE, size.height() * SVG_SCALE))
}

/// The picture a Markdown image in a document in `base` shows: a local
/// raster image or SVG small enough to show. Links to the web stay links.
fn local_picture(base: &Path, source: &str) -> Option<PathBuf> {
    let source = source.trim();
    if source.is_empty() || has_url_scheme(source) {
        return None;
    }
    // An absolute `source` replaces `base`.
    let path = base.join(source).canonicalize().ok()?;
    let metadata = std::fs::metadata(&path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let fits = if is_svg(&path) {
        metadata.len() <= MAX_TEXT_BYTES
            && std::fs::read(&path)
                .ok()
                .and_then(|source| svg_size(&source).ok())
                .is_some_and(|(width, height)| picture_fits(width, height))
    } else if crate::attachments::is_image(&path) {
        metadata.len() <= MAX_IMAGE_BYTES
            && image::image_dimensions(&path)
                .is_ok_and(|(width, height)| picture_fits(width as f32, height as f32))
    } else {
        false
    };
    fits.then_some(path)
}

/// `https://…`, `data:…` and other scheme links are never local paths.
fn has_url_scheme(source: &str) -> bool {
    let Some((scheme, _)) = source.split_once(':') else {
        return false;
    };
    // A Windows drive letter (`C:\…`) is one character.
    if scheme.len() <= 1 || scheme.contains(['/', '\\']) {
        return false;
    }
    scheme
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || "+.-_".contains(character))
}

/// The rows of the text view as byte ranges of `text`: a line without its
/// line ending, or a piece of `MAX_ROW_BYTES` of a longer one. A trailing
/// newline ends the last line instead of starting an empty one.
fn row_ranges(text: &str) -> Vec<Range<usize>> {
    let mut rows = Vec::new();
    let mut line_start = 0;
    while line_start < text.len() {
        let newline = text[line_start..]
            .find('\n')
            .map_or(text.len(), |offset| line_start + offset);
        let line_end = if text[line_start..newline].ends_with('\r') {
            newline - 1
        } else {
            newline
        };
        let mut start = line_start;
        loop {
            let mut end = (start + MAX_ROW_BYTES).min(line_end);
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            rows.push(start..end);
            if end >= line_end {
                break;
            }
            start = end;
        }
        line_start = newline + 1;
    }
    rows
}

/// A rough number of monospace cells: a tab is four, a non-ASCII character two.
fn display_columns(text: &str) -> usize {
    text.chars()
        .map(|character| match character {
            '\t' => 4,
            character if character.is_ascii_control() => 0,
            character if character.is_ascii() => 1,
            _ => 2,
        })
        .sum()
}

/// The syntax color ranges of each row, relative to that row. `spans` are
/// sorted and do not overlap.
fn row_spans(
    rows: &[Range<usize>],
    spans: &[(Range<usize>, Hsla)],
) -> Vec<Vec<(Range<usize>, Hsla)>> {
    rows.iter()
        .map(|row| {
            let first = spans.partition_point(|(range, _)| range.end <= row.start);
            spans[first..]
                .iter()
                .take_while(|(range, _)| range.start < row.end)
                .map(|(range, color)| {
                    (
                        range.start.max(row.start) - row.start..range.end.min(row.end) - row.start,
                        *color,
                    )
                })
                .filter(|(range, _)| !range.is_empty())
                .collect()
        })
        .collect()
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
        // Not opened: a FIFO there would block the reading thread.
        assert_eq!(
            read_preview(&directory),
            Preview::Failed("not a regular file".into())
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn odd_text_files_read_without_panics() {
        let directory = temp_dir("odd");
        let cases: [(&str, &[u8], &[&str]); 4] = [
            ("empty.txt", b"", &[]),
            ("no-newline.txt", b"one\ntwo", &["one", "two"]),
            ("crlf.txt", b"one\r\ntwo\r\n", &["one", "two"]),
            ("latin1.txt", b"caf\xe9\n", &["caf\u{fffd}"]),
        ];
        for (name, bytes, rows) in cases {
            let file = directory.join(name);
            std::fs::write(&file, bytes).unwrap();
            let Preview::Text(text) = read_preview(&file) else {
                panic!("{name} is not text");
            };
            let text_rows = TextRows::new(&text, Some("txt"), &SyntaxColors::github_dark());
            assert_eq!(text_rows.rows, rows.to_vec(), "{name}");
            assert_eq!(text_rows.spans.len(), rows.len(), "{name}");
        }
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn pictures_too_large_for_a_texture_are_not_decoded() {
        let directory = temp_dir("pictures");
        let wide = directory.join("wide.png");
        image::RgbaImage::new(MAX_PICTURE_SIDE as u32 + 1, 1)
            .save(&wide)
            .unwrap();
        assert_eq!(read_preview(&wide), Preview::ImageTooLarge);
        let small = directory.join("small.png");
        image::RgbaImage::new(3, 2).save(&small).unwrap();
        assert!(matches!(read_preview(&small), Preview::Image(_)));

        let svg = |size: u32| {
            format!(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{size}\" height=\"{size}\"/>"
            )
        };
        assert_eq!(svg_size(svg(64).as_bytes()), Ok((128., 128.)));
        let (width, height) = svg_size(svg(200_000).as_bytes()).unwrap();
        assert!(!picture_fits(width, height));
        assert!(svg_size(b"not svg").is_err());
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn markdown_shows_only_local_pictures_that_fit() {
        let directory = temp_dir("markdown");
        let png = directory.join("cat.png");
        image::RgbaImage::new(2, 2).save(&png).unwrap();
        let svg = directory.join("icon.svg");
        std::fs::write(
            &svg,
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"8\" height=\"8\"/>",
        )
        .unwrap();
        let huge = directory.join("huge.svg");
        std::fs::write(
            &huge,
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"90000\" height=\"8\"/>",
        )
        .unwrap();
        std::fs::write(directory.join("notes.txt"), b"x").unwrap();
        assert_eq!(
            local_picture(&directory, "https://example.com/cat.png"),
            None
        );
        assert_eq!(
            local_picture(&directory, "data:image/png;base64,AAAA"),
            None
        );
        assert_eq!(local_picture(&directory, "notes.txt"), None);
        assert_eq!(local_picture(&directory, "missing.png"), None);
        assert_eq!(local_picture(&directory, "huge.svg"), None);
        assert_eq!(
            local_picture(&directory, "cat.png"),
            Some(png.canonicalize().unwrap())
        );
        assert_eq!(
            local_picture(&directory, " icon.svg "),
            Some(svg.canonicalize().unwrap())
        );
        assert_eq!(
            local_picture(Path::new("/elsewhere"), &png.display().to_string()),
            Some(png.canonicalize().unwrap())
        );
        assert!(!has_url_scheme("C:\\pictures\\cat.png"));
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
    fn rows_ignore_line_endings_and_the_last_newline() {
        let rows = |text: &str| -> Vec<String> {
            row_ranges(text)
                .into_iter()
                .map(|range| text[range].to_string())
                .collect()
        };
        assert_eq!(rows(""), Vec::<String>::new());
        assert_eq!(rows("a\nb\n"), ["a", "b"]);
        assert_eq!(rows("a\r\nb\r\n"), ["a", "b"]);
        assert_eq!(rows("\n"), [""]);
        assert_eq!(rows("a\n\nb"), ["a", "", "b"]);
        assert_eq!(rows("a\n\n"), ["a", ""]);
    }

    #[test]
    fn long_lines_split_into_rows_on_character_boundaries() {
        // "é" is two bytes: the first row cannot end inside the last one.
        let line = format!("{}é{}", "a".repeat(MAX_ROW_BYTES - 1), "b".repeat(10));
        let text = format!("{line}\nnext");
        let rows = row_ranges(&text);
        assert_eq!(
            rows,
            [
                0..MAX_ROW_BYTES - 1,
                MAX_ROW_BYTES - 1..line.len(),
                line.len() + 1..text.len()
            ]
        );
        let huge = "x".repeat(MAX_ROW_BYTES * 3 + 5);
        assert_eq!(row_ranges(&huge).len(), 4);
    }

    #[test]
    fn widest_row_sets_the_unwrapped_columns() {
        let colors = SyntaxColors::github_dark();
        assert_eq!(display_columns("hello"), 5);
        assert_eq!(display_columns("a\tb"), 6);
        assert_eq!(display_columns("日本語"), 6);
        let rows = TextRows::new("ab\n\tindented\n", None, &colors);
        assert_eq!(rows.max_columns, 12);
        let long = "x".repeat(MAX_ROW_BYTES + 10);
        let rows = TextRows::new(&long, None, &colors);
        assert_eq!(rows.rows.len(), 2);
        assert_eq!(rows.max_columns, MAX_ROW_BYTES);
        let cjk = "日".repeat(700);
        let rows = TextRows::new(&cjk, None, &colors);
        assert_eq!(rows.max_columns, 666 * 2);
    }

    #[test]
    fn rust_code_rows_keep_their_syntax_colors() {
        let colors = crate::ui::SyntaxColors::github_dark();
        let code = "// note\r\nfn main() { let s = \"hi\"; }\n";
        let spans = crate::highlight::highlight_uncached(code, Some("rs"), &colors).unwrap();
        let rows = row_spans(&row_ranges(code), &spans);
        assert_eq!(rows.len(), 2);
        let color_at = |spans: &[(Range<usize>, Hsla)], offset: usize| {
            spans
                .iter()
                .find(|(range, _)| range.contains(&offset))
                .map(|(_, color)| *color)
        };
        assert_eq!(color_at(&rows[0], 3), Some(colors.comment));
        assert_eq!(color_at(&rows[1], 0), Some(colors.keyword));
        // Colors stop at the row's end, before the line ending.
        assert!(
            rows[0]
                .iter()
                .all(|(range, _)| range.end <= "// note".len())
        );
    }
}
