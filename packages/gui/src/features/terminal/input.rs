//! Keyboard, text and input-method mapping for the interactive terminal.
//!
//! Desktop platforms deliver a `KeyDown` for physical keys and separate text events for
//! printable characters and input methods. `KeyDown` encodes only non-text keys and
//! Ctrl/Alt combinations through Ghostty's key encoder (application cursor keys, kitty
//! keyboard, modifyOtherKeys).
//!
//! Clipboard shortcuts follow terminal conventions: Ctrl+Shift+C/V on Linux and Windows,
//! Cmd+C/V on Apple platforms; Ctrl+C with a selection on Linux and Windows copies it like
//! Windows Terminal, without one it is ^C. A plain Ctrl+V is ^V (Vim block selection, the
//! shell's quoted insert); the native shortcut request is vetoed before the clipboard is
//! read, independently of key/paste delivery order.
//!
//! Wheel and touch scrolling over a full-screen program ([`wheel_route`]) are sent to it:
//! negotiated mouse wheel reports while it tracks the mouse, else arrow keys (alternate scroll).
//!
//! Android and iOS edit a hidden editor ([`ImeBridge`]); its composing region is shown
//! at the cursor ([`ImeEdit::preedit`], [`preedit_cells`]) until the input method commits it.

use makepad_widgets::{KeyCode, KeyModifiers, event::utf16_range_to_utf8};
use psess_terminal::{Key, Modes, Modifiers};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// What one `KeyDown` does in the terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyCommand {
    /// Encode and send the key; a `TextInput` the same key produces is not sent again.
    Send(Key, Modifiers),
    Copy,
    SelectAll,
    Find,
    /// Text keys (sent from `TextInput`), modifiers, platform paste and app shortcuts.
    Ignore,
}

pub fn modifiers(m: KeyModifiers) -> Modifiers {
    Modifiers {
        shift: m.shift,
        control: m.control,
        alt: m.alt,
        logo: m.logo,
    }
}

/// A key with its own terminal encoding, independent of the text it types.
fn named(code: KeyCode) -> Option<Key> {
    Some(match code {
        KeyCode::ReturnKey | KeyCode::NumpadEnter => Key::Enter,
        KeyCode::Tab => Key::Tab,
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Escape => Key::Escape,
        KeyCode::ArrowUp => Key::Up,
        KeyCode::ArrowDown => Key::Down,
        KeyCode::ArrowLeft => Key::Left,
        KeyCode::ArrowRight => Key::Right,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::Insert => Key::Insert,
        KeyCode::Delete => Key::Delete,
        KeyCode::F1 => Key::F(1),
        KeyCode::F2 => Key::F(2),
        KeyCode::F3 => Key::F(3),
        KeyCode::F4 => Key::F(4),
        KeyCode::F5 => Key::F(5),
        KeyCode::F6 => Key::F(6),
        KeyCode::F7 => Key::F(7),
        KeyCode::F8 => Key::F(8),
        KeyCode::F9 => Key::F(9),
        KeyCode::F10 => Key::F(10),
        KeyCode::F11 => Key::F(11),
        KeyCode::F12 => Key::F(12),
        _ => return None,
    })
}

