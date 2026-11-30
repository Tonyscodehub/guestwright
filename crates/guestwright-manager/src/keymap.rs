//! Physical keys → PC/AT scancode set 1 (what a PS/2 keyboard presents
//! through the 8042 with translation on).

use eframe::egui::Key;

/// (scancode, extended?) for a physical key. Extended keys are sent with
/// an 0xE0 prefix.
pub fn scancode(key: Key) -> Option<(u8, bool)> {
    use Key::*;
    let n = |c: u8| Some((c, false));
    let e = |c: u8| Some((c, true));
    match key {
        Escape => n(0x01),
        Num1 => n(0x02),
        Num2 => n(0x03),
        Num3 => n(0x04),
        Num4 => n(0x05),
        Num5 => n(0x06),
        Num6 => n(0x07),
        Num7 => n(0x08),
        Num8 => n(0x09),
        Num9 => n(0x0a),
        Num0 => n(0x0b),
        Minus => n(0x0c),
        Equals | Plus => n(0x0d),
        Backspace => n(0x0e),
        Tab => n(0x0f),
        Q => n(0x10),
        W => n(0x11),
        E => n(0x12),
        R => n(0x13),
        T => n(0x14),
        Y => n(0x15),
        U => n(0x16),
        I => n(0x17),
        O => n(0x18),
        P => n(0x19),
        OpenBracket => n(0x1a),
        CloseBracket => n(0x1b),
        Enter => n(0x1c),
        A => n(0x1e),
        S => n(0x1f),
        D => n(0x20),
        F => n(0x21),
        G => n(0x22),
        H => n(0x23),
        J => n(0x24),
        K => n(0x25),
        L => n(0x26),
        Semicolon | Colon => n(0x27),
        Quote => n(0x28),
        Backtick => n(0x29),
        Backslash | Pipe => n(0x2b),
        // The extra key left of Z on UK and other ISO keyboards (\ and |).
        IntlBackslash => n(0x56),
        Z => n(0x2c),
        X => n(0x2d),
        C => n(0x2e),
        V => n(0x2f),
        B => n(0x30),
        N => n(0x31),
        M => n(0x32),
        Comma => n(0x33),
        Period => n(0x34),
        Slash | Questionmark => n(0x35),
        Space => n(0x39),
        F1 => n(0x3b),
        F2 => n(0x3c),
        F3 => n(0x3d),
        F4 => n(0x3e),
        F5 => n(0x3f),
        F6 => n(0x40),
        F7 => n(0x41),
        F8 => n(0x42),
        F9 => n(0x43),
        F10 => n(0x44),
        F11 => n(0x57),
        F12 => n(0x58),
        Home => e(0x47),
        ArrowUp => e(0x48),
        PageUp => e(0x49),
        ArrowLeft => e(0x4b),
        ArrowRight => e(0x4d),
        End => e(0x4f),
        ArrowDown => e(0x50),
        PageDown => e(0x51),
        Insert => e(0x52),
        Delete => e(0x53),
        _ => None,
    }
}

/// Make (press) or break (release) bytes for a scancode.
pub fn bytes(code: (u8, bool), pressed: bool) -> Vec<u8> {
    let b = if pressed { code.0 } else { code.0 | 0x80 };
    if code.1 { vec![0xe0, b] } else { vec![b] }
}

pub const LSHIFT: (u8, bool) = (0x2a, false);
pub const LCTRL: (u8, bool) = (0x1d, false);
pub const LALT: (u8, bool) = (0x38, false);
pub const LWIN: (u8, bool) = (0x5b, true);
pub const DELETE: (u8, bool) = (0x53, true);

/// Ctrl+Alt+Del, pressed and released.
pub fn ctrl_alt_del() -> Vec<u8> {
    let mut v = vec![];
    for k in [LCTRL, LALT, DELETE] {
        v.extend(bytes(k, true));
    }
    for k in [DELETE, LALT, LCTRL] {
        v.extend(bytes(k, false));
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_and_extended_keys() {
        assert_eq!(bytes(scancode(Key::A).unwrap(), true), vec![0x1e]);
        assert_eq!(bytes(scancode(Key::A).unwrap(), false), vec![0x9e]);
        assert_eq!(bytes(scancode(Key::ArrowUp).unwrap(), true), vec![0xe0, 0x48]);
        assert_eq!(bytes(scancode(Key::ArrowUp).unwrap(), false), vec![0xe0, 0xc8]);
        assert_eq!(scancode(Key::Enter), Some((0x1c, false)));
    }

    #[test]
    fn ctrl_alt_del_sequence() {
        assert_eq!(ctrl_alt_del(), vec![0x1d, 0x38, 0xe0, 0x53, 0xe0, 0xd3, 0xb8, 0x9d]);
    }

    #[test]
    fn every_letter_and_digit_is_mapped() {
        use Key::*;
        for k in [A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q, R, S, T, U, V, W, X, Y, Z] {
            assert!(scancode(k).is_some(), "{k:?}");
        }
        for k in [Num0, Num1, Num2, Num3, Num4, Num5, Num6, Num7, Num8, Num9] {
            assert!(scancode(k).is_some(), "{k:?}");
        }
    }
}

/// The keyboard layout the guest is using, for typing text into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    Uk,
    Us,
}

impl Layout {
    pub fn label(self) -> &'static str {
        match self {
            Layout::Uk => "UK",
            Layout::Us => "US",
        }
    }

    /// A guess from the host's locale.
    pub fn from_host() -> Self {
        let lang = ["LC_ALL", "LC_CTYPE", "LANG"].iter().find_map(|v| std::env::var(v).ok()).unwrap_or_default();
        if lang.starts_with("en_US") {
            Layout::Us
        } else {
            Layout::Uk
        }
    }
}

