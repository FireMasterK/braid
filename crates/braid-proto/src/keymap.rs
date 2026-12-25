//! The KDE Connect remote-input special key table.
//!
//! `kdeconnect.mousepad.request` sends printable characters in `key` and
//! everything else as an integer `specialKey`. That integer is a small
//! "KDE Connect key code" (1-32), not an X11 keysym, so it has to be mapped.
//!
//! The two maps below are the key codes every KDE Connect peer uses for remote
//! input; the evdev codes were checked against `linux/input-event-codes.h`.

/// Modifier state accompanying a remote key or pointer event.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Modifiers {
    /// Alt is held.
    pub alt: bool,
    /// Control is held.
    pub ctrl: bool,
    /// Shift is held.
    pub shift: bool,
    /// Super/Meta is held.
    pub super_key: bool,
}

impl Modifiers {
    /// No modifiers held.
    pub const NONE: Modifiers =
        Modifiers { alt: false, ctrl: false, shift: false, super_key: false };

    /// Whether any modifier is held.
    pub fn any(&self) -> bool {
        self.alt || self.ctrl || self.shift || self.super_key
    }
}

/// A decoded remote input event.
#[derive(Debug, Clone, PartialEq)]
pub enum InputEvent {
    /// A relative pointer movement, in screen fractions.
    PointerMotion {
        /// Horizontal delta.
        dx: f64,
        /// Vertical delta.
        dy: f64,
    },
    /// A scroll, in screen fractions.
    Scroll {
        /// Horizontal delta.
        dx: f64,
        /// Vertical delta.
        dy: f64,
    },
    /// A mouse button press or release.
    Button {
        /// Which button.
        button: PointerButton,
        /// `true` for a press.
        pressed: bool,
    },
    /// A key press, identified by X11 keysym.
    Key {
        /// X11 keysym.
        keysym: u32,
        /// `true` for a press.
        pressed: bool,
        /// Held modifiers.
        modifiers: Modifiers,
    },
    /// A key press identified by a printable character.
    Character {
        /// The character.
        character: String,
        /// Held modifiers.
        modifiers: Modifiers,
    },
    /// The remote keyboard opened or closed.
    KeyboardState {
        /// `true` while the peer has the remote input dialog open.
        open: bool,
    },
}

/// Which mouse button an event refers to. The discriminants are the evdev
/// `BTN_*` codes, which is what Mutter and `ydotool` expect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerButton {
    /// `BTN_LEFT`
    Left,
    /// `BTN_MIDDLE`
    Middle,
    /// `BTN_RIGHT`
    Right,
}

impl PointerButton {
    /// The evdev button code.
    pub const fn evdev(self) -> u32 {
        match self {
            PointerButton::Left => 0x110,
            PointerButton::Middle => 0x112,
            PointerButton::Right => 0x111,
        }
    }
}

/// X11 keysyms for the KDE Connect special key codes.
const KEYSYMS: [u32; 32] = [
    0xff08, //  1 BackSpace
    0xff09, //  2 Tab
    0xff0a, //  3 Linefeed
    0xff51, //  4 Left
    0xff52, //  5 Up
    0xff53, //  6 Right
    0xff54, //  7 Down
    0xff55, //  8 Page_Up
    0xff56, //  9 Page_Down
    0xff50, // 10 Home
    0xff57, // 11 End
    0xff0d, // 12 Return
    0xffff, // 13 Delete
    0xff1b, // 14 Escape
    0xff15, // 15 Sys_Req
    0xff14, // 16 Scroll_Lock
    0,      // 17 unused
    0,      // 18 unused
    0,      // 19 unused
    0,      // 20 unused
    0xffbe, // 21 F1
    0xffbf, // 22 F2
    0xffc0, // 23 F3
    0xffc1, // 24 F4
    0xffc2, // 25 F5
    0xffc3, // 26 F6
    0xffc4, // 27 F7
    0xffc5, // 28 F8
    0xffc6, // 29 F9
    0xffc7, // 30 F10
    0xffc8, // 31 F11
    0xffc9, // 32 F12
];

/// Linux evdev keycodes for the KDE Connect special key codes.
const EVDEV_CODES: [u32; 32] = [
    14,  //  1 BackSpace
    15,  //  2 Tab
    101, //  3 Linefeed
    105, //  4 Left
    103, //  5 Up
    106, //  6 Right
    108, //  7 Down
    104, //  8 Page_Up
    109, //  9 Page_Down
    102, // 10 Home
    107, // 11 End
    28,  // 12 Return
    111, // 13 Delete
    1,   // 14 Escape
    99,  // 15 Sys_Req
    70,  // 16 Scroll_Lock
    0,   // 17 unused
    0,   // 18 unused
    0,   // 19 unused
    0,   // 20 unused
    59,  // 21 F1
    60,  // 22 F2
    61,  // 23 F3
    62,  // 24 F4
    63,  // 25 F5
    64,  // 26 F6
    65,  // 27 F7
    66,  // 28 F8
    67,  // 29 F9
    68,  // 30 F10
    87,  // 31 F11
    88,  // 32 F12
];

