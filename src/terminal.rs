//! A terminal tab: the person's shell in a project's folder.
//!
//! `alacritty_terminal` runs the shell, understands what programs print and
//! keeps the screen with its history. This file feeds it keys, text and the
//! mouse and follows its events; `terminal/element.rs` draws the screen.
//! Keys and mouse work as in Zed's terminal.
//!
//! The shell reads and writes on a thread of its own. It never waits for the
//! interface: however much a program prints, there is at most one redraw per
//! `REDRAW_INTERVAL`, of the newest screen.

mod element;
mod find;
mod keys;
mod links;
mod process;

use std::borrow::Cow;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point as Cell, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::tty;
use alacritty_terminal::vte::ansi::{Color as AnsiColor, Rgb};
use futures::StreamExt as _;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use gpui::{
    AnyElement, App, Bounds, Context, Entity, EntityInputHandler, EventEmitter, ExternalPaths,
    FocusHandle, Focusable, KeyBinding, KeyDownEvent, Modifiers, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollWheelEvent, SharedString, Subscription,
    Task, UTF16Selection, Window, actions, div, point, px, size,
};

use crate::chat::{CloseFind, FindInSession, FindNext, FindPrevious, Submit};
use crate::text_input::{self, Copy, Paste, SelectAll, TextInput};
use crate::ui::prelude::*;
use crate::ui::{ScrollSource, Scrollbar};
use element::TerminalElement;
use find::{Found, Spot, Step as FindStep};
use keys::{Button as MouseKey, MouseAction};
use links::Link;

actions!(
    terminal,
    [
        AddToMessage,
        Clear,
        ScrollPageUp,
        ScrollPageDown,
        ScrollLineUp,
        ScrollLineDown,
        ScrollToTop,
        ScrollToBottom
    ]
);

/// Sends text to the shell for a key.
#[derive(Clone, PartialEq, Debug, gpui::Action)]
#[action(namespace = terminal, no_json)]
struct SendText(Cow<'static, str>);

pub const KEY_CONTEXT: &str = "Terminal";
const FIND_CONTEXT: &str = "FindInTerminal";
/// Lines kept above the screen.
const HISTORY: usize = 10_000;
const REDRAW_INTERVAL: Duration = Duration::from_millis(8);
/// Rest between two searches while output streams in.
const FIND_REFRESH_INTERVAL: Duration = Duration::from_millis(150);
/// The shell needs a moment to start a command after Enter, and a command to
/// become another one. Then it is looked at, and once more.
const LOOK_AFTER: [Duration; 2] = [Duration::from_millis(150), Duration::from_millis(850)];

pub fn bind_keys(cx: &mut App) {
    let context = Some(KEY_CONTEXT);
    let send = |keys: &str, text: &'static str| {
        KeyBinding::new(keys, SendText(Cow::Borrowed(text)), context)
    };
    cx.bind_keys([
        KeyBinding::new("shift-pageup", ScrollPageUp, context),
        KeyBinding::new("shift-pagedown", ScrollPageDown, context),
        KeyBinding::new("shift-up", ScrollLineUp, context),
        KeyBinding::new("shift-down", ScrollLineDown, context),
        KeyBinding::new("shift-home", ScrollToTop, context),
        KeyBinding::new("shift-end", ScrollToBottom, context),
        // A word back and forth, as shells know it.
        send("alt-left", "\x1bb"),
        send("alt-right", "\x1bf"),
        // Inside the find bar itself, Escape closes it and find navigation works.
        KeyBinding::new("escape", CloseFind, Some(FIND_CONTEXT)),
        KeyBinding::new(
            &crate::keys::binding("cmd-f"),
            FindInSession,
            Some(FIND_CONTEXT),
        ),
        KeyBinding::new(&crate::keys::binding("cmd-g"), FindNext, Some(FIND_CONTEXT)),
        KeyBinding::new(
            &crate::keys::binding("cmd-shift-g"),
            FindPrevious,
            Some(FIND_CONTEXT),
        ),
    ]);
    if cfg!(target_os = "macos") {
        cx.bind_keys([
            KeyBinding::new("cmd-c", Copy, context),
            KeyBinding::new("cmd-v", Paste, context),
            KeyBinding::new("cmd-a", SelectAll, context),
            KeyBinding::new("cmd-k", Clear, context),
            KeyBinding::new("cmd-f", FindInSession, context),
            KeyBinding::new("cmd-g", FindNext, context),
            KeyBinding::new("cmd-shift-g", FindPrevious, context),
            KeyBinding::new("cmd->", AddToMessage, context),
            KeyBinding::new("cmd-up", ScrollPageUp, context),
            KeyBinding::new("cmd-down", ScrollPageDown, context),
            KeyBinding::new("cmd-home", ScrollToTop, context),
            KeyBinding::new("cmd-end", ScrollToBottom, context),
            // What these do in every text field of a Mac.
            send("cmd-backspace", "\x15"),
            send("cmd-delete", "\x0b"),
            send("cmd-left", "\x01"),
            send("cmd-right", "\x05"),
            send("alt-delete", "\x1bd"),
            // Not characters worth typing, and Terminal.app users expect it.
            send("alt-b", "\x1bb"),
            send("alt-f", "\x1bf"),
        ]);
        return;
    }
    // Ctrl with a letter is for the shell here, not for the app; the app's
    // shortcuts that a terminal needs have Shift.
    cx.bind_keys(('a'..='z').map(|letter| {
        let code = char::from(letter as u8 - b'a' + 1);
        KeyBinding::new(
            &format!("ctrl-{letter}"),
            SendText(Cow::Owned(code.to_string())),
            context,
        )
    }));
    cx.bind_keys([
        KeyBinding::new("ctrl-shift-c", Copy, context),
        KeyBinding::new("ctrl-insert", Copy, context),
        KeyBinding::new("ctrl-shift-v", Paste, context),
        KeyBinding::new("shift-insert", Paste, context),
        KeyBinding::new("ctrl-shift-a", SelectAll, context),
        KeyBinding::new("ctrl-shift-f", FindInSession, context),
        KeyBinding::new("ctrl-shift-f", FindInSession, Some(FIND_CONTEXT)),
        KeyBinding::new("ctrl-shift-l", Clear, context),
        KeyBinding::new("ctrl-shift-w", crate::hub::CloseChat, context),
        KeyBinding::new("ctrl->", AddToMessage, context),
        KeyBinding::new("ctrl-shift-.", AddToMessage, context),
        KeyBinding::new("f3", FindNext, Some(FIND_CONTEXT)),
        KeyBinding::new("shift-f3", FindPrevious, Some(FIND_CONTEXT)),
    ]);
    if cfg!(target_os = "windows") {
        cx.bind_keys([
            KeyBinding::new("ctrl-v", Paste, context),
            KeyBinding::new("ctrl-c", Copy, Some("Terminal && selection")),
        ]);
    }
}