/// A text key by its unshifted US-layout character.
fn character(code: KeyCode) -> Option<Key> {
    let ch = match code {
        KeyCode::KeyA => 'a',
        KeyCode::KeyB => 'b',
        KeyCode::KeyC => 'c',
        KeyCode::KeyD => 'd',
        KeyCode::KeyE => 'e',
        KeyCode::KeyF => 'f',
        KeyCode::KeyG => 'g',
        KeyCode::KeyH => 'h',
        KeyCode::KeyI => 'i',
        KeyCode::KeyJ => 'j',
        KeyCode::KeyK => 'k',
        KeyCode::KeyL => 'l',
        KeyCode::KeyM => 'm',
        KeyCode::KeyN => 'n',
        KeyCode::KeyO => 'o',
        KeyCode::KeyP => 'p',
        KeyCode::KeyQ => 'q',
        KeyCode::KeyR => 'r',
        KeyCode::KeyS => 's',
        KeyCode::KeyT => 't',
        KeyCode::KeyU => 'u',
        KeyCode::KeyV => 'v',
        KeyCode::KeyW => 'w',
        KeyCode::KeyX => 'x',
        KeyCode::KeyY => 'y',
        KeyCode::KeyZ => 'z',
        KeyCode::Key0 | KeyCode::Numpad0 => '0',
        KeyCode::Key1 | KeyCode::Numpad1 => '1',
        KeyCode::Key2 | KeyCode::Numpad2 => '2',
        KeyCode::Key3 | KeyCode::Numpad3 => '3',
        KeyCode::Key4 | KeyCode::Numpad4 => '4',
        KeyCode::Key5 | KeyCode::Numpad5 => '5',
        KeyCode::Key6 | KeyCode::Numpad6 => '6',
        KeyCode::Key7 | KeyCode::Numpad7 => '7',
        KeyCode::Key8 | KeyCode::Numpad8 => '8',
        KeyCode::Key9 | KeyCode::Numpad9 => '9',
        KeyCode::Minus | KeyCode::NumpadSubtract => '-',
        KeyCode::Equals | KeyCode::NumpadEquals => '=',
        KeyCode::LBracket => '[',
        KeyCode::RBracket => ']',
        KeyCode::Backslash => '\\',
        KeyCode::Semicolon => ';',
        KeyCode::Quote => '\'',
        KeyCode::Comma => ',',
        KeyCode::Period | KeyCode::NumpadDecimal => '.',
        KeyCode::Slash | KeyCode::NumpadDivide => '/',
        KeyCode::Backtick => '`',
        KeyCode::Space => return Some(Key::Space),
        _ => return None,
    };
    Some(Key::Char(ch))
}

/// The terminal meaning of a `KeyDown` on a platform (`apple`: Cmd is the command key;
/// `select_all`: the native toolbar action, not a physical Ctrl+A).
pub fn key_command(
    code: KeyCode,
    m: KeyModifiers,
    has_selection: bool,
    apple: bool,
    select_all: bool,
) -> KeyCommand {
    if select_all {
        return KeyCommand::SelectAll;
    }
    if matches!(
        code,
        KeyCode::Control
            | KeyCode::Alt
            | KeyCode::Shift
            | KeyCode::Logo
            | KeyCode::Capslock
            | KeyCode::Unknown
    ) {
        return KeyCommand::Ignore;
    }
    let mods = modifiers(m);
    if apple && m.logo {
        // Command shortcuts belong to the app; the terminal takes copy, select all and find.
        return match code {
            KeyCode::KeyC => KeyCommand::Copy,
            KeyCode::KeyA => KeyCommand::SelectAll,
            KeyCode::KeyF => KeyCommand::Find,
            _ => KeyCommand::Ignore,
        };
    }
    if m.control && !m.alt && code == KeyCode::KeyV {
        // Only the platform's terminal paste shortcut was consumed by the clipboard.
        return if paste_shortcut(m, apple) {
            KeyCommand::Ignore
        } else {
            KeyCommand::Send(Key::Char('v'), mods)
        };
    }
    if !apple && m.control && !m.alt {
        match code {
            KeyCode::KeyC if m.shift || has_selection => return KeyCommand::Copy,
            KeyCode::KeyF if m.shift => return KeyCommand::Find,
            KeyCode::KeyA if m.shift => return KeyCommand::SelectAll,
            _ => {}
        }
    }
    if let Some(key) = named(code) {
        return KeyCommand::Send(key, mods);
    }
    match character(code) {
        Some(key) if m.control || m.alt || (m.logo && !apple) => KeyCommand::Send(key, mods),
        _ => KeyCommand::Ignore,
    }
}

/// Whether the native clipboard shortcut belongs to the terminal rather than the PTY.
pub fn paste_shortcut(m: KeyModifiers, apple: bool) -> bool {
    !m.alt
        && if apple {
            m.logo && !m.control
        } else {
            m.control && m.shift && !m.logo
        }
}

