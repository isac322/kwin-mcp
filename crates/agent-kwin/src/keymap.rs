//! Key names, KeyChord grammar and the US QWERTY character map, all as Linux evdev keycodes.

use crate::error::{Error, Result};
use crate::pyfmt::repr_str;

pub(crate) const SHIFT_KEYCODE: u32 = 42;

/// The first name of a keycode is its canonical one.
static MODIFIER_KEYS: [(&str, u32); 6] = [
    ("shift", SHIFT_KEYCODE),
    ("ctrl", 29),
    ("control", 29),
    ("alt", 56),
    ("super", 125),
    ("meta", 125),
];

/// The first name of a keycode is its canonical one.
static SPECIAL_KEYS: [(&str, u32); 36] = [
    ("return", 28),
    ("enter", 28),
    ("tab", 15),
    ("escape", 1),
    ("backspace", 14),
    ("delete", 111),
    ("space", 57),
    ("up", 103),
    ("down", 108),
    ("left", 105),
    ("right", 106),
    ("home", 102),
    ("end", 107),
    ("page_up", 104),
    ("pageup", 104),
    ("page_down", 109),
    ("pagedown", 109),
    ("insert", 110),
    ("f1", 59),
    ("f2", 60),
    ("f3", 61),
    ("f4", 62),
    ("f5", 63),
    ("f6", 64),
    ("f7", 65),
    ("f8", 66),
    ("f9", 67),
    ("f10", 68),
    ("f11", 87),
    ("f12", 88),
    ("print", 99),
    ("scroll_lock", 70),
    ("pause", 119),
    ("caps_lock", 58),
    ("num_lock", 69),
    ("menu", 127),
];

/// Rows of the US QWERTY layout: plain characters, shifted characters, keycodes.
static QWERTY_ROWS: [(&str, &str, &[u32]); 4] = [
    ("`1234567890-=", "~!@#$%^&*()_+", &[41, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]),
    ("qwertyuiop[]\\", "QWERTYUIOP{}|", &[16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 43]),
    ("asdfghjkl;'", "ASDFGHJKL:\"", &[30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40]),
    ("zxcvbnm,./", "ZXCVBNM<>?", &[44, 45, 46, 47, 48, 49, 50, 51, 52, 53]),
];

fn lookup(table: &[(&str, u32)], name: &str) -> Option<u32> {
    table.iter().find(|(known, _)| *known == name).map(|(_, code)| *code)
}

/// The keycode that types `character`, and whether it needs shift.
fn char_key(character: char) -> Option<(u32, bool)> {
    match character {
        ' ' => return Some((57, false)),
        '\t' => return Some((15, false)),
        '\n' => return Some((28, false)),
        _ => {}
    }
    QWERTY_ROWS.iter().find_map(|(plain, shifted, codes)| {
        let code_in = |row: &str| row.chars().position(|known| known == character);
        code_in(plain)
            .map(|index| (codes[index], false))
            .or_else(|| code_in(shifted).map(|index| (codes[index], true)))
    })
}

/// The keycode and shift state of every character of `text`.
///
/// The single source of truth for what `keyboard_type` accepts: the error names every character
/// the key map cannot produce.
pub(crate) fn text_keys(text: &str) -> Result<Vec<(u32, bool)>> {
    let mut keys = Vec::with_capacity(text.len());
    let mut unsupported: Vec<char> = Vec::new();
    for character in text.chars() {
        match char_key(character) {
            Some(key) => keys.push(key),
            None if !unsupported.contains(&character) => unsupported.push(character),
            None => {}
        }
    }
    if unsupported.is_empty() {
        return Ok(keys);
    }
    let names: Vec<String> =
        unsupported.iter().map(|character| repr_str(&character.to_string())).collect();
    Err(Error::invalid(format!(
        "keyboard_type cannot type {}.\nRetry with method=\"unicode\".",
        names.join(", ")
    )))
}

/// Reject text `keyboard_type` cannot type, before any input backend is touched.
pub fn check_typeable(text: &str) -> Result<()> {
    text_keys(text).map(drop)
}