pub enum TerminalEvent {
    /// The title, or whether something runs, changed.
    Changed,
    /// The shell ended.
    Closed,
    /// Text for the message of the session in view.
    AddToMessage(String),
}

/// Takes the events of the emulator to the interface.
#[derive(Clone)]
struct Listener {
    events: UnboundedSender<Event>,
    /// A redraw is already on its way.
    waking: Arc<AtomicBool>,
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        match event {
            Event::Wakeup if self.waking.swap(true, Ordering::Relaxed) => {}
            Event::MouseCursorDirty | Event::CursorBlinkingChange => {}
            event => {
                self.events.unbounded_send(event).ok();
            }
        }
    }
}

type SharedTerm = Arc<FairMutex<Term<Listener>>>;

/// The size of the screen, in cells, and of a cell.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ScreenSize {
    columns: usize,
    lines: usize,
    cell: gpui::Size<Pixels>,
}

impl ScreenSize {
    fn window_size(self) -> WindowSize {
        let whole = |pixels: Pixels| f32::from(pixels).round() as u16;
        WindowSize {
            num_lines: self.lines as u16,
            num_cols: self.columns as u16,
            cell_width: whole(self.cell.width),
            cell_height: whole(self.cell.height),
        }
    }
}

impl Dimensions for ScreenSize {
    fn total_lines(&self) -> usize {
        self.lines
    }

    fn screen_lines(&self) -> usize {
        self.lines
    }

    fn columns(&self) -> usize {
        self.columns
    }
}

/// A running shell. Dropping it ends the shell and what runs in it.
struct Session {
    sender: EventLoopSender,
    probe: Option<process::Probe>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.sender.send(Msg::Shutdown).ok();
    }
}

