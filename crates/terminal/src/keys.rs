//! What a key sends to the program in a terminal.
//!
//! Only keys that send something other than their text are mapped here
//! (Enter, arrows, function keys, Ctrl combinations, ...). Typed text — also
//! what Option produces on a Mac (`@`, `|`, `{` on many layouts) and what a
//! dead key composes — comes through the platform's text input instead, so
//! [`keystroke_bytes`] returns `None` for it.

use alacritty_terminal::term::TermMode;
use gpui_kit::Keystroke;

/// The bytes `keystroke` sends, or `None` when it is text (or an application
/// shortcut, with Cmd) and not the terminal's to translate.
pub fn keystroke_bytes(keystroke: &Keystroke, mode: TermMode) -> Option<Vec<u8>> {
    let modifiers = &keystroke.modifiers;
    if modifiers.platform {
        return None;
    }
    // xterm's modifier parameter: 1 + Shift + 2·Alt + 4·Ctrl.
    let code = 1
        + u8::from(modifiers.shift)
        + 2 * u8::from(modifiers.alt)
        + 4 * u8::from(modifiers.control);
    let modified = code > 1;
    let app_cursor = mode.contains(TermMode::APP_CURSOR);

    let cursor = |final_byte: char| -> Vec<u8> {
        if modified {
            format!("\x1b[1;{code}{final_byte}").into_bytes()
        } else if app_cursor {
            format!("\x1bO{final_byte}").into_bytes()
        } else {
            format!("\x1b[{final_byte}").into_bytes()
        }
    };
    let tilde = |number: u8| -> Vec<u8> {
        if modified {
            format!("\x1b[{number};{code}~").into_bytes()
        } else {
            format!("\x1b[{number}~").into_bytes()
        }
    };
    let ss3 = |final_byte: char| -> Vec<u8> {
        if modified {
            format!("\x1b[1;{code}{final_byte}").into_bytes()
        } else {
            format!("\x1bO{final_byte}").into_bytes()
        }
    };

    let bytes = match keystroke.key.as_str() {
        "enter" => {
            if modifiers.alt {
                b"\x1b\r".to_vec()
            } else {
                b"\r".to_vec()
            }
        }
        "backspace" => {
            if modifiers.control {
                b"\x08".to_vec()
            } else if modifiers.alt {
                b"\x1b\x7f".to_vec()
            } else {
                b"\x7f".to_vec()
            }
        }
        "tab" => {
            if modifiers.shift {
                b"\x1b[Z".to_vec()
            } else {
                b"\t".to_vec()
            }
        }
        "escape" => b"\x1b".to_vec(),
        "up" => cursor('A'),
        "down" => cursor('B'),
        "right" => cursor('C'),
        "left" => cursor('D'),
        "home" => cursor('H'),
        "end" => cursor('F'),
        "insert" => tilde(2),
        "delete" => tilde(3),
        "pageup" => tilde(5),
        "pagedown" => tilde(6),
        "f1" => ss3('P'),
        "f2" => ss3('Q'),
        "f3" => ss3('R'),
        "f4" => ss3('S'),
        "f5" => tilde(15),
        "f6" => tilde(17),
        "f7" => tilde(18),
        "f8" => tilde(19),
        "f9" => tilde(20),
        "f10" => tilde(21),
        "f11" => tilde(23),
        "f12" => tilde(24),
        "space" if modifiers.control => b"\0".to_vec(),
        key if modifiers.control => {
            let mut chars = key.chars();
            let (Some(c), None) = (chars.next(), chars.next()) else {
                return None;
            };
            let byte = control_byte(c)?;
            if modifiers.alt {
                vec![0x1b, byte]
            } else {
                vec![byte]
            }
        }
        _ => return None,
    };
    Some(bytes)
}

/// The control character Ctrl+`c` produces.
fn control_byte(c: char) -> Option<u8> {
    Some(match c.to_ascii_lowercase() {
        c @ 'a'..='z' => c as u8 - b'a' + 1,
        '@' | '2' | ' ' => 0x00,
        '[' | '3' => 0x1b,
        '\\' | '4' => 0x1c,
        ']' | '5' => 0x1d,
        '^' | '6' => 0x1e,
        '_' | '-' | '7' => 0x1f,
        '?' | '8' => 0x7f,
        _ => return None,
    })
}

/// `text` as pasted into the program: wrapped in bracketed-paste markers
/// when the program asked for them (so a shell inserts it instead of
/// running each line), line breaks as Enter otherwise.
pub fn paste_bytes(text: &str, mode: TermMode) -> Vec<u8> {
    if mode.contains(TermMode::BRACKETED_PASTE) {
        // A pasted end marker would end the paste early.
        let text = text.replace("\x1b[201~", "");
        let mut bytes = b"\x1b[200~".to_vec();
        bytes.extend_from_slice(text.as_bytes());
        bytes.extend_from_slice(b"\x1b[201~");
        bytes
    } else {
        text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(spec: &'static str) -> Keystroke {
        Keystroke::parse(spec).unwrap()
    }

    fn bytes(spec: &'static str) -> Option<Vec<u8>> {
        keystroke_bytes(&key(spec), TermMode::empty())
    }

    #[test]
    fn special_keys() {
        assert_eq!(bytes("enter"), Some(b"\r".to_vec()));
        assert_eq!(bytes("backspace"), Some(b"\x7f".to_vec()));
        assert_eq!(bytes("shift-tab"), Some(b"\x1b[Z".to_vec()));
        assert_eq!(bytes("up"), Some(b"\x1b[A".to_vec()));
        assert_eq!(bytes("ctrl-left"), Some(b"\x1b[1;5D".to_vec()));
        assert_eq!(bytes("pagedown"), Some(b"\x1b[6~".to_vec()));
        assert_eq!(bytes("f5"), Some(b"\x1b[15~".to_vec()));
        assert_eq!(
            keystroke_bytes(&key("up"), TermMode::APP_CURSOR),
            Some(b"\x1bOA".to_vec())
        );
    }

    #[test]
    fn control_combinations() {
        assert_eq!(bytes("ctrl-c"), Some(vec![0x03]));
        assert_eq!(bytes("ctrl-d"), Some(vec![0x04]));
        assert_eq!(bytes("ctrl-alt-b"), Some(vec![0x1b, 0x02]));
        assert_eq!(bytes("ctrl-space"), Some(vec![0x00]));
    }

    #[test]
    fn text_and_shortcuts_are_not_mapped() {
        assert_eq!(bytes("a"), None);
        assert_eq!(bytes("alt-l"), None);
        assert_eq!(bytes("cmd-v"), None);
        assert_eq!(bytes("cmd-up"), None);
    }

    #[test]
    fn pastes_are_bracketed_when_asked_for() {
        assert_eq!(
            paste_bytes("a\nb", TermMode::BRACKETED_PASTE),
            b"\x1b[200~a\nb\x1b[201~".to_vec()
        );
        assert_eq!(
            paste_bytes("a\r\nb\n", TermMode::empty()),
            b"a\rb\r".to_vec()
        );
    }
}