/// The canonical lowercase name of a keycode (`shift`, `return`, `a`).
pub fn key_name(keycode: u32) -> String {
    let named = MODIFIER_KEYS.iter().chain(&SPECIAL_KEYS).find(|(_, code)| *code == keycode);
    if let Some((name, _)) = named {
        return (*name).to_owned();
    }
    QWERTY_ROWS
        .iter()
        .find_map(|(plain, _, codes)| {
            let index = codes.iter().position(|code| *code == keycode)?;
            plain.chars().nth(index)
        })
        .map_or_else(|| format!("keycode {keycode}"), String::from)
}

/// The keycode of a main key, and whether it needs shift. Letters ignore case like every other
/// name: `A` is the `a` key.
fn key_code(name: &str) -> Option<(u32, bool)> {
    let lower = name.to_lowercase();
    if let Some(code) = lookup(&SPECIAL_KEYS, &lower) {
        return Some((code, false));
    }
    // `+` separates names, so the character has a name of its own.
    if lower == "plus" {
        return char_key('+');
    }
    let mut characters = lower.chars();
    match (characters.next(), characters.next()) {
        (Some(character), None) => char_key(character),
        _ => None,
    }
}

/// Parse a KeyChord into keycodes: modifiers in chord order, then the main key.
///
/// Names are `+`-joined and case-insensitive. A chord of modifiers only uses its last modifier as
/// the main key (`ctrl+shift`). When several non-modifier names are given, the last one is the
/// main key. A shifted symbol as the main key adds shift (`?` is `shift+/`).
pub fn chord_keycodes(chord: &str) -> Result<Vec<u32>> {
    let mut keycodes = Vec::new();
    let mut main = None;
    for part in chord.split('+') {
        let name = part.trim();
        if let Some(modifier) = lookup(&MODIFIER_KEYS, &name.to_lowercase()) {
            keycodes.push(modifier);
        } else if let Some(key) = key_code(name) {
            main = Some(key);
        } else {
            return Err(Error::invalid(format!("Unknown key: {chord}")));
        }
    }
    if let Some((code, needs_shift)) = main {
        if needs_shift && !keycodes.contains(&SHIFT_KEYCODE) {
            keycodes.push(SHIFT_KEYCODE);
        }
        keycodes.push(code);
    }
    Ok(keycodes)
}

/// Resolve the `modifiers` KeyChord of a pointer gesture.
pub fn modifier_keycodes(chord: Option<&str>) -> Result<Vec<u32>> {
    let Some(chord) = chord else { return Ok(Vec::new()) };
    chord
        .split('+')
        .map(|name| {
            lookup(&MODIFIER_KEYS, &name.to_lowercase())
                .ok_or_else(|| Error::invalid(format!("Unknown modifier: {}", repr_str(name))))
        })
        .collect()
}

