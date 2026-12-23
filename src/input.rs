//! Keyboard input handling for the terminal emulator.
//!
//! This module provides [`keystroke_to_bytes`], which converts GPUI keyboard
//! events into terminal escape sequences that can be written to the PTY.
//!
//! # Key Mappings
//!
//! ## Special Keys
//!
//! | Key | Sequence | Notes |
//! |-----|----------|-------|
//! | Enter | `\r` (0x0D) | Carriage return |
//! | Escape | `\x1b` (0x1B) | ESC |
//! | Backspace | `\x7f` (0x7F) | DEL |
//! | Alt+Backspace | `\x1b\x7f` | ESC followed by DEL |
//! | Tab | `\t` (0x09) | Horizontal tab |
//! | Shift+Tab | `\x1b[Z` | Backtab |
//! | Space | ` ` (0x20) | Space |
//! | Ctrl+Space | `\x00` | NUL |
//!
//! ## Arrow Keys
//!
//! Unmodified arrows depend on application cursor mode. With Shift, Alt or
//! Ctrl, use CSI 1 followed by the modifier parameter and the direction.
//!
//! | Key | Normal Mode | App Cursor Mode |
//! |-----|-------------|-----------------|
//! | Up | `\x1b[A` | `\x1bOA` |
//! | Down | `\x1b[B` | `\x1bOB` |
//! | Right | `\x1b[C` | `\x1bOC` |
//! | Left | `\x1b[D` | `\x1bOD` |
//!
//! ## Navigation Keys
//!
//! | Key | Sequence |
//! |-----|----------|
//! | Home | `\x1b[H` (application mode `\x1bOH`) |
//! | End | `\x1b[F` (application mode `\x1bOF`) |
//! | PageUp | `\x1b[5~` |
//! | PageDown | `\x1b[6~` |
//! | Insert | `\x1b[2~` |
//! | Delete | `\x1b[3~` |
//!
//! ## Function Keys
//!
//! | Key | Sequence |
//! |-----|----------|
//! | F1-F4 | `\x1bOP` - `\x1bOS` |
//! | F5-F12 | `\x1b[15~` - `\x1b[24~` |
//!
//! Modified F1-F4 use the same CSI modifier format as arrows. For Insert,
//! Delete, PageUp, PageDown and F5-F12 the modifier follows the key number.
//!
//! ## Control Combinations
//!
//! Ctrl+A through Ctrl+Z map to ASCII control characters 0x01-0x1A:
//!
//! | Combination | Byte |
//! |-------------|------|
//! | Ctrl+A | 0x01 |
//! | Ctrl+C | 0x03 (interrupt) |
//! | Ctrl+D | 0x04 (EOF) |
//! | Ctrl+Z | 0x1A (suspend) |
//!
//! ## Alt Combinations
//!
//! Alt+key sends ESC followed by the key: `\x1b` + key
//!
//! # Terminal Mode Effects
//!
//! The [`TermMode`] flags affect key sequences:
//!
//! - **APP_CURSOR**: Changes arrow key sequences from CSI to SS3 format
//!
//! # Example
//!
//! ```
//! use gpui::Keystroke;
//! use alacritty_terminal::term::TermMode;
//! use gpui_terminal::input::keystroke_to_bytes;
//!
//! // Enter key
//! let keystroke = Keystroke::parse("enter").unwrap();
//! assert_eq!(keystroke_to_bytes(&keystroke, TermMode::empty()), Some(b"\r".to_vec()));
//!
//! // Ctrl+C (interrupt)
//! let keystroke = Keystroke::parse("ctrl-c").unwrap();
//! assert_eq!(keystroke_to_bytes(&keystroke, TermMode::empty()), Some(vec![0x03]));
//! ```

use alacritty_terminal::term::TermMode;
use gpui::Keystroke;