/// Where wheel and touch scrolling go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WheelRoute {
    /// The local scrollback.
    Scrollback,
    /// Arrow keys, one per row (the alternate screen has no scrollback).
    Arrows,
    /// Negotiated mouse wheel reports to the program tracking the mouse.
    Mouse,
}

pub fn wheel_route(modes: Modes) -> WheelRoute {
    if modes.mouse_tracking {
        WheelRoute::Mouse
    } else if modes.alternate_screen {
        WheelRoute::Arrows
    } else {
        WheelRoute::Scrollback
    }
}

/// Whole rows scrolled by `delta` pixels plus the carried remainder, which keeps slow
/// trackpad scrolling from being lost: (rows, negative = up; the new remainder).
pub fn wheel_rows(carry: f64, delta: f64, row_height: f64) -> (i64, f64) {
    if row_height <= 0.0 {
        return (0, 0.0);
    }
    let total = carry + delta / row_height;
    let rows = total.trunc();
    (rows as i64, total - rows)
}

/// Committed text as terminal input: a typed newline is Enter (CR).
pub fn text_bytes(text: &str) -> Vec<u8> {
    text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
}

/// A single typed character combined with sticky key-bar modifiers, as an encodable key.
pub fn sticky_key(text: &str, mods: Modifiers) -> Option<(Key, Modifiers)> {
    let mut chars = text.chars();
    let (Some(ch), None) = (chars.next(), chars.next()) else {
        return None;
    };
    if ch == ' ' {
        return Some((Key::Space, mods));
    }
    let lower = ch.to_ascii_lowercase();
    let mappable =
        lower.is_ascii_lowercase() || lower.is_ascii_digit() || "-=[]\\;',./`".contains(lower);
    mappable.then_some((
        Key::Char(lower),
        Modifiers {
            shift: mods.shift || ch.is_ascii_uppercase(),
            ..mods
        },
    ))
}

/// The hidden editor the input method edits. Each snapshot's committed text (the
/// editor minus its composing region) is diffed against the previous snapshot's: removals
/// become DEL, insertions are sent; the composing region (Hangul syllables, predicted words)
/// is sent only once committed. The editor starts as one no-break space, which makes
/// Backspace on an "empty" terminal line observable and does not start a sentence (no
/// auto-capitalization).
///
/// The bridge never rewrites the editor while edits are in flight: an echo the platform
/// refuses (the IME already sent a newer revision) would make every later snapshot repeat
/// text. Instead it asks for a reset after Enter, an emptied editor or a long line, which the
/// view republishes rather than amending a native edit in progress.
pub struct ImeBridge {
    /// The committed text the editor holds.
    base: String,
}

pub const IME_SENTINEL: &str = "\u{a0}";

/// Committed characters after which an idle editor is reset, bounding the text the input
/// method keeps.
const IME_RESET_AFTER: usize = 1024;

/// One input-method edit as terminal input.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ImeEdit<'a> {
    /// Still composing; drawn at the cursor, not sent to the PTY.
    pub preedit: &'a str,
    /// Characters to rub out with DEL.
    pub removed: usize,
    pub inserted: String,
    /// Publish [`IME_SENTINEL`] again once composition is idle.
    pub reset: bool,
}

impl Default for ImeBridge {
    fn default() -> Self {
        Self {
            base: IME_SENTINEL.to_owned(),
        }
    }
}

impl ImeBridge {
    /// The editor was republished as [`IME_SENTINEL`].
    pub fn reset(&mut self) {
        self.base.clear();
        self.base.push_str(IME_SENTINEL);
    }

