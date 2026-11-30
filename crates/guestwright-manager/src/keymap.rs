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