/// Convert a GPUI keystroke to terminal escape sequence bytes.
///
/// This function translates GPUI keyboard events into the appropriate byte sequences
/// expected by terminal applications. It handles special keys, control characters,
/// and application cursor mode.
///
/// # Arguments
///
/// * `keystroke` - The GPUI keystroke to convert
/// * `mode` - The current terminal mode (affects arrow key sequences)
///
/// # Returns
///
/// An optional vector of bytes representing the terminal escape sequence.
/// Returns `None` if the keystroke should not produce any output.
///
/// # Examples
///
/// ```
/// use gpui::Keystroke;
/// use alacritty_terminal::term::TermMode;
/// use gpui_terminal::input::keystroke_to_bytes;
///
/// let keystroke = Keystroke::parse("enter").unwrap();
/// let bytes = keystroke_to_bytes(&keystroke, TermMode::empty());
/// assert_eq!(bytes, Some(b"\r".to_vec()));
/// ```
pub fn keystroke_to_bytes(keystroke: &Keystroke, mode: TermMode) -> Option<Vec<u8>> {
    let mods = keystroke.modifiers;
    if mods.platform || mods.function {
        return None;
    }
    let app_cursor = mode.contains(TermMode::APP_CURSOR);
    // Handle special keys first
    match keystroke.key.as_str() {
        // Basic control characters
        "space" => {
            let base: &[u8] = if mods.control { b"\x00" } else { b" " };
            return Some(with_alt(base, mods.alt));
        }
        "enter" => return Some(with_alt(b"\r", mods.alt)),
        "escape" => return Some(with_alt(b"\x1b", mods.alt)),
        "backspace" => return Some(with_alt(b"\x7f", mods.alt)),
        "tab" => {
            // Shift+Tab sends a different sequence
            let base: &[u8] = if mods.shift { b"\x1b[Z" } else { b"\t" };
            return Some(with_alt(base, mods.alt));
        }

        // Navigation keys
        "up" => return Some(letter_key(b'A', mods, app_cursor)),
        "down" => return Some(letter_key(b'B', mods, app_cursor)),
        "right" => return Some(letter_key(b'C', mods, app_cursor)),
        "left" => return Some(letter_key(b'D', mods, app_cursor)),
        "home" => return Some(letter_key(b'H', mods, app_cursor)),
        "end" => return Some(letter_key(b'F', mods, app_cursor)),
        "pageup" => return Some(tilde_key(5, mods)),
        "pagedown" => return Some(tilde_key(6, mods)),
        "insert" => return Some(tilde_key(2, mods)),
        "delete" => return Some(tilde_key(3, mods)),

        // Function keys
        "f1" => return Some(letter_key(b'P', mods, true)),
        "f2" => return Some(letter_key(b'Q', mods, true)),
        "f3" => return Some(letter_key(b'R', mods, true)),
        "f4" => return Some(letter_key(b'S', mods, true)),
        "f5" => return Some(tilde_key(15, mods)),
        "f6" => return Some(tilde_key(17, mods)),
        "f7" => return Some(tilde_key(18, mods)),
        "f8" => return Some(tilde_key(19, mods)),
        "f9" => return Some(tilde_key(20, mods)),
        "f10" => return Some(tilde_key(21, mods)),
        "f11" => return Some(tilde_key(23, mods)),
        "f12" => return Some(tilde_key(24, mods)),

        _ => {}
    }

    // Handle Ctrl+key combinations (including Ctrl+Alt)
    if mods.control {
        let key = keystroke.key.as_str();
        if key.len() == 1 {
            let byte = match key.as_bytes()[0] {
                b'a'..=b'z' => Some(key.as_bytes()[0] - b'a' + 1),
                b'A'..=b'Z' => Some(key.as_bytes()[0] - b'A' + 1),
                b'@' | b'2' => Some(0x00), // Ctrl+@ / Ctrl+2
                b'[' => Some(0x1b),        // Ctrl+[
                b'\\' => Some(0x1c),       // Ctrl+\
                b']' => Some(0x1d),        // Ctrl+]
                b'^' | b'6' => Some(0x1e), // Ctrl+^ / Ctrl+6
                b'_' | b'/' => Some(0x1f), // Ctrl+_ / Ctrl+/
                b'?' => Some(0x7f),        // Ctrl+?
                _ => None,
            };
            if let Some(byte) = byte {
                return Some(with_alt(&[byte], mods.alt));
            }
        }
        return None;
    }

    // Use key_char when available so case and accented characters survive
    // (including under Alt).
    if let Some(key_char) = &keystroke.key_char
        && !key_char.is_empty()
    {
        return Some(with_alt(key_char.as_bytes(), mods.alt));
    }

    // Fallback to key for single characters (ASCII or Unicode)
    let mut chars = keystroke.key.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        let mut buf = [0u8; 4];
        let text = if ch.is_ascii() && mods.shift {
            ch.to_ascii_uppercase().encode_utf8(&mut buf)
        } else {
            ch.encode_utf8(&mut buf)
        };
        return Some(with_alt(text.as_bytes(), mods.alt));
    }

    // If we get here, the keystroke doesn't produce any output
    None
}