    /// Applies an editor snapshot; `composing` is the UTF-16 composing range.
    pub fn apply<'a>(&mut self, text: &'a str, composing: Option<(usize, usize)>) -> ImeEdit<'a> {
        let composing = composing.filter(|(start, end)| start < end);
        let (before, preedit, after) = match composing {
            Some(range) => {
                let (start, end) = utf16_range_to_utf8(text, range);
                (&text[..start], &text[start..end], &text[end..])
            }
            None => (text, "", ""),
        };
        let prefix: usize = self
            .base
            .chars()
            .zip(before.chars().chain(after.chars()))
            .take_while(|(a, b)| a == b)
            .map(|(ch, _)| ch.len_utf8())
            .sum();
        let removed = self.base[prefix..].chars().count();
        let mut inserted = String::with_capacity(before.len() + after.len() - prefix);
        if prefix < before.len() {
            inserted.push_str(&before[prefix..]);
        }
        inserted.push_str(&after[prefix.saturating_sub(before.len())..]);
        self.base.truncate(prefix);
        self.base.push_str(&inserted);
        let reset = text.is_empty()
            || inserted.contains(['\r', '\n'])
            || (composing.is_none()
                && self.base.len() > IME_RESET_AFTER
                && self.base.chars().count() > IME_RESET_AFTER);
        ImeEdit {
            preedit,
            removed,
            inserted,
            reset,
        }
    }
}

/// Keep the composing caret in the row without splitting a wide glyph or
/// laying out an arbitrarily long, invisible prefix on every redraw.
pub fn preedit_cells(
    text: &str,
    cols: usize,
) -> (usize, impl Iterator<Item = (&str, usize)>) {
    let width = |grapheme: &str| grapheme.width().clamp(1, 2);
    let mut cells = 0;
    let mut start = text.len();
    for (index, grapheme) in text.grapheme_indices(true).rev() {
        let next = cells + width(grapheme);
        if next > cols {
            break;
        }
        cells = next;
        start = index;
    }
    let visible = text[start..]
        .graphemes(true)
        .map(move |grapheme| (grapheme, width(grapheme)));
    (cells, visible)
}

/// Incremental `TextInput` can also replace the previous input without a document
/// snapshot; rub out the tracked text and send the replacement.
#[derive(Default)]
pub struct ReplaceTracker {
    last: usize,
}

impl ReplaceTracker {
    /// The DEL count and the text for one `TextInput`.
    pub fn apply(&mut self, input: &str, replace_last: bool) -> usize {
        let removed = if replace_last { self.last } else { 0 };
        self.last = input.chars().count();
        removed
    }

