//! What a key, a mouse button or a paste is for the program in a terminal:
//! the sequences xterm sends, which every terminfo entry `xterm-256color`
//! describes.

use alacritty_terminal::term::TermMode;
use gpui::{Keystroke, Modifiers};

/// The bytes for a key that is not plain text. `None` leaves it to the input
/// method, which types the character.
pub fn encode(keystroke: &Keystroke, mode: TermMode) -> Option<Vec<u8>> {
    let Modifiers {
        control,
        alt,
        shift,
        platform,
        ..
    } = keystroke.modifiers;
    // ⌘ and the Windows key are for the app and the system.
    if platform {
        return None;
    }
    let key = keystroke.key.as_str();
    let with_alt = |bytes: &[u8]| {
        let mut all = Vec::with_capacity(bytes.len() + 1);
        if alt {
            all.push(0x1b);
        }
        all.extend_from_slice(bytes);
        Some(all)
    };
    match key {
        // Shift+Enter is a line feed: pi and other agents take it as a new
        // line in the message.
        "enter" if shift => return Some(b"\n".to_vec()),
        "enter" => return with_alt(b"\r"),
        "tab" if shift => return Some(b"\x1b[Z".to_vec()),
        "tab" => return with_alt(b"\t"),
        "escape" => return with_alt(b"\x1b"),
        // As in Zed: Ctrl+Backspace deletes a word.
        "backspace" if control => return Some(vec![0x17]),
        "backspace" => return with_alt(&[0x7f]),
        "space" if control => return with_alt(&[0]),
        _ => {}
    }

    // Shift, Alt and Ctrl as xterm counts them.
    let modifier = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(control);
    let letter = match key {
        "up" => Some('A'),
        "down" => Some('B'),
        "right" => Some('C'),
        "left" => Some('D'),
        "end" => Some('F'),
        "home" => Some('H'),
        _ => None,
    };
    if let Some(letter) = letter {
        return Some(if modifier > 1 {
            format!("\x1b[1;{modifier}{letter}").into_bytes()
        } else if mode.contains(TermMode::APP_CURSOR) {
            format!("\x1bO{letter}").into_bytes()
        } else {
            format!("\x1b[{letter}").into_bytes()
        });
    }
    let function = match key {
        "f1" => Some('P'),
        "f2" => Some('Q'),
        "f3" => Some('R'),
        "f4" => Some('S'),
        _ => None,
    };
    if let Some(letter) = function {
        return Some(if modifier > 1 {
            format!("\x1b[1;{modifier}{letter}").into_bytes()
        } else {
            format!("\x1bO{letter}").into_bytes()
        });
    }
    let number = match key {
        "insert" => Some(2),
        "delete" => Some(3),
        "pageup" => Some(5),
        "pagedown" => Some(6),
        "f5" => Some(15),
        "f6" => Some(17),
        "f7" => Some(18),
        "f8" => Some(19),
        "f9" => Some(20),
        "f10" => Some(21),
        "f11" => Some(23),
        "f12" => Some(24),
        _ => None,
    };
    if let Some(number) = number {
        return Some(if modifier > 1 {
            format!("\x1b[{number};{modifier}~").into_bytes()
        } else {
            format!("\x1b[{number}~").into_bytes()
        });
    }

    let mut characters = key.chars();
    let (Some(character), None) = (characters.next(), characters.next()) else {
        return None;
    };
    // AltGr is Ctrl+Alt on Windows and types a character.
    let types = control && alt && keystroke.key_char.is_some();
    if control && !types {
        let code = match character.to_ascii_lowercase() {
            letter @ 'a'..='z' => letter as u8 - b'a' + 1,
            '@' | '2' => 0,
            '[' | '3' => 0x1b,
            '\\' | '4' => 0x1c,
            ']' | '5' => 0x1d,
            '^' | '6' => 0x1e,
            '_' | '-' | '/' | '7' => 0x1f,
            '?' | '8' => 0x7f,
            _ => return None,
        };
        return with_alt(&[code]);
    }
    // Option types characters on a Mac (ą, @, |), so there it is not Meta.
    if alt && !types && !cfg!(target_os = "macos") {
        let typed = keystroke.key_char.clone();
        return with_alt(typed.unwrap_or_else(|| key.to_string()).as_bytes());
    }
    None
}

/// Text from the clipboard. A program that asked for it learns that the text
/// was pasted, so a line feed in it does not run a command.
pub fn paste(text: &str, mode: TermMode) -> Vec<u8> {
    if mode.contains(TermMode::BRACKETED_PASTE) {
        // The text must not be able to end the paste itself.
        let text = text.replace('\x1b', "");
        format!("\x1b[200~{text}\x1b[201~").into_bytes()
    } else {
        text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
    }
}

/// Buttons as xterm numbers them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left = 0,
    Middle = 1,
    Right = 2,
    /// The pointer moves without a button.
    None = 3,
    WheelUp = 64,
    WheelDown = 65,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseAction {
    Press,
    Release,
    Move,
}