/// The key (and whether Shift is needed) that types `c` on `layout`, or
/// None for characters the layout can't type directly.
pub fn key_for_char(c: char, layout: Layout) -> Option<(u8, bool)> {
    const ROW1: &str = "1234567890";
    if let Some(i) = ROW1.find(c) {
        return Some((0x02 + i as u8, false));
    }
    if c.is_ascii_alphabetic() {
        let lower = c.to_ascii_lowercase();
        let code = match lower {
            'q' => 0x10, 'w' => 0x11, 'e' => 0x12, 'r' => 0x13, 't' => 0x14, 'y' => 0x15, 'u' => 0x16,
            'i' => 0x17, 'o' => 0x18, 'p' => 0x19, 'a' => 0x1e, 's' => 0x1f, 'd' => 0x20, 'f' => 0x21,
            'g' => 0x22, 'h' => 0x23, 'j' => 0x24, 'k' => 0x25, 'l' => 0x26, 'z' => 0x2c, 'x' => 0x2d,
            'c' => 0x2e, 'v' => 0x2f, 'b' => 0x30, 'n' => 0x31, _ => 0x32, // m
        };
        return Some((code, c.is_ascii_uppercase()));
    }
    // Shared between layouts.
    let common = match c {
        ' ' => Some((0x39, false)),
        '\n' => Some((0x1c, false)),
        '\t' => Some((0x0f, false)),
        '-' => Some((0x0c, false)),
        '_' => Some((0x0c, true)),
        '=' => Some((0x0d, false)),
        '+' => Some((0x0d, true)),
        '[' => Some((0x1a, false)),
        '{' => Some((0x1a, true)),
        ']' => Some((0x1b, false)),
        '}' => Some((0x1b, true)),
        ';' => Some((0x27, false)),
        ':' => Some((0x27, true)),
        '\'' => Some((0x28, false)),
        ',' => Some((0x33, false)),
        '<' => Some((0x33, true)),
        '.' => Some((0x34, false)),
        '>' => Some((0x34, true)),
        '/' => Some((0x35, false)),
        '?' => Some((0x35, true)),
        '`' => Some((0x29, false)),
        '!' => Some((0x02, true)),
        '$' => Some((0x05, true)),
        '%' => Some((0x06, true)),
        '^' => Some((0x07, true)),
        '&' => Some((0x08, true)),
        '*' => Some((0x09, true)),
        '(' => Some((0x0a, true)),
        ')' => Some((0x0b, true)),
        _ => None,
    };
    if common.is_some() {
        return common;
    }
    match (layout, c) {
        (Layout::Uk, '"') => Some((0x03, true)),
        (Layout::Uk, '£') => Some((0x04, true)),
        (Layout::Uk, '@') => Some((0x28, true)),
        (Layout::Uk, '#') => Some((0x2b, false)),
        (Layout::Uk, '~') => Some((0x2b, true)),
        (Layout::Uk, '\\') => Some((0x56, false)),
        (Layout::Uk, '|') => Some((0x56, true)),
        (Layout::Uk, '¬') => Some((0x29, true)),
        (Layout::Us, '"') => Some((0x28, true)),
        (Layout::Us, '@') => Some((0x03, true)),
        (Layout::Us, '#') => Some((0x04, true)),
        (Layout::Us, '~') => Some((0x29, true)),
        (Layout::Us, '\\') => Some((0x2b, false)),
        (Layout::Us, '|') => Some((0x2b, true)),
        _ => None,
    }
}

/// Keystrokes that type `text`, one press/release group per character.
/// Characters the layout can't type are skipped and returned.
pub fn type_text(text: &str, layout: Layout) -> (Vec<Vec<u8>>, Vec<char>) {
    let mut out = vec![];
    let mut skipped = vec![];
    for c in text.chars() {
        if c == '\r' {
            continue;
        }
        match key_for_char(c, layout) {
            Some((code, shift)) => {
                let mut k = vec![];
                if shift {
                    k.extend(bytes(LSHIFT, true));
                }
                k.extend(bytes((code, false), true));
                k.extend(bytes((code, false), false));
                if shift {
                    k.extend(bytes(LSHIFT, false));
                }
                out.push(k);
            }
            None => skipped.push(c),
        }
    }
    (out, skipped)
}

#[cfg(test)]
mod typing_tests {
    use super::*;

    #[test]
    fn types_a_windows_command() {
        let (keys, skipped) = type_text("findstr /i \"2922\" X:\\Windows\\INF\\setupapi.dev.log", Layout::Uk);
        assert!(skipped.is_empty());
        // Capital X: shift down, X, X up, shift up.
        let x = keys.iter().find(|k| k.contains(&0x2d)).unwrap();
        assert_eq!(x, &vec![0x2a, 0x2d, 0xad, 0xaa]);
        // UK backslash is the ISO key.
        assert!(keys.iter().any(|k| k == &vec![0x56, 0xd6]));
        // UK double quote is Shift+2.
        assert!(keys.iter().any(|k| k == &vec![0x2a, 0x03, 0x83, 0xaa]));
    }

    #[test]
    fn us_layout_differs_where_it_should() {
        assert_eq!(key_for_char('@', Layout::Us), Some((0x03, true)));
        assert_eq!(key_for_char('@', Layout::Uk), Some((0x28, true)));
        assert_eq!(key_for_char('\\', Layout::Us), Some((0x2b, false)));
        let (_, skipped) = type_text("é", Layout::Uk);
        assert_eq!(skipped, vec!['é']);
    }
}