    /// A key or paste ended the replaceable input.
    pub fn clear(&mut self) {
        self.last = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(control: bool, shift: bool, alt: bool, logo: bool) -> KeyModifiers {
        KeyModifiers {
            shift,
            control,
            alt,
            logo,
        }
    }

    #[test]
    fn printable_keys_wait_for_text_and_combos_encode() {
        assert_eq!(
            key_command(
                KeyCode::KeyA,
                m(false, false, false, false),
                false,
                false,
                false
            ),
            KeyCommand::Ignore
        );
        assert_eq!(
            key_command(
                KeyCode::KeyA,
                m(false, true, false, false),
                false,
                false,
                false
            ),
            KeyCommand::Ignore
        );
        assert!(matches!(
            key_command(
                KeyCode::KeyA,
                m(true, false, false, false),
                false,
                false,
                false
            ),
            KeyCommand::Send(Key::Char('a'), _)
        ));
        assert!(matches!(
            key_command(
                KeyCode::KeyB,
                m(false, false, true, false),
                false,
                true,
                false
            ),
            KeyCommand::Send(Key::Char('b'), _)
        ));
        assert!(matches!(
            key_command(
                KeyCode::ArrowUp,
                m(false, true, false, false),
                false,
                false,
                false
            ),
            KeyCommand::Send(Key::Up, _)
        ));
        assert_eq!(
            key_command(
                KeyCode::Control,
                m(true, false, false, false),
                false,
                false,
                false
            ),
            KeyCommand::Ignore
        );
    }

    #[test]
    fn ctrl_c_interrupts_unless_copying() {
        let ctrl = m(true, false, false, false);
        assert!(matches!(
            key_command(KeyCode::KeyC, ctrl, false, false, false),
            KeyCommand::Send(Key::Char('c'), _)
        ));
        assert_eq!(
            key_command(KeyCode::KeyC, ctrl, true, false, false),
            KeyCommand::Copy
        );
        assert_eq!(
            key_command(
                KeyCode::KeyC,
                m(true, true, false, false),
                false,
                false,
                false
            ),
            KeyCommand::Copy
        );
        // macOS: Ctrl+C is always ^C, Cmd+C copies.
        assert!(matches!(
            key_command(KeyCode::KeyC, ctrl, true, true, false),
            KeyCommand::Send(Key::Char('c'), _)
        ));
        assert_eq!(
            key_command(
                KeyCode::KeyC,
                m(false, false, false, true),
                true,
                true,
                false
            ),
            KeyCommand::Copy
        );
        assert_eq!(
            key_command(
                KeyCode::KeyW,
                m(false, false, false, true),
                false,
                true,
                false
            ),
            KeyCommand::Ignore
        );
        assert!(matches!(
            key_command(KeyCode::KeyV, ctrl, false, false, false),
            KeyCommand::Send(Key::Char('v'), _)
        ));
        assert!(matches!(
            key_command(KeyCode::KeyV, ctrl, false, true, false),
            KeyCommand::Send(Key::Char('v'), _)
        ));
        assert_eq!(
            key_command(
                KeyCode::KeyV,
                m(true, true, false, false),
                false,
                false,
                false
            ),
            KeyCommand::Ignore
        );
        assert_eq!(
            key_command(
                KeyCode::KeyV,
                m(false, false, false, true),
                false,
                true,
                false
            ),
            KeyCommand::Ignore
        );
        assert!(matches!(
            key_command(
                KeyCode::KeyV,
                m(true, true, false, false),
                false,
                true,
                false
            ),
            KeyCommand::Send(Key::Char('v'), _)
        ));
        assert_eq!(
            key_command(KeyCode::KeyA, ctrl, false, false, true),
            KeyCommand::SelectAll
        );
        assert!(matches!(
            key_command(KeyCode::KeyA, ctrl, false, false, false),
            KeyCommand::Send(Key::Char('a'), _)
        ));
    }

    #[test]
    fn sticky_modifiers_map_typed_characters() {
        let ctrl = Modifiers {
            control: true,
            ..Modifiers::default()
        };
        assert_eq!(sticky_key("c", ctrl), Some((Key::Char('c'), ctrl)));
        assert_eq!(
            sticky_key("C", ctrl),
            Some((
                Key::Char('c'),
                Modifiers {
                    shift: true,
                    ..ctrl
                }
            ))
        );
        assert_eq!(sticky_key("한", ctrl), None);
        assert_eq!(sticky_key("ab", ctrl), None);
        assert_eq!(text_bytes("a\nb"), b"a\rb");
    }

    #[test]
    fn android_composition_is_sent_only_when_committed() {
        let mut ime = ImeBridge::default();
        let s = IME_SENTINEL;
        assert_eq!(
            ime.apply(&format!("{s}ㅎ"), Some((1, 2))),
            ImeEdit {
                preedit: "ㅎ",
                ..Default::default()
            }
        );
        assert_eq!(
            ime.apply(&format!("{s}한"), Some((1, 2))),
            ImeEdit {
                preedit: "한",
                ..Default::default()
            }
        );
        assert_eq!(
            ime.apply(&format!("{s}한ㄱ"), Some((2, 3))),
            ImeEdit {
                preedit: "ㄱ",
                removed: 0,
                inserted: "한".into(),
                reset: false
            }
        );
        assert_eq!(
            ime.apply(&format!("{s}한글 "), None),
            ImeEdit {
                preedit: "",
                removed: 0,
                inserted: "글 ".into(),
                reset: false
            }
        );
        // Later snapshots continue from the editor's text, never from an assumed reset.
        assert_eq!(
            ime.apply(&format!("{s}한글 ab"), Some((5, 6))),
            ImeEdit {
                preedit: "b",
                removed: 0,
                inserted: "a".into(),
                reset: false
            }
        );
        assert_eq!(
            ime.apply(&format!("{s}한글 a"), None),
            ImeEdit {
                preedit: "",
                removed: 0,
                inserted: String::new(),
                reset: false
            }
        );
        // Backspacing past the sentinel rubs out the shell's text and asks for a reset.
        assert_eq!(
            ime.apply("", None),
            ImeEdit {
                preedit: "",
                removed: 5,
                inserted: String::new(),
                reset: true
            }
        );
        ime.reset();
        assert_eq!(
            ime.apply(&format!("{s}ls\n"), None),
            ImeEdit {
                preedit: "",
                removed: 0,
                inserted: "ls\n".into(),
                reset: true
            }
        );
    }

    #[test]
    fn android_composition_is_drawn_until_committed() {
        let s = IME_SENTINEL;
        let mut ime = ImeBridge::default();
        assert_eq!(ime.apply(&format!("{s}한ㄱ"), Some((2, 3))).preedit, "ㄱ");
        assert_eq!(ime.apply(&format!("{s}😀한"), Some((3, 4))).preedit, "한");
        assert_eq!(ime.apply(&format!("{s}한"), None).preedit, "");
        assert_eq!(ime.apply(&format!("{s}한"), Some((2, 2))).preedit, "");
        let (cells, visible) = preedit_cells("ㄱ한a", 4);
        assert_eq!(cells, 3);
        assert_eq!(visible.collect::<Vec<_>>(), [("한", 2), ("a", 1)]);
        let (cells, visible) = preedit_cells("한ㄱ", 2);
        assert_eq!(cells, 2);
        assert_eq!(visible.collect::<Vec<_>>(), [("ㄱ", 2)]);
    }

    #[test]
    fn android_middle_composition_does_not_repeat_a_committed_suffix() {
        let mut ime = ImeBridge::default();
        let s = IME_SENTINEL;
        assert_eq!(ime.apply(&format!("{s}😀ab"), None).inserted, "😀ab");
        assert_eq!(
            ime.apply(&format!("{s}😀한ab"), Some((3, 4))),
            ImeEdit {
                preedit: "한",
                ..Default::default()
            }
        );
        assert_eq!(
            ime.apply(&format!("{s}😀하ac"), Some((3, 4))),
            ImeEdit {
                preedit: "하",
                removed: 1,
                inserted: "c".into(),
                reset: false
            }
        );
    }

    #[test]
    fn ios_replacements_rub_out_the_previous_input() {
        let mut tracker = ReplaceTracker::default();
        assert_eq!(tracker.apply("ㅎ", false), 0);
        assert_eq!(tracker.apply("하", true), 1);
        assert_eq!(tracker.apply("한", true), 1);
        assert_eq!(tracker.apply("a", false), 0);
    }

    #[test]
    fn terminal_clipboard_shortcuts_are_explicit() {
        assert!(!paste_shortcut(m(true, false, false, false), false));
        assert!(!paste_shortcut(m(true, false, false, false), true));
        assert!(paste_shortcut(m(true, true, false, false), false));
        assert!(paste_shortcut(m(false, false, false, true), true));
        assert!(!paste_shortcut(m(true, true, true, false), false));
    }

    #[test]
    fn wheel_goes_to_full_screen_programs() {
        let modes = |alternate_screen, mouse_tracking| Modes {
            alternate_screen,
            mouse_tracking,
            ..Modes::default()
        };
        assert_eq!(wheel_route(modes(false, false)), WheelRoute::Scrollback);
        assert_eq!(wheel_route(modes(true, false)), WheelRoute::Arrows);
        assert_eq!(wheel_route(modes(true, true)), WheelRoute::Mouse);
        assert_eq!(wheel_route(modes(false, true)), WheelRoute::Mouse);
        let (rows, carry) = wheel_rows(0.0, 30.0, 16.0);
        assert_eq!(rows, 1);
        assert_eq!(wheel_rows(carry, 4.0, 16.0).0, 1);
        assert_eq!(wheel_rows(0.0, -40.0, 16.0).0, -2);
        assert_eq!(wheel_rows(0.3, 5.0, 0.0), (0, 0.0));
    }
}