fn with_alt(bytes: &[u8], alt: bool) -> Vec<u8> {
    if !alt {
        return bytes.to_vec();
    }
    let mut out = Vec::with_capacity(bytes.len() + 1);
    out.push(0x1b);
    out.extend_from_slice(bytes);
    out
}

fn modifier_parameter(mods: gpui::Modifiers) -> u8 {
    // xterm encodes modifiers as one plus the Shift, Alt and Ctrl bit mask.
    1 + u8::from(mods.shift) + 2 * u8::from(mods.alt) + 4 * u8::from(mods.control)
}

fn letter_key(code: u8, mods: gpui::Modifiers, ss3: bool) -> Vec<u8> {
    let parameter = modifier_parameter(mods);
    if parameter != 1 {
        return vec![0x1b, b'[', b'1', b';', b'0' + parameter, code];
    }
    let prefix = if ss3 { b'O' } else { b'[' };
    vec![0x1b, prefix, code]
}

fn tilde_key(number: u8, mods: gpui::Modifiers) -> Vec<u8> {
    match modifier_parameter(mods) {
        1 => format!("\x1b[{number}~"),
        parameter => format!("\x1b[{number};{parameter}~"),
    }
    .into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_enter_key() {
        let keystroke = Keystroke::parse("enter").unwrap();
        let bytes = keystroke_to_bytes(&keystroke, TermMode::empty());
        assert_eq!(bytes, Some(b"\r".to_vec()));
    }

    #[test]
    fn test_escape_key() {
        let keystroke = Keystroke::parse("escape").unwrap();
        let bytes = keystroke_to_bytes(&keystroke, TermMode::empty());
        assert_eq!(bytes, Some(b"\x1b".to_vec()));
    }

    #[test]
    fn test_backspace_key() {
        let keystroke = Keystroke::parse("backspace").unwrap();
        let bytes = keystroke_to_bytes(&keystroke, TermMode::empty());
        assert_eq!(bytes, Some(b"\x7f".to_vec()));
    }

    #[test]
    fn test_tab_key() {
        let keystroke = Keystroke::parse("tab").unwrap();
        let bytes = keystroke_to_bytes(&keystroke, TermMode::empty());
        assert_eq!(bytes, Some(b"\t".to_vec()));
    }

    #[test]
    fn test_shift_tab() {
        let keystroke = Keystroke::parse("shift-tab").unwrap();
        let bytes = keystroke_to_bytes(&keystroke, TermMode::empty());
        assert_eq!(bytes, Some(b"\x1b[Z".to_vec()));
    }

    #[test]
    fn test_arrow_keys_normal_mode() {
        let mode = TermMode::empty();

        let up = Keystroke::parse("up").unwrap();
        assert_eq!(keystroke_to_bytes(&up, mode), Some(b"\x1b[A".to_vec()));

        let down = Keystroke::parse("down").unwrap();
        assert_eq!(keystroke_to_bytes(&down, mode), Some(b"\x1b[B".to_vec()));

        let right = Keystroke::parse("right").unwrap();
        assert_eq!(keystroke_to_bytes(&right, mode), Some(b"\x1b[C".to_vec()));

        let left = Keystroke::parse("left").unwrap();
        assert_eq!(keystroke_to_bytes(&left, mode), Some(b"\x1b[D".to_vec()));
    }

    #[test]
    fn test_arrow_keys_app_cursor_mode() {
        let mode = TermMode::APP_CURSOR;

        let up = Keystroke::parse("up").unwrap();
        assert_eq!(keystroke_to_bytes(&up, mode), Some(b"\x1bOA".to_vec()));

        let down = Keystroke::parse("down").unwrap();
        assert_eq!(keystroke_to_bytes(&down, mode), Some(b"\x1bOB".to_vec()));

        let right = Keystroke::parse("right").unwrap();
        assert_eq!(keystroke_to_bytes(&right, mode), Some(b"\x1bOC".to_vec()));

        let left = Keystroke::parse("left").unwrap();
        assert_eq!(keystroke_to_bytes(&left, mode), Some(b"\x1bOD".to_vec()));
    }

    #[test]
    fn modified_navigation_keys_preserve_modifiers_in_both_cursor_modes() {
        for mode in [TermMode::empty(), TermMode::APP_CURSOR] {
            for (key, expected) in [
                ("ctrl-left", "\x1b[1;5D"),
                ("shift-right", "\x1b[1;2C"),
                ("alt-up", "\x1b[1;3A"),
                ("ctrl-alt-shift-down", "\x1b[1;8B"),
                ("ctrl-home", "\x1b[1;5H"),
                ("shift-end", "\x1b[1;2F"),
            ] {
                let bytes = keystroke_to_bytes(&Keystroke::parse(key).unwrap(), mode);
                assert_eq!(bytes.as_deref(), Some(expected.as_bytes()), "{key} in {mode:?}");
            }
        }
    }

    #[test]
    fn editing_paging_and_function_keys_keep_their_modifiers() {
        for mode in [TermMode::empty(), TermMode::APP_CURSOR] {
            for (key, expected) in [
                ("delete", "\x1b[3~"), ("ctrl-delete", "\x1b[3;5~"),
                ("insert", "\x1b[2~"), ("shift-insert", "\x1b[2;2~"),
                ("ctrl-pageup", "\x1b[5;5~"), ("shift-pagedown", "\x1b[6;2~"),
                ("f1", "\x1bOP"), ("shift-f1", "\x1b[1;2P"),
                ("alt-f2", "\x1b[1;3Q"), ("ctrl-f3", "\x1b[1;5R"),
                ("ctrl-shift-f4", "\x1b[1;6S"), ("ctrl-alt-f5", "\x1b[15;7~"),
                ("shift-f10", "\x1b[21;2~"), ("ctrl-alt-shift-f12", "\x1b[24;8~"),
                ("backspace", "\x7f"), ("alt-backspace", "\x1b\x7f"),
            ] {
                let bytes = keystroke_to_bytes(&Keystroke::parse(key).unwrap(), mode);
                assert_eq!(bytes.as_deref(), Some(expected.as_bytes()), "{key} in {mode:?}");
            }
        }
    }

    #[test]
    fn home_and_end_follow_application_cursor_mode() {
        for (key, expected) in [("home", "\x1bOH"), ("end", "\x1bOF")] {
            let bytes = keystroke_to_bytes(&Keystroke::parse(key).unwrap(), TermMode::APP_CURSOR);
            assert_eq!(bytes.as_deref(), Some(expected.as_bytes()), "{key}");
        }
    }

    #[test]
    fn test_navigation_keys() {
        let mode = TermMode::empty();

        let home = Keystroke::parse("home").unwrap();
        assert_eq!(keystroke_to_bytes(&home, mode), Some(b"\x1b[H".to_vec()));

        let end = Keystroke::parse("end").unwrap();
        assert_eq!(keystroke_to_bytes(&end, mode), Some(b"\x1b[F".to_vec()));

        let pageup = Keystroke::parse("pageup").unwrap();
        assert_eq!(keystroke_to_bytes(&pageup, mode), Some(b"\x1b[5~".to_vec()));

        let pagedown = Keystroke::parse("pagedown").unwrap();
        assert_eq!(
            keystroke_to_bytes(&pagedown, mode),
            Some(b"\x1b[6~".to_vec())
        );

        let insert = Keystroke::parse("insert").unwrap();
        assert_eq!(keystroke_to_bytes(&insert, mode), Some(b"\x1b[2~".to_vec()));

        let delete = Keystroke::parse("delete").unwrap();
        assert_eq!(keystroke_to_bytes(&delete, mode), Some(b"\x1b[3~".to_vec()));
    }

    #[test]
    fn test_function_keys() {
        let mode = TermMode::empty();

        let f1 = Keystroke::parse("f1").unwrap();
        assert_eq!(keystroke_to_bytes(&f1, mode), Some(b"\x1bOP".to_vec()));

        let f2 = Keystroke::parse("f2").unwrap();
        assert_eq!(keystroke_to_bytes(&f2, mode), Some(b"\x1bOQ".to_vec()));

        let f5 = Keystroke::parse("f5").unwrap();
        assert_eq!(keystroke_to_bytes(&f5, mode), Some(b"\x1b[15~".to_vec()));

        let f12 = Keystroke::parse("f12").unwrap();
        assert_eq!(keystroke_to_bytes(&f12, mode), Some(b"\x1b[24~".to_vec()));
    }

    #[test]
    fn test_ctrl_combinations() {
        let mode = TermMode::empty();

        // Ctrl+A = 0x01
        let ctrl_a = Keystroke::parse("ctrl-a").unwrap();
        assert_eq!(keystroke_to_bytes(&ctrl_a, mode), Some(vec![0x01]));

        // Ctrl+C = 0x03
        let ctrl_c = Keystroke::parse("ctrl-c").unwrap();
        assert_eq!(keystroke_to_bytes(&ctrl_c, mode), Some(vec![0x03]));

        // Ctrl+Z = 0x1a
        let ctrl_z = Keystroke::parse("ctrl-z").unwrap();
        assert_eq!(keystroke_to_bytes(&ctrl_z, mode), Some(vec![0x1a]));

        // Ctrl+Space = 0x00
        let ctrl_space = Keystroke::parse("ctrl-space").unwrap();
        assert_eq!(keystroke_to_bytes(&ctrl_space, mode), Some(vec![0x00]));
    }

    #[test]
    fn test_alt_combinations() {
        let mode = TermMode::empty();

        // Alt+a sends ESC followed by 'a'
        let alt_a = Keystroke::parse("alt-a").unwrap();
        assert_eq!(keystroke_to_bytes(&alt_a, mode), Some(b"\x1ba".to_vec()));

        // Alt+x sends ESC followed by 'x'
        let alt_x = Keystroke::parse("alt-x").unwrap();
        assert_eq!(keystroke_to_bytes(&alt_x, mode), Some(b"\x1bx".to_vec()));
    }

    #[test]
    fn test_regular_characters() {
        let mode = TermMode::empty();

        let a = Keystroke::parse("a").unwrap();
        assert_eq!(keystroke_to_bytes(&a, mode), Some(b"a".to_vec()));

        let z = Keystroke::parse("z").unwrap();
        assert_eq!(keystroke_to_bytes(&z, mode), Some(b"z".to_vec()));

        let zero = Keystroke::parse("0").unwrap();
        assert_eq!(keystroke_to_bytes(&zero, mode), Some(b"0".to_vec()));
    }

    #[test]
    fn test_space_key() {
        let mode = TermMode::empty();

        let space = Keystroke::parse("space").unwrap();
        assert_eq!(keystroke_to_bytes(&space, mode), Some(b" ".to_vec()));
    }

    #[test]
    fn platform_and_function_modified_keys_produce_no_bytes() {
        for mode in [TermMode::empty(), TermMode::APP_CURSOR] {
            for spec in [
                "cmd-enter",
                "cmd-c",
                "cmd-a",
                "cmd-space",
                "cmd-left",
                "cmd-f1",
                "cmd-ctrl-c",
            ] {
                let mut key = Keystroke::parse(spec).unwrap();
                assert_eq!(keystroke_to_bytes(&key, mode), None, "{spec} in {mode:?}");
                if key.key.len() == 1 {
                    key.key_char = Some(key.key.clone());
                    assert_eq!(keystroke_to_bytes(&key, mode), None, "{spec} with key_char");
                }
            }
            let fn_a = Keystroke {
                modifiers: gpui::Modifiers { function: true, ..Default::default() },
                key: "a".into(),
                key_char: Some("a".into()),
            };
            assert_eq!(keystroke_to_bytes(&fn_a, mode), None, "fn-a in {mode:?}");
        }
    }

    #[test]
    fn alt_and_extra_ctrl_combinations_encode_expected_bytes() {
        for mode in [TermMode::empty(), TermMode::APP_CURSOR] {
            for (spec, expected) in [
                ("alt-enter", b"\x1b\r".as_slice()),
                ("alt-space", b"\x1b ".as_slice()),
                ("alt-escape", b"\x1b\x1b".as_slice()),
                ("alt-tab", b"\x1b\t".as_slice()),
                ("alt-shift-tab", b"\x1b\x1b[Z".as_slice()),
                ("ctrl-alt-a", b"\x1b\x01".as_slice()),
                ("ctrl-alt-space", b"\x1b\x00".as_slice()),
                ("alt-shift-a", b"\x1bA".as_slice()),
                ("ctrl-/", b"\x1f".as_slice()),
                ("ctrl-alt-/", b"\x1b\x1f".as_slice()),
                ("ctrl-@", b"\x00".as_slice()),
                ("ctrl-2", b"\x00".as_slice()),
                ("ctrl-6", b"\x1e".as_slice()),
            ] {
                let key = Keystroke::parse(spec).unwrap();
                assert_eq!(
                    keystroke_to_bytes(&key, mode).as_deref(),
                    Some(expected),
                    "{spec} in {mode:?}",
                );
            }

            // Realistic GPUI keystrokes with key_char populated (case and accents).
            let alt_shift_a = Keystroke {
                modifiers: gpui::Modifiers { alt: true, shift: true, ..Default::default() },
                key: "a".into(),
                key_char: Some("A".into()),
            };
            assert_eq!(keystroke_to_bytes(&alt_shift_a, mode).as_deref(), Some(b"\x1bA".as_slice()));

            let alt_accent = Keystroke {
                modifiers: gpui::Modifiers { alt: true, ..Default::default() },
                key: "é".into(),
                key_char: Some("é".into()),
            };
            assert_eq!(
                keystroke_to_bytes(&alt_accent, mode).as_deref(),
                Some("\x1bé".as_bytes()),
            );

            let plain_accent = Keystroke {
                modifiers: gpui::Modifiers::default(),
                key: "é".into(),
                key_char: None,
            };
            assert_eq!(
                keystroke_to_bytes(&plain_accent, mode).as_deref(),
                Some("é".as_bytes()),
            );
        }
    }
}
