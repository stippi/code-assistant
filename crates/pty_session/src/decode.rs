//! Where a chunk of output can be cut without damaging what follows.
//!
//! Output arrives in reads of arbitrary size, so a read can end inside a
//! multi-byte UTF-8 character, between the CR and LF of a line ending, or
//! inside an ANSI escape sequence. Decoding such a read on its own would
//! turn the character into replacement characters, the CR into an extra
//! line break, or the escape sequence into visible text. Callers that
//! decode chunk by chunk hold back the incomplete end and prepend it to the
//! next chunk.

/// Length of an incomplete UTF-8 character at the end of `bytes`: the
/// bytes to hold back until the rest of the character arrives. Invalid
/// bytes are not incomplete; decoding replaces them.
pub fn incomplete_utf8_suffix(bytes: &[u8]) -> usize {
    // A character is at most 4 bytes: look for its lead byte among the last 4.
    let window = bytes.len().min(4);
    for back in 1..=window {
        let byte = bytes[bytes.len() - back];
        if byte & 0xC0 == 0x80 {
            continue; // continuation byte
        }
        let needed = match byte {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => 1,
        };
        return if back < needed { back } else { 0 };
    }
    0
}

/// Like [`incomplete_utf8_suffix`], for terminal output that is cleaned up
/// with [`sanitize_terminal_output`](crate::sanitize_terminal_output): also
/// holds back a trailing CR (it may be the start of a CRLF) and an escape
/// sequence that has not ended yet.
pub fn incomplete_terminal_suffix(bytes: &[u8]) -> usize {
    let mut suffix = incomplete_utf8_suffix(bytes);
    if bytes.last() == Some(&b'\r') {
        suffix = suffix.max(1);
    }
    // Escape sequences worth holding back are short; a long OSC (a window
    // title) cut in two only leaves some visible text behind.
    const LOOK_BACK: usize = 64;
    let start = bytes.len().saturating_sub(LOOK_BACK);
    if let Some(offset) = bytes[start..].iter().rposition(|&b| b == 0x1b) {
        let escape = start + offset;
        if !escape_complete(&bytes[escape + 1..]) {
            suffix = suffix.max(bytes.len() - escape);
        }
    }
    suffix
}

/// Whether the bytes following an ESC finish its sequence.
fn escape_complete(rest: &[u8]) -> bool {
    match rest.first() {
        None => false,
        // CSI: parameters and intermediates, then one final byte.
        Some(b'[') => rest[1..].iter().any(|b| (0x40..=0x7e).contains(b)),
        // OSC: ends with BEL or ST (ESC \, whose ESC would be the last one).
        Some(b']') => rest[1..].contains(&0x07),
        // Intermediate bytes (e.g. `ESC ( B`) need a final byte.
        Some(0x20..=0x2f) => rest[1..].iter().any(|b| (0x30..=0x7e).contains(b)),
        Some(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_text_has_no_incomplete_suffix() {
        assert_eq!(incomplete_utf8_suffix(b""), 0);
        assert_eq!(incomplete_utf8_suffix(b"abc"), 0);
        assert_eq!(incomplete_utf8_suffix("aä".as_bytes()), 0);
        assert_eq!(incomplete_utf8_suffix("a😀".as_bytes()), 0);
    }

    #[test]
    fn a_cut_character_is_held_back() {
        assert_eq!(incomplete_utf8_suffix(b"a\xc3"), 1);
        assert_eq!(incomplete_utf8_suffix(b"a\xe2\x82"), 2);
        assert_eq!(incomplete_utf8_suffix(b"a\xf0\x9f\x98"), 3);
    }

    #[test]
    fn invalid_bytes_are_not_held_back() {
        assert_eq!(incomplete_utf8_suffix(b"a\xff"), 0);
        assert_eq!(incomplete_utf8_suffix(b"a\x80\x80\x80\x80"), 0);
    }

    #[test]
    fn terminal_output_holds_back_cr_and_open_escapes() {
        assert_eq!(incomplete_terminal_suffix(b"line\r"), 1);
        assert_eq!(incomplete_terminal_suffix(b"line\r\n"), 0);
        assert_eq!(incomplete_terminal_suffix(b"red\x1b"), 1);
        assert_eq!(incomplete_terminal_suffix(b"red\x1b[3"), 3);
        assert_eq!(incomplete_terminal_suffix(b"red\x1b[31m"), 0);
        assert_eq!(incomplete_terminal_suffix(b"t\x1b]0;title"), 9);
        assert_eq!(incomplete_terminal_suffix(b"t\x1b]0;title\x07"), 0);
        assert_eq!(incomplete_terminal_suffix(b"x\x1b(B"), 0);
        assert_eq!(incomplete_terminal_suffix(b"x\x1b("), 2);
    }
}