/// Starts the shell. Blocks for as long as the system takes to start it.
fn start(
    project: &Path,
    size: ScreenSize,
    term: SharedTerm,
    listener: Listener,
) -> std::io::Result<Session> {
    let pty = tty::new(&process::options(project), size.window_size(), 0)?;
    #[cfg(unix)]
    let probe = {
        use std::os::fd::AsRawFd as _;
        // Another program the app starts must not keep the terminal open.
        // SAFETY: setting FD_CLOEXEC on a descriptor that is open.
        unsafe { libc::fcntl(pty.file().as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        let shell = pty.child().id();
        pty.file().try_clone().ok().map(|master| process::Probe {
            master: Arc::new(master),
            shell,
        })
    };
    #[cfg(target_os = "windows")]
    let probe = Some(process::Probe);
    let event_loop = EventLoop::new(term, listener, pty, true, false)?;
    let sender = event_loop.channel();
    event_loop.spawn();
    Ok(Session { sender, probe })
}

/// The find bar. What it found is as old as the last search; the marks on the
/// screen are looked up anew for every frame.
struct TerminalFind {
    input: Entity<TextInput>,
    query: String,
    /// `None` while the first search for the query runs.
    found: Option<Found>,
    current: Option<usize>,
    /// Something changed since the last search began. The next frame searches
    /// again, so a terminal nobody sees does not.
    stale: bool,
    /// A search runs, or rests before the next one may.
    busy: bool,
    /// The person went to another match while the lines were moving: show it
    /// again once it is known where it is.
    reveal: bool,
    search: Search,
    _input_subscription: Subscription,
    _language_subscription: Subscription,
}

/// A search in the background. Dropping it stops the work, too.
#[derive(Default)]
struct Search {
    cancelled: Arc<AtomicBool>,
    _task: Option<Task<()>>,
}

impl Drop for Search {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

pub struct TerminalView {
    project: PathBuf,
    focus_handle: FocusHandle,
    term: SharedTerm,
    listener: Listener,
    session: Option<Session>,
    /// `None` until the first frame; the shell starts with the right size.
    size: Option<ScreenSize>,
    /// Where the screen was drawn, for the mouse.
    origin: Point<Pixels>,
    /// What the program calls itself, for shells on other machines.
    title: Option<String>,
    /// The command in the foreground, as last seen.
    command: Option<String>,
    /// Rang while the person was elsewhere.
    bell: bool,
    /// The person typed something; see `ended`.
    typed: bool,
    exit_code: Option<i32>,
    /// Why there is no shell any more.
    ended: Option<SharedString>,
    /// Text an input method is still composing.
    composing: Option<String>,
    hovered_link: Option<Link>,
    /// The mouse went down on the screen and selects.
    selecting: bool,
    mouse_position: Point<Pixels>,
    /// Scrolled by less than a line so far.
    scroll_rest: Pixels,
    /// What the program was last told about the keyboard focus.
    reported_focus: bool,
    looking: bool,
    look_again: bool,
    find: Option<TerminalFind>,
    _start_task: Task<()>,
    _look_task: Task<()>,
    _events_task: Task<()>,
}

impl EventEmitter<TerminalEvent> for TerminalView {}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TerminalView {
    pub fn new(project: PathBuf, cx: &mut Context<Self>) -> Self {
        let (sender, events) = unbounded();
        let listener = Listener {
            events: sender,
            waking: Arc::default(),
        };
        let size = ScreenSize {
            columns: 80,
            lines: 24,
            cell: size(px(8.), px(16.)),
        };
        let config = Config {
            scrolling_history: HISTORY,
            ..Config::default()
        };
        let term = Term::new(config, &size, listener.clone());
        Self {
            project,
            focus_handle: cx.focus_handle(),
            term: Arc::new(FairMutex::new(term)),
            _events_task: Self::follow(events, listener.waking.clone(), cx),
            listener,
            session: None,
            size: None,
            origin: Point::default(),
            title: None,
            command: None,
            bell: false,
            typed: false,
            exit_code: None,
            ended: None,
            composing: None,
            hovered_link: None,
            selecting: false,
            mouse_position: Point::default(),
            scroll_rest: px(0.),
            reported_focus: false,
            looking: false,
            look_again: false,
            find: None,
            _start_task: Task::ready(()),
            _look_task: Task::ready(()),
        }
    }

    pub fn project(&self) -> &Path {
        &self.project
    }

    /// What runs here, for the tab: `cargo test`, else the shell.
    pub fn title(&self) -> String {
        if let Some(command) = &self.command {
            return command.clone();
        }
        match crate::remote_path::host(&self.project) {
            Some(host) => self.title.clone().unwrap_or_else(|| host.to_string()),
            None => process::shell_name(),
        }
    }

    pub fn is_running(&self) -> bool {
        self.command.is_some()
    }

    pub fn has_bell(&self) -> bool {
        self.bell
    }

    pub fn has_ended(&self) -> bool {
        self.ended.is_some()
    }

    /// The command closing this terminal would stop, looked up now.
    pub fn running_command(&self) -> Option<String> {
        self.session.as_ref()?.probe.as_ref()?.command()
    }

    fn follow(
        mut events: UnboundedReceiver<Event>,
        waking: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                let is_wakeup = matches!(event, Event::Wakeup);
                if is_wakeup {
                    waking.store(false, Ordering::Relaxed);
                }
                if this
                    .update(cx, |this, cx| this.on_event(event, cx))
                    .is_err()
                {
                    return;
                }
                if is_wakeup {
                    cx.background_executor().timer(REDRAW_INTERVAL).await;
                }
            }
        })
    }

    fn on_event(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::Wakeup => {
                self.look_at_command(cx);
                if let Some(find) = &mut self.find {
                    find.stale = true;
                }
                cx.notify();
            }
            Event::Title(title) => {
                self.title = Some(title).filter(|title| !title.trim().is_empty());
                cx.emit(TerminalEvent::Changed);
            }
            Event::ResetTitle => {
                self.title = None;
                cx.emit(TerminalEvent::Changed);
            }
            Event::Bell => {
                if !self.reported_focus {
                    self.bell = true;
                    cx.emit(TerminalEvent::Changed);
                }
            }
            Event::PtyWrite(text) => self.send(text.into_bytes()),
            Event::ClipboardStore(_, text) => crate::platform::write_clipboard(cx, text),
            // The emulator refuses to read the clipboard before asking.
            Event::ClipboardLoad(..) => {}
            Event::ColorRequest(index, answer) => {
                let set = self.term.lock().colors()[index];
                let color = set.unwrap_or_else(|| {
                    let color = element::indexed_color(index, &cx.theme().colors);
                    let color = gpui::Rgba::from(color);
                    let channel = |value: f32| (value * 255.).round() as u8;
                    Rgb {
                        r: channel(color.r),
                        g: channel(color.g),
                        b: channel(color.b),
                    }
                });
                self.send(answer(color).into_bytes());
            }
            Event::TextAreaSizeRequest(answer) => {
                if let Some(size) = self.size {
                    self.send(answer(size.window_size()).into_bytes());
                }
            }
            Event::ChildExit(status) => self.exit_code = status.code(),
            Event::Exit => self.shell_ended(cx),
            Event::MouseCursorDirty | Event::CursorBlinkingChange => {}
        }
    }

    /// The tab closes with its shell. It stays when the shell could not even
    /// start or the connection to the machine was lost, to show why; the code
    /// alone says little, as `exit` passes on that of the last command.
    fn shell_ended(&mut self, cx: &mut Context<Self>) {
        self.session = None;
        self.command = None;
        let failed = self.exit_code.filter(|code| *code != 0);
        /// What ssh ends with when it is ssh that failed.
        const SSH_FAILED: i32 = 255;
        let lost = crate::remote_path::is_remote(&self.project) && failed == Some(SSH_FAILED);
        match failed {
            Some(code) if !self.typed || lost => {
                self.ended = Some(t!("terminal-ended", code = code).into());
                cx.emit(TerminalEvent::Changed);
                cx.notify();
            }
            _ => cx.emit(TerminalEvent::Closed),
        }
    }

    /// Finds out which command has the keyboard, for the tab.
    fn look_at_command(&mut self, cx: &mut Context<Self>) {
        if self.looking {
            self.look_again = true;
            return;
        }
        let Some(probe) = self
            .session
            .as_ref()
            .and_then(|session| session.probe.clone())
        else {
            return;
        };
        self.looking = true;
        self._look_task = cx.spawn(async move |this, cx| {
            loop {
                for wait in LOOK_AFTER {
                    cx.background_executor().timer(wait).await;
                    let probe = probe.clone();
                    let command = cx.background_spawn(async move { probe.command() }).await;
                    let updated = this.update(cx, |this, cx| {
                        if this.session.is_some() && this.command != command {
                            this.command = command;
                            cx.emit(TerminalEvent::Changed);
                        }
                    });
                    if updated.is_err() {
                        return;
                    }
                }
                let again = this.update(cx, |this, _| {
                    this.looking = std::mem::take(&mut this.look_again);
                    this.looking
                });
                if !again.unwrap_or(false) {
                    return;
                }
            }
        });
    }

    /// The place on screen; the first time, the shell starts.
    fn set_layout(&mut self, origin: Point<Pixels>, size: ScreenSize, cx: &mut Context<Self>) {
        self.origin = origin;
        let old = self.size.replace(size);
        if old == Some(size) {
            return;
        }
        self.term.lock().resize(size);
        self.hovered_link = None;
        self.refresh_find(cx);
        if let Some(session) = &self.session {
            session.sender.send(Msg::Resize(size.window_size())).ok();
        }
        if old.is_some() {
            return;
        }
        let started = cx.background_spawn({
            let (project, term) = (self.project.clone(), self.term.clone());
            let listener = self.listener.clone();
            async move { start(&project, size, term, listener) }
        });
        self._start_task = cx.spawn(async move |this, cx| {
            let started = started.await;
            this.update(cx, |this, cx| {
                match started {
                    Ok(session) => {
                        // The window may have changed meanwhile.
                        if let Some(now) = this.size.filter(|now| *now != size) {
                            session.sender.send(Msg::Resize(now.window_size())).ok();
                        }
                        this.session = Some(session);
                    }
                    Err(error) => {
                        this.ended = Some(t!("terminal-failed", error = error.to_string()).into());
                        cx.emit(TerminalEvent::Changed);
                    }
                }
                cx.notify();
            })
            .ok();
        });
    }

    fn mode(&self) -> TermMode {
        *self.term.lock().mode()
    }

    /// Answers of the emulator and mouse events: nothing the person typed.
    fn send(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        let bytes = bytes.into();
        if let Some(session) = &self.session
            && !bytes.is_empty()
        {
            session.sender.send(Msg::Input(bytes)).ok();
        }
    }

    /// Typed or pasted: the screen goes back to the prompt.
    fn input(&mut self, bytes: impl Into<Cow<'static, [u8]>>, cx: &mut Context<Self>) {
        self.typed = true;
        {
            let mut term = self.term.lock();
            term.selection = None;
            term.scroll_display(Scroll::Bottom);
        }
        self.send(bytes);
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        // The input method has the keys while it composes.
        if self.composing.is_some() {
            return;
        }
        if let Some(bytes) = keys::encode(&event.keystroke, self.mode()) {
            self.input(bytes, cx);
            cx.stop_propagation();
        }
    }

    fn selected_text(&self) -> Option<String> {
        self.term
            .lock()
            .selection_to_string()
            .filter(|text| !text.is_empty())
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.selected_text() {
            crate::platform::write_clipboard(cx, text);
        }
    }

    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            let bytes = keys::paste(&text, self.mode());
            self.input(bytes, cx);
        }
    }

    /// Dropped files are typed as their paths, as in other terminals.
    fn drop_files(&mut self, files: &ExternalPaths, _: &mut Window, cx: &mut Context<Self>) {
        let quoted: Vec<String> = files.paths().iter().map(|path| quote_path(path)).collect();
        let bytes = keys::paste(&format!("{} ", quoted.join(" ")), self.mode());
        self.input(bytes, cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        let mut term = self.term.lock();
        let start = Cell::new(term.topmost_line(), Column(0));
        let end = Cell::new(term.bottommost_line(), term.last_column());
        let mut selection = Selection::new(SelectionType::Simple, start, Side::Left);
        selection.update(end, Side::Right);
        term.selection = Some(selection);
        cx.notify();
    }

    /// Leaves the line with the prompt, at the top.
    fn clear(&mut self, _: &Clear, _: &mut Window, cx: &mut Context<Self>) {
        let mut term = self.term.lock();
        // A full-screen program draws its own screen.
        if term.mode().contains(TermMode::ALT_SCREEN) {
            return;
        }
        term.selection = None;
        let lines = term.screen_lines() as i32;
        let grid = term.grid_mut();
        let above = grid.cursor.point.line.0.max(0) as usize;
        if above > 0 {
            grid.scroll_up::<AnsiColor>(&(Line(0)..Line(lines)), above);
            grid.cursor.point.line = Line(0);
        }
        grid.clear_history();
        drop(term);
        self.refresh_find(cx);
        cx.notify();
    }

    fn add_to_message(&mut self, _: &AddToMessage, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.selected_text() {
            let text = text.trim_end();
            cx.emit(TerminalEvent::AddToMessage(format!("```\n{text}\n```\n")));
        }
    }

    fn open_find(&mut self, _: &FindInSession, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.is_none() {
            let input = cx.new(|cx| TextInput::single_line(t!("terminal-find-placeholder"), cx));
            let input_subscription = cx.observe(&input, |this, _, cx| this.find_query_changed(cx));
            let language_subscription =
                cx.observe_global::<crate::i18n::UserLanguages>(|this, cx| {
                    if let Some(find) = &this.find {
                        find.input.update(cx, |input, cx| {
                            input.set_placeholder(t!("terminal-find-placeholder"), cx)
                        });
                    }
                    cx.notify();
                });
            self.find = Some(TerminalFind {
                input,
                query: String::new(),
                found: None,
                current: None,
                stale: false,
                busy: false,
                reveal: false,
                search: Search::default(),
                _input_subscription: input_subscription,
                _language_subscription: language_subscription,
            });
        }
        let seed = self
            .selected_text()
            .filter(|text| !text.contains('\n') && !text.contains('\r'));
        if let Some(find) = &mut self.find {
            let input = find.input.clone();
            if seed.is_some() {
                find.query.clear();
            }
            input.update(cx, |input, cx| {
                if let Some(seed) = seed {
                    input.set_text(seed, cx);
                }
                input.select_all_text(cx);
            });
            window.focus(&input.read(cx).focus_handle(cx));
        }
        cx.notify();
    }

    fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.take().is_some() {
            window.focus(&self.focus_handle);
            cx.notify();
        }
    }

    fn find_query_changed(&mut self, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else {
            return;
        };
        let query = find.input.read(cx).text().to_string();
        if find.query == query {
            return;
        }
        find.query = query;
        find.found = None;
        find.current = None;
        self.search(cx);
        cx.notify();
    }

    /// Searches again now, or as soon as the running search has rested.
    fn refresh_find(&mut self, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else {
            return;
        };
        if find.busy {
            find.stale = true;
        } else {
            self.search(cx);
        }
    }

    /// Searches everything for the query, in place of a search that still runs.
    fn search(&mut self, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else {
            return;
        };
        find.stale = false;
        find.busy = !find.query.is_empty();
        find.search = Search::default();
        if find.query.is_empty() {
            return;
        }
        let searching = cx.background_spawn({
            let (term, query) = (self.term.clone(), find.query.clone());
            let cancelled = find.search.cancelled.clone();
            async move {
                // The lock is free again when the search begins.
                let snapshot = find::Snapshot::new(&term.lock());
                Found::search(&snapshot, &query, &cancelled)
            }
        });
        find.search._task = Some(cx.spawn(async move |this, cx| {
            let Some(found) = searching.await else {
                return;
            };
            this.update(cx, |this, cx| this.apply_found(found, cx)).ok();
            cx.background_executor().timer(FIND_REFRESH_INTERVAL).await;
            this.update(cx, |this, cx| {
                if let Some(find) = &mut this.find {
                    find.busy = false;
                    if find.stale {
                        cx.notify();
                    }
                }
            })
            .ok();
        }));
    }

    fn apply_found(&mut self, found: Found, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else {
            return;
        };
        let mut term = self.term.lock();
        let reveal = match &find.found {
            None => {
                let bottom = term.screen_lines() as i32 - 1 - term.grid().display_offset() as i32;
                find.current = find::initial_match(&found.matches, Line(bottom));
                true
            }
            Some(older) => {
                find.current = match find.current {
                    Some(index) => found.follow(older, index),
                    None => found.matches.len().checked_sub(1),
                };
                std::mem::take(&mut find.reveal)
            }
        };
        if reveal && let Some(spot) = find.current.and_then(|index| found.spot(index)) {
            spot.reveal(&mut term);
        }
        find.found = Some(found);
        cx.notify();
    }

    fn find_step(&mut self, step: FindStep, cx: &mut Context<Self>) {
        let Some(find) = &mut self.find else {
            return;
        };
        let Some(found) = &find.found else {
            return;
        };
        find.current = find::step_match(find.current, found.matches.len(), step);
        if let Some(spot) = find.current.and_then(|index| found.spot(index)) {
            spot.reveal(&mut self.term.lock());
            find.reveal = find.stale;
        }
        cx.notify();
    }

    /// What to mark on the screen: the query and the match the person is at.
    fn find_marks(&self) -> Option<(&str, Option<Spot>)> {
        let find = self.find.as_ref().filter(|find| !find.query.is_empty())?;
        let spot = find
            .current
            .and_then(|index| find.found.as_ref()?.spot(index));
        Some((&find.query, spot))
    }

    fn render_find_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let find = self.find.as_ref()?;
        let colors = cx.theme().colors.clone();
        let total = find.found.as_ref().map_or(0, |found| found.matches.len());
        let label = find.found.as_ref().map(|found| {
            let current = find.current.unwrap_or(0) + 1;
            if total == 0 {
                t!("find-no-matches")
            } else if found.truncated {
                t!("file-find-count-more", current = current, total = total)
            } else {
                t!("file-find-count", current = current, total = total)
            }
        });
        let bar = h_flex()
            .id("terminal-find-bar")
            .occlude()
            .key_context(FIND_CONTEXT)
            .on_action(cx.listener(|this, _: &CloseFind, window, cx| this.close_find(window, cx)))
            .on_action(cx.listener(|this, _: &Submit, _, cx| this.find_step(FindStep::Next, cx)))
            .on_action(cx.listener(|this, _: &FindNext, _, cx| this.find_step(FindStep::Next, cx)))
            .on_action(cx.listener(|this, _: &text_input::Newline, _, cx| {
                this.find_step(FindStep::Previous, cx)
            }))
            .on_action(
                cx.listener(|this, _: &FindPrevious, _, cx| this.find_step(FindStep::Previous, cx)),
            )
            .w(px(340.))
            .min_w(px(0.))
            .gap(px(2.))
            .pl(px(10.))
            .pr(px(4.))
            .py(px(3.))
            .rounded(px(6.))
            .border_1()
            .border_color(colors.border)
            .bg(colors.elevated_surface_background)
            .shadow_md()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                Icon::new(IconName::Search)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(div().flex_1().min_w(px(0.)).child(find.input.clone()))
            .when_some(label, |this, label| {
                this.child(
                    Label::new(label)
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                )
            })
            .child(
                IconButton::new("terminal-find-previous", IconName::ArrowUp)
                    .icon_size(IconSize::Small)
                    .disabled(total == 0)
                    .tooltip(Tooltip::with_keys(t!("find-previous"), "⇧⏎"))
                    .on_click(cx.listener(|this, _, _, cx| this.find_step(FindStep::Previous, cx))),
            )
            .child(
                IconButton::new("terminal-find-next", IconName::ArrowDown)
                    .icon_size(IconSize::Small)
                    .disabled(total == 0)
                    .tooltip(Tooltip::with_keys(t!("find-next"), "⏎"))
                    .on_click(cx.listener(|this, _, _, cx| this.find_step(FindStep::Next, cx))),
            )
            .child(
                IconButton::new("terminal-find-close", IconName::Close)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::with_keys(t!("find-close"), "esc"))
                    .on_click(cx.listener(|this, _, window, cx| this.close_find(window, cx))),
            );
        Some(
            h_flex()
                .absolute()
                .top(px(8.))
                .left(px(16.))
                .right(px(16.))
                .justify_end()
                .child(bar)
                .into_any_element(),
        )
    }

    fn scroll(&mut self, scroll: Scroll, cx: &mut Context<Self>) {
        self.term.lock().scroll_display(scroll);
        cx.notify();
    }

    /// The cell under a point of the window, and which half of it. A point
    /// outside counts as the nearest cell.
    fn cell_at(&self, position: Point<Pixels>, display_offset: usize) -> Option<(Cell, Side)> {
        let size = self.size?;
        let column = f32::from(position.x - self.origin.x) / f32::from(size.cell.width);
        let line = f32::from(position.y - self.origin.y) / f32::from(size.cell.height);
        let column = column.clamp(0., size.columns as f32 - 0.01);
        let line = (line.max(0.) as usize).min(size.lines - 1);
        let side = if column.fract() < 0.5 {
            Side::Left
        } else {
            Side::Right
        };
        Some((
            Cell::new(
                Line(line as i32 - display_offset as i32),
                Column(column as usize),
            ),
            side,
        ))
    }

    /// Hands a mouse event to the program when it asked for them. With Shift
    /// the mouse always selects.
    fn report_mouse(
        &self,
        button: MouseKey,
        action: MouseAction,
        position: Point<Pixels>,
        modifiers: Modifiers,
    ) -> bool {
        let mode = self.mode();
        if modifiers.shift || !mode.intersects(TermMode::MOUSE_MODE) {
            return false;
        }
        if let Some((cell, _)) = self.cell_at(position, 0)
            && let Some(bytes) = keys::mouse(
                button,
                action,
                cell.column.0,
                cell.line.0 as usize,
                modifiers,
                mode,
            )
        {
            self.send(bytes);
        }
        true
    }

    fn on_mouse_down(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        if event.button == MouseButton::Left
            && event.modifiers.secondary()
            && let Some(link) = self.link_at(event.position)
        {
            cx.open_url(&link.address);
            return;
        }
        if let Some(button) = button_of(event.button)
            && self.report_mouse(button, MouseAction::Press, event.position, event.modifiers)
        {
            return;
        }
        if event.button != MouseButton::Left {
            return;
        }
        let mut term = self.term.lock();
        let Some((cell, side)) = self.cell_at(event.position, term.grid().display_offset()) else {
            return;
        };
        match &mut term.selection {
            // Shift+click goes on with the selection.
            Some(selection) if event.modifiers.shift => selection.update(cell, side),
            selection => {
                let kind = match event.click_count {
                    0 | 1 => SelectionType::Simple,
                    2 => SelectionType::Semantic,
                    _ => SelectionType::Lines,
                };
                *selection = Some(Selection::new(kind, cell, side));
            }
        }
        drop(term);
        self.selecting = true;
        cx.notify();
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, hovered: bool, cx: &mut Context<Self>) {
        self.mouse_position = event.position;
        if self.selecting && event.pressed_button == Some(MouseButton::Left) {
            let size = self.size.map_or(px(16.), |size| size.cell.height);
            let lines = self.size.map_or(0, |size| size.lines);
            let bottom = self.origin.y + size * lines as f32;
            // Dragged past an edge: the history comes along.
            let past = if event.position.y < self.origin.y {
                ((self.origin.y - event.position.y) / size).ceil() as i32
            } else if event.position.y > bottom {
                -((event.position.y - bottom) / size).ceil() as i32
            } else {
                0
            };
            let mut term = self.term.lock();
            if past != 0 {
                term.scroll_display(Scroll::Delta(past));
            }
            let cell = self.cell_at(event.position, term.grid().display_offset());
            if let (Some(selection), Some((cell, side))) = (&mut term.selection, cell) {
                selection.update(cell, side);
            }
            drop(term);
            cx.notify();
            return;
        }
        if !hovered {
            return;
        }
        let button = event.pressed_button.map_or(Some(MouseKey::None), button_of);
        if let Some(button) = button {
            self.report_mouse(button, MouseAction::Move, event.position, event.modifiers);
        }
        self.hover(event.modifiers, cx);
    }

    fn on_mouse_up(&mut self, event: &MouseUpEvent, hovered: bool, cx: &mut Context<Self>) {
        if event.button == MouseButton::Left && std::mem::take(&mut self.selecting) {
            // A click selects nothing.
            let mut term = self.term.lock();
            if term.selection.as_ref().is_some_and(Selection::is_empty) {
                term.selection = None;
            }
            cx.notify();
        } else if hovered && let Some(button) = button_of(event.button) {
            self.report_mouse(
                button,
                MouseAction::Release,
                event.position,
                event.modifiers,
            );
        }
    }

    fn on_scroll(&mut self, event: &ScrollWheelEvent, cx: &mut Context<Self>) {
        let Some(size) = self.size else {
            return;
        };
        let height = size.cell.height;
        // Lines a mouse wheel moves by; a trackpad sends pixels.
        self.scroll_rest += event.delta.pixel_delta(height * 3.).y;
        let lines = (self.scroll_rest / height).trunc() as i32;
        if lines == 0 {
            return;
        }
        self.scroll_rest -= height * lines as f32;
        let mode = self.mode();
        if !event.modifiers.shift && mode.intersects(TermMode::MOUSE_MODE) {
            let button = if lines > 0 {
                MouseKey::WheelUp
            } else {
                MouseKey::WheelDown
            };
            for _ in 0..lines.unsigned_abs() {
                self.report_mouse(button, MouseAction::Press, event.position, event.modifiers);
            }
        } else if !event.modifiers.shift
            && mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL)
        {
            // `less` and `man` have no history here: the wheel is arrow keys.
            let arrow = match (mode.contains(TermMode::APP_CURSOR), lines > 0) {
                (true, true) => "\x1bOA",
                (true, false) => "\x1bOB",
                (false, true) => "\x1b[A",
                (false, false) => "\x1b[B",
            };
            self.send(arrow.repeat(lines.unsigned_abs() as usize).into_bytes());
        } else {
            self.scroll(Scroll::Delta(lines), cx);
        }
    }

    fn link_at(&self, position: Point<Pixels>) -> Option<Link> {
        let term = self.term.lock();
        let (cell, _) = self.cell_at(position, term.grid().display_offset())?;
        links::at(&term, cell)
    }

    /// With ⌘ held, the link under the pointer is underlined.
    fn hover(&mut self, modifiers: Modifiers, cx: &mut Context<Self>) {
        let link = modifiers
            .secondary()
            .then(|| self.link_at(self.mouse_position))
            .flatten();
        if link != self.hovered_link {
            self.hovered_link = link;
            cx.notify();
        }
    }

    /// Tells a program that asked (`vim`) when the keyboard comes and goes.
    fn report_focus(&mut self, focused: bool, cx: &mut Context<Self>) {
        if self.reported_focus == focused {
            return;
        }
        self.reported_focus = focused;
        if self.mode().contains(TermMode::FOCUS_IN_OUT) {
            self.send(if focused {
                b"\x1b[I".as_slice()
            } else {
                b"\x1b[O"
            });
        }
        if focused && std::mem::take(&mut self.bell) {
            cx.emit(TerminalEvent::Changed);
        }
    }
}