/// Every distinct keycode `keyboard_type` presses for `text`, including shift when needed.
///
/// Characters the key map cannot produce are skipped; [`check_typeable`] rejects them.
pub fn text_keycodes(text: &str) -> Vec<u32> {
    let mut keycodes = Vec::new();
    let mut add = |code| {
        if !keycodes.contains(&code) {
            keycodes.push(code);
        }
    };
    for (code, needs_shift) in text.chars().filter_map(char_key) {
        add(code);
        if needs_shift {
            add(SHIFT_KEYCODE);
        }
    }
    keycodes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::paste_chord;

    const SHIFT: u32 = 42;
    const CTRL: u32 = 29;
    const ALT: u32 = 56;
    const SUPER: u32 = 125;

    #[test]
    fn chord_grammar() {
        let cases: [(&str, &[u32]); 28] = [
            ("ctrl+shift+t", &[CTRL, SHIFT, 20]),
            ("shift+ctrl+t", &[SHIFT, CTRL, 20]),
            ("alt+F4", &[ALT, 62]),
            ("Control+c", &[CTRL, 46]),
            ("CTRL+C", &[CTRL, 46]),
            ("meta+a", &[SUPER, 30]),
            ("Super+a", &[SUPER, 30]),
            ("Return", &[28]),
            ("enter", &[28]),
            ("f11", &[87]),
            ("Left", &[105]),
            ("page_up", &[104]),
            ("PageUp", &[104]),
            ("ctrl+Return", &[CTRL, 28]),
            ("a", &[30]),
            ("1", &[2]),
            ("ctrl + a", &[CTRL, 30]),
            // Modifiers only: the last modifier is the main key.
            ("shift", &[SHIFT]),
            ("ctrl+shift", &[CTRL, SHIFT]),
            // A modifier after the main key still goes first.
            ("a+shift", &[SHIFT, 30]),
            // A shifted symbol adds shift once, after the modifiers of the chord.
            ("?", &[SHIFT, 53]),
            ("ctrl+?", &[CTRL, SHIFT, 53]),
            ("shift+?", &[SHIFT, 53]),
            ("plus", &[SHIFT, 13]),
            ("ctrl+plus", &[CTRL, SHIFT, 13]),
            // Letters ignore case, and only the main key counts.
            ("A", &[30]),
            ("?+a", &[30]),
            ("a+?", &[SHIFT, 53]),
        ];
        for (chord, expected) in cases {
            assert_eq!(chord_keycodes(chord).as_deref(), Ok(expected), "{chord}");
        }
    }

    #[test]
    fn unknown_chord_names_are_errors() {
        for chord in ["foo", "ctrl+foo", "foo+a", "", "ctrl+", "ctrl++", "f13"] {
            assert_eq!(
                chord_keycodes(chord),
                Err(Error::invalid(format!("Unknown key: {chord}"))),
                "{chord}"
            );
        }
    }

    #[test]
    fn gesture_modifiers() {
        let cases: [(Option<&str>, &[u32]); 4] = [
            (None, &[]),
            (Some("ctrl"), &[CTRL]),
            (Some("ctrl+shift"), &[CTRL, SHIFT]),
            (Some("Control+META+alt"), &[CTRL, SUPER, ALT]),
        ];
        for (chord, expected) in cases {
            assert_eq!(modifier_keycodes(chord).as_deref(), Ok(expected), "{chord:?}");
        }
        for (chord, bad) in [("ctrl+a", "a"), ("hyper", "hyper"), ("", "")] {
            assert_eq!(
                modifier_keycodes(Some(chord)),
                Err(Error::invalid(format!("Unknown modifier: '{bad}'")))
            );
        }
    }

    #[test]
    fn canonical_key_names() {
        for (keycode, name) in [
            (SHIFT, "shift"),
            (CTRL, "ctrl"),
            (ALT, "alt"),
            (SUPER, "super"),
            (28, "return"),
            (104, "page_up"),
            (62, "f4"),
            (105, "left"),
            (57, "space"),
            (30, "a"),
            (2, "1"),
            (999, "keycode 999"),
        ] {
            assert_eq!(key_name(keycode), name);
        }
        for chord in ["ctrl+shift+t", "control+meta+Return", "alt+F4", "shift+A"] {
            let codes = chord_keycodes(chord).unwrap();
            let names: Vec<String> = codes.iter().copied().map(key_name).collect();
            assert_eq!(chord_keycodes(&names.join("+")), Ok(codes));
        }
    }

    #[test]
    fn text_keycodes_include_shift_only_for_shifted_characters() {
        assert_eq!(text_keycodes("ab"), [30, 48]);
        assert_eq!(text_keycodes("aA"), [30, SHIFT]);
        assert_eq!(text_keycodes("!"), [2, SHIFT]);
        assert_eq!(text_keycodes("\n"), [28]);
        assert!(text_keycodes("é").is_empty());
    }

    #[test]
    fn untypeable_characters_are_named_once_in_order() {
        assert_eq!(check_typeable("Hello, World!\t\n~|"), Ok(()));
        assert_eq!(
            check_typeable("é한aé"),
            Err(Error::invalid(
                "keyboard_type cannot type 'é', '한'.\nRetry with method=\"unicode\"."
            ))
        );
    }

    #[test]
    fn paste_chords_parse_as_key_chords() {
        for class in ["org.kde.kate", "org.kde.konsole"] {
            let chord = paste_chord(Some(class)).unwrap();
            let names: Vec<String> =
                chord_keycodes(chord).unwrap().into_iter().map(key_name).collect();
            assert_eq!(names.join("+"), chord);
        }
    }
}