/// Highest valid KDE Connect special key code.
pub const MAX_SPECIAL_KEY: i64 = 32;

/// The X11 keysym for a KDE Connect special key code, if it is mapped.
pub fn keysym_for_special_key(code: i64) -> Option<u32> {
    let index = usize::try_from(code).ok()?.checked_sub(1)?;
    let keysym = *KEYSYMS.get(index)?;
    (keysym != 0).then_some(keysym)
}

/// The Linux evdev keycode for a KDE Connect special key code, if mapped.
pub fn evdev_for_special_key(code: i64) -> Option<u32> {
    let index = usize::try_from(code).ok()?.checked_sub(1)?;
    let keycode = *EVDEV_CODES.get(index)?;
    (keycode != 0).then_some(keycode)
}

/// The X11 keysym for a printable ASCII character.
///
/// Unicode characters are sent as their `0x01000000 + codepoint` keysym, which
/// is the standard X11 encoding for non-Latin-1 characters.
pub fn keysym_for_char(character: char) -> u32 {
    match character {
        'a'..='z' | 'A'..='Z' | '0'..='9' | ' '..='~' => character as u32,
        _ => 0x0100_0000 + character as u32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn special_keys_map_to_x11_keysyms() {
        assert_eq!(keysym_for_special_key(1), Some(0xff08)); // BackSpace
        assert_eq!(keysym_for_special_key(12), Some(0xff0d)); // Return
        assert_eq!(keysym_for_special_key(13), Some(0xffff)); // Delete
        assert_eq!(keysym_for_special_key(14), Some(0xff1b)); // Escape
        assert_eq!(keysym_for_special_key(21), Some(0xffbe)); // F1
        assert_eq!(keysym_for_special_key(32), Some(0xffc9)); // F12
    }

    #[test]
    fn special_keys_map_to_evdev_codes() {
        assert_eq!(evdev_for_special_key(1), Some(14)); // KEY_BACKSPACE
        assert_eq!(evdev_for_special_key(4), Some(105)); // KEY_LEFT
        assert_eq!(evdev_for_special_key(5), Some(103)); // KEY_UP
        assert_eq!(evdev_for_special_key(6), Some(106)); // KEY_RIGHT
        assert_eq!(evdev_for_special_key(7), Some(108)); // KEY_DOWN
        assert_eq!(evdev_for_special_key(12), Some(28)); // KEY_ENTER
        assert_eq!(evdev_for_special_key(14), Some(1)); // KEY_ESC
        assert_eq!(evdev_for_special_key(21), Some(59)); // KEY_F1
        assert_eq!(evdev_for_special_key(31), Some(87)); // KEY_F11
        assert_eq!(evdev_for_special_key(32), Some(88)); // KEY_F12
    }

    #[test]
    fn unmapped_and_out_of_range_keys_are_rejected() {
        for code in [0, -1, 17, 18, 19, 20, 33, 1000] {
            assert_eq!(keysym_for_special_key(code), None, "code {code}");
            assert_eq!(evdev_for_special_key(code), None, "code {code}");
        }
    }

    #[test]
    fn both_tables_agree_on_which_codes_are_mapped() {
        for code in 1..=MAX_SPECIAL_KEY {
            assert_eq!(
                keysym_for_special_key(code).is_some(),
                evdev_for_special_key(code).is_some(),
                "code {code}"
            );
        }
    }

    #[test]
    fn characters_map_to_latin1_and_unicode_keysyms() {
        assert_eq!(keysym_for_char('a'), 0x61);
        assert_eq!(keysym_for_char('A'), 0x41);
        assert_eq!(keysym_for_char(' '), 0x20);
        assert_eq!(keysym_for_char('~'), 0x7e);
        assert_eq!(keysym_for_char('\u{e9}'), 0x0100_00e9);
        assert_eq!(keysym_for_char('\u{1f600}'), 0x0101_f600);
    }

    #[test]
    fn buttons_use_evdev_codes() {
        assert_eq!(PointerButton::Left.evdev(), 0x110);
        assert_eq!(PointerButton::Right.evdev(), 0x111);
        assert_eq!(PointerButton::Middle.evdev(), 0x112);
    }

    #[test]
    fn modifiers_are_empty_by_default() {
        assert!(!Modifiers::NONE.any());
        assert!(Modifiers { ctrl: true, ..Modifiers::NONE }.any());
    }
}