fn button_of(button: MouseButton) -> Option<MouseKey> {
    match button {
        MouseButton::Left => Some(MouseKey::Left),
        MouseButton::Middle => Some(MouseKey::Middle),
        MouseButton::Right => Some(MouseKey::Right),
        MouseButton::Navigate(_) => None,
    }
}

/// A path as one word of the shell.
fn quote_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    let plain = |character: char| character.is_alphanumeric() || "/._-+:@%\\".contains(character);
    if text.chars().all(plain) {
        text.into_owned()
    } else if cfg!(target_os = "windows") {
        format!("\"{text}\"")
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

/// Text from the keyboard and from input methods. A terminal has no text to
/// edit, so there is only what is being composed.
impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let text = self.composing.as_ref()?;
        Some(0..text.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.composing = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composing = None;
        self.input(text.as_bytes().to_vec(), cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.composing = Some(text.to_string()).filter(|text| !text.is_empty());
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let cell = self.size?.cell;
        let cursor = self.term.lock().grid().cursor.point;
        let place = point(
            cell.width * cursor.column.0 as f32,
            cell.height * cursor.line.0 as f32,
        );
        Some(Bounds::new(self.origin + place, cell))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

/// The history, for the scrollbar.
struct History {
    term: SharedTerm,
    line_height: Pixels,
}

impl ScrollSource for History {
    fn overflow(&self) -> Pixels {
        self.line_height * self.term.lock().history_size() as f32
    }

    fn scroll_top(&self) -> Pixels {
        let term = self.term.lock();
        self.line_height * (term.history_size() - term.grid().display_offset()) as f32
    }

    fn set_scroll_top(&self, top: Pixels) {
        let mut term = self.term.lock();
        let from_top = (top / self.line_height).round() as i32;
        let wanted = term.history_size() as i32 - from_top;
        let now = term.grid().display_offset() as i32;
        term.scroll_display(Scroll::Delta(wanted - now));
    }
}

impl Render for TerminalView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors.clone();
        let has_selection = {
            let term = self.term.lock();
            let selection = term.selection.as_ref();
            selection.is_some_and(|selection| !selection.is_empty())
        };
        let add_button = (has_selection && !self.selecting).then(|| {
            div().absolute().right(px(16.)).bottom(px(10.)).child(
                Button::new("terminal-add", t!("terminal-add-to-message"))
                    .style(ButtonStyle::Filled)
                    .size(ButtonSize::Compact)
                    .tooltip(Tooltip::with_keys(t!("terminal-add-to-message"), "⌘>"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.add_to_message(&AddToMessage, window, cx)
                    })),
            )
        });
        let ended = self.ended.clone().map(|message| {
            h_flex()
                .flex_none()
                .gap(px(8.))
                .px(px(12.))
                .py(px(6.))
                .border_t_1()
                .border_color(colors.border_variant)
                .bg(colors.warning_background)
                .child(
                    Icon::new(IconName::Warning)
                        .size(IconSize::XSmall)
                        .color(Color::Warning),
                )
                .child(
                    div()
                        .min_w(px(0.))
                        .child(Label::new(message).size(LabelSize::Small)),
                )
        });
        if self
            .find
            .as_ref()
            .is_some_and(|find| find.stale && !find.busy)
        {
            self.search(cx);
        }
        let find_bar = self.render_find_bar(cx);
        let line_height = self.size.map_or(px(16.), |size| size.cell.height);
        v_flex()
            .id("terminal")
            .size_full()
            .bg(colors.editor_background)
            .on_action(cx.listener(Self::open_find))
            .on_action(cx.listener(|this, _: &FindNext, _, cx| this.find_step(FindStep::Next, cx)))
            .on_action(
                cx.listener(|this, _: &FindPrevious, _, cx| this.find_step(FindStep::Previous, cx)),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h(px(0.))
                    .child(
                        div()
                            .id("terminal-surface")
                            .key_context(if has_selection {
                                "Terminal selection"
                            } else {
                                KEY_CONTEXT
                            })
                            .track_focus(&self.focus_handle)
                            .size_full()
                            .on_key_down(cx.listener(Self::on_key_down))
                            .on_modifiers_changed(cx.listener(
                                |this, event: &gpui::ModifiersChangedEvent, _, cx| {
                                    this.hover(event.modifiers, cx)
                                },
                            ))
                            .on_action(cx.listener(|this, action: &SendText, _, cx| {
                                this.input(action.0.to_string().into_bytes(), cx)
                            }))
                            .on_action(cx.listener(Self::copy))
                            .on_action(cx.listener(Self::paste))
                            .on_action(cx.listener(Self::select_all))
                            .on_action(cx.listener(Self::clear))
                            .on_action(cx.listener(Self::add_to_message))
                            .on_action(cx.listener(|this, _: &ScrollPageUp, _, cx| {
                                this.scroll(Scroll::PageUp, cx)
                            }))
                            .on_action(cx.listener(|this, _: &ScrollPageDown, _, cx| {
                                this.scroll(Scroll::PageDown, cx)
                            }))
                            .on_action(cx.listener(|this, _: &ScrollLineUp, _, cx| {
                                this.scroll(Scroll::Delta(1), cx)
                            }))
                            .on_action(cx.listener(|this, _: &ScrollLineDown, _, cx| {
                                this.scroll(Scroll::Delta(-1), cx)
                            }))
                            .on_action(cx.listener(|this, _: &ScrollToTop, _, cx| {
                                this.scroll(Scroll::Top, cx)
                            }))
                            .on_action(cx.listener(|this, _: &ScrollToBottom, _, cx| {
                                this.scroll(Scroll::Bottom, cx)
                            }))
                            .on_drop(cx.listener(Self::drop_files))
                            .child(TerminalElement::new(cx.entity())),
                    )
                    .child(Scrollbar::new(
                        "terminal-scrollbar",
                        History {
                            term: self.term.clone(),
                            line_height,
                        },
                    ))
                    .children(find_bar)
                    .children(add_button),
            )
            .children(ended)
    }
}