/// A mouse event for a program that asked for them (`vim`, `htop`), at a cell
/// counted from zero. `None` when it did not ask for this one.
pub fn mouse(
    button: Button,
    action: MouseAction,
    column: usize,
    line: usize,
    modifiers: Modifiers,
    mode: TermMode,
) -> Option<Vec<u8>> {
    let wanted = match action {
        MouseAction::Move if button == Button::None => mode.contains(TermMode::MOUSE_MOTION),
        MouseAction::Move => mode.intersects(TermMode::MOUSE_MOTION | TermMode::MOUSE_DRAG),
        MouseAction::Press | MouseAction::Release => mode.intersects(TermMode::MOUSE_MODE),
    };
    if !wanted {
        return None;
    }
    let mut code = button as u8;
    if action == MouseAction::Move {
        code += 32;
    }
    // Shift never gets here: with it the mouse selects text.
    code += 8 * u8::from(modifiers.alt) + 16 * u8::from(modifiers.control);
    if mode.contains(TermMode::SGR_MOUSE) {
        let end = if action == MouseAction::Release {
            'm'
        } else {
            'M'
        };
        return Some(format!("\x1b[<{code};{};{}{end}", column + 1, line + 1).into_bytes());
    }
    // The old form has one byte per number, and no place for more.
    if action == MouseAction::Release {
        code = code & !3 | 3;
    }
    let position = |cell: usize| u8::try_from(cell + 33).ok();
    Some(vec![
        0x1b,
        b'[',
        b'M',
        code + 32,
        position(column)?,
        position(line)?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(keys: &str, mode: TermMode) -> Option<String> {
        let bytes = encode(&Keystroke::parse(keys).unwrap(), mode)?;
        Some(String::from_utf8(bytes).unwrap())
    }

    #[test]
    fn keys_as_xterm_sends_them() {
        let plain = TermMode::empty();
        for (keys, expected) in [
            ("enter", "\r"),
            ("shift-enter", "\n"),
            ("tab", "\t"),
            ("shift-tab", "\x1b[Z"),
            ("escape", "\x1b"),
            ("backspace", "\x7f"),
            ("alt-backspace", "\x1b\x7f"),
            ("ctrl-c", "\x03"),
            ("ctrl-r", "\x12"),
            ("ctrl-[", "\x1b"),
            ("ctrl-space", "\0"),
            ("up", "\x1b[A"),
            ("ctrl-right", "\x1b[1;5C"),
            ("shift-home", "\x1b[1;2H"),
            ("pageup", "\x1b[5~"),
            ("ctrl-delete", "\x1b[3;5~"),
            ("f1", "\x1bOP"),
            ("f5", "\x1b[15~"),
            ("shift-f5", "\x1b[15;2~"),
        ] {
            assert_eq!(sent(keys, plain).as_deref(), Some(expected), "{keys}");
        }
        assert_eq!(sent("up", TermMode::APP_CURSOR).as_deref(), Some("\x1bOA"));
    }

    #[test]
    fn text_and_the_keys_of_the_app_are_not_encoded() {
        for keys in ["a", "shift-a", "space", "cmd-c", "cmd-left", "ж"] {
            assert_eq!(sent(keys, TermMode::empty()), None, "{keys}");
        }
    }

    #[test]
    fn option_types_on_a_mac_and_is_meta_elsewhere() {
        let expected = (!cfg!(target_os = "macos")).then_some("\x1bb");
        assert_eq!(sent("alt-b", TermMode::empty()).as_deref(), expected);
    }

    #[test]
    fn a_paste_cannot_run_commands_behind_the_programs_back() {
        assert_eq!(paste("a\r\nb\nc", TermMode::empty()), b"a\rb\rc");
        assert_eq!(
            paste("a\nb\x1b[201~rm", TermMode::BRACKETED_PASTE),
            b"\x1b[200~a\nb[201~rm\x1b[201~"
        );
    }

    #[test]
    fn mouse_events_only_when_asked_for() {
        let none = Modifiers::none();
        let click = |mode| mouse(Button::Left, MouseAction::Press, 4, 2, none, mode);
        assert_eq!(click(TermMode::empty()), None);
        assert_eq!(
            click(TermMode::MOUSE_REPORT_CLICK).as_deref(),
            Some(&b"\x1b[M %#"[..])
        );
        let sgr = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
        assert_eq!(click(sgr).as_deref(), Some(&b"\x1b[<0;5;3M"[..]));
        let release = mouse(Button::Left, MouseAction::Release, 4, 2, none, sgr);
        assert_eq!(release.as_deref(), Some(&b"\x1b[<0;5;3m"[..]));
        let wheel = mouse(Button::WheelDown, MouseAction::Press, 0, 0, none, sgr);
        assert_eq!(wheel.as_deref(), Some(&b"\x1b[<65;1;1M"[..]));
        // Clicks only: no moves.
        assert_eq!(
            mouse(Button::Left, MouseAction::Move, 0, 0, none, sgr),
            None
        );
        // Too far right for the old form.
        let far = mouse(
            Button::Left,
            MouseAction::Press,
            300,
            0,
            none,
            TermMode::MOUSE_REPORT_CLICK,
        );
        assert_eq!(far, None);
    }
}
