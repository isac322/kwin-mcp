//! Key names, KeyChord grammar and the US QWERTY character map, all as Linux evdev keycodes.
//!
//! A chord names characters as a US keyboard spells them; [`Layout`] says which keys type them.

use crate::error::{Error, Result};
use crate::layout::{Layout, Stroke};
use crate::pyfmt::repr_str;

// The usual keys of the modifiers. The code names them everywhere by these; `Layout::key` says
// which key to press.
pub(crate) const SHIFT_KEYCODE: u32 = 42;
pub(crate) const CTRL_KEYCODE: u32 = 29;
pub(crate) const ALT_KEYCODE: u32 = 56;
pub(crate) const SUPER_KEYCODE: u32 = 125;
pub(crate) const ALTGR_KEYCODE: u32 = 100;

/// The first name of a keycode is its canonical one.
static MODIFIER_KEYS: [(&str, u32); 6] = [
    ("shift", SHIFT_KEYCODE),
    ("ctrl", CTRL_KEYCODE),
    ("control", CTRL_KEYCODE),
    ("alt", ALT_KEYCODE),
    ("super", SUPER_KEYCODE),
    ("meta", SUPER_KEYCODE),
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

/// The US key that types `character`.
pub(crate) fn us_stroke(character: char) -> Option<Stroke> {
    let stroke = |code, shift| Some(Stroke { code, shift, altgr: false });
    if let Some(code) = layout_free_key(character) {
        return stroke(code, false);
    }
    QWERTY_ROWS.iter().find_map(|(plain, shifted, codes)| {
        let code_in = |row: &str| row.chars().position(|known| known == character);
        code_in(plain)
            .and_then(|index| stroke(codes[index], false))
            .or_else(|| code_in(shifted).and_then(|index| stroke(codes[index], true)))
    })
}

/// The key of a character that is typed the same on every layout.
fn layout_free_key(character: char) -> Option<u32> {
    match character {
        ' ' => Some(57),
        '\t' => Some(15),
        '\n' => Some(28),
        _ => None,
    }
}

/// The other character on the US key of `character`: `?` for `/`.
fn us_shifted(character: char) -> Option<char> {
    QWERTY_ROWS.iter().find_map(|(plain, shifted, _)| {
        let index = plain.chars().position(|known| known == character)?;
        shifted.chars().nth(index)
    })
}

/// The character on the US key of `character` without shift: `/` for `?`.
fn us_unshifted(character: char) -> Option<char> {
    QWERTY_ROWS.iter().find_map(|(plain, shifted, _)| {
        let index = shifted.chars().position(|known| known == character)?;
        plain.chars().nth(index)
    })
}

/// Reject text `keyboard_type` cannot type on any layout, before a session is needed. The error
/// names every such character.
pub fn check_typeable(text: &str) -> Result<()> {
    all_typed(text, us_stroke, "").map(drop)
}

/// Whether `text` has a character whose key depends on the keyboard layout.
pub(crate) fn text_needs_layout(text: &str) -> bool {
    text.chars().any(|character| layout_free_key(character).is_none())
}

/// The key press of every character of `text`.
pub(crate) fn text_strokes(text: &str, layout: &Layout) -> Result<Vec<Stroke>> {
    let stroke = |character| match layout_free_key(character) {
        Some(_) => us_stroke(character),
        None => layout.stroke(character),
    };
    let place = match layout {
        Layout::Us => String::new(),
        Layout::Desktop { .. } => {
            format!(" with the active keyboard layout ({})", layout.name())
        }
    };
    all_typed(text, stroke, &place)
}

fn all_typed(
    text: &str,
    stroke: impl Fn(char) -> Option<Stroke>,
    place: &str,
) -> Result<Vec<Stroke>> {
    let mut strokes = Vec::with_capacity(text.len());
    let mut unsupported: Vec<char> = Vec::new();
    for character in text.chars() {
        match stroke(character) {
            Some(stroke) => strokes.push(stroke),
            None if !unsupported.contains(&character) => unsupported.push(character),
            None => {}
        }
    }
    if unsupported.is_empty() {
        return Ok(strokes);
    }
    let names: Vec<String> =
        unsupported.iter().map(|character| repr_str(&character.to_string())).collect();
    Err(Error::invalid(format!(
        "keyboard_type cannot type {}{place}.\nRetry with method=\"unicode\".",
        names.join(", ")
    )))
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

/// A key to press, and what it is pressed for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Press {
    /// What the key is; a modifier goes by its usual key.
    pub code: u32,
    /// The key that goes down for it.
    pub key: u32,
    role: Role,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// A modifier or another key the caller named.
    Named,
    /// A modifier the layout needs for a character; the caller did not name it.
    Implied,
    /// The key of a character of the chord.
    Character {
        character: char,
        /// The modifiers that go up with it: all that a symbol needs, but not the shift the caller
        /// named for a letter.
        modifiers: &'static [u32],
        /// Whether a US keyboard has the character on the same keys.
        as_on_us: bool,
    },
}

impl Press {
    /// A key for `code` on `layout`; fails for a modifier that no key sets.
    fn on(layout: &Layout, code: u32, role: Role) -> Result<Self> {
        Ok(Self { code, key: key_on(layout, code)?, role })
    }

    pub fn is_implied(&self) -> bool {
        self.role == Role::Implied
    }

    fn is_for(&self, wanted: char) -> bool {
        matches!(self.role, Role::Character { character, .. } if character == wanted)
    }

    fn needs(&self, modifier: u32) -> bool {
        matches!(self.role, Role::Character { modifiers, .. } if modifiers.contains(&modifier))
    }

    /// The name `keyboard_hold` reports and releases the key by, given every held key.
    ///
    /// Keys go by their US names. A symbol that US has on other keys names all the keys it needs.
    pub fn name(&self, held: &[Self]) -> String {
        match self.role {
            Role::Named => key_name(self.code),
            Role::Implied => held
                .iter()
                .find(|press| press.needs(self.code))
                .filter(|press| !matches!(press.role, Role::Character { as_on_us: true, .. }))
                .map_or_else(|| key_name(self.code), |press| press.name(held)),
            Role::Character { character, as_on_us, .. } => {
                if as_on_us && !character.is_ascii_alphabetic() {
                    key_name(self.code)
                } else {
                    character_name(character)
                }
            }
        }
    }
}

/// The key to press on `layout` for `code`; fails for a modifier that no key sets.
pub fn key_on(layout: &Layout, code: u32) -> Result<u32> {
    layout.key(code).ok_or_else(|| {
        Error::invalid(format!(
            "Cannot press {}: the active keyboard layout ({}) has no key for it.",
            key_name(code),
            layout.name()
        ))
    })
}

/// The name of a character in a chord; `+` separates names, so it has a name of its own.
fn character_name(character: char) -> String {
    if character == '+' { "plus".to_owned() } else { character.to_string() }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MainKey {
    /// A chord of modifiers only: the last one is the main key (`ctrl+shift`).
    Modifier,
    /// A key that is the same on every layout.
    Named(u32),
    Character(char),
}

/// A parsed KeyChord: modifiers, then the main key.
///
/// Names are `+`-joined and case-insensitive, letters too: `A` is the `a` key. When several
/// non-modifier names are given, the last one is the main key. A shifted symbol adds shift: `?` is
/// `shift+/`, and both mean the character `?`, wherever the layout has it.
#[derive(Debug)]
pub struct Chord<'a> {
    text: &'a str,
    modifiers: Vec<u32>,
    main: MainKey,
}

impl<'a> Chord<'a> {
    pub fn parse(text: &'a str) -> Result<Self> {
        let mut modifiers = Vec::new();
        let mut main = MainKey::Modifier;
        for part in text.split('+') {
            let name = part.trim().to_lowercase();
            let mut characters = name.chars();
            if let Some(modifier) = lookup(&MODIFIER_KEYS, &name) {
                modifiers.push(modifier);
            } else if let Some(code) = lookup(&SPECIAL_KEYS, &name) {
                main = MainKey::Named(code);
            } else if name == "plus" {
                main = MainKey::Character('+');
            } else if let (Some(character), None) = (characters.next(), characters.next())
                && us_stroke(character).is_some()
            {
                main = MainKey::Character(character);
            } else {
                return Err(Error::invalid(format!("Unknown key: {text}")));
            }
        }
        if let MainKey::Character(character) = &mut main
            && !character.is_ascii_alphabetic()
            && modifiers.contains(&SHIFT_KEYCODE)
        {
            *character = us_shifted(*character).unwrap_or(*character);
        }
        Ok(Self { text, modifiers, main })
    }

    /// Whether the chord has a character, whose key depends on the keyboard layout.
    pub fn needs_layout(&self) -> bool {
        matches!(self.main, MainKey::Character(_))
    }

    pub fn has_modifiers(&self) -> bool {
        !self.modifiers.is_empty()
    }

    /// The keys to press, modifiers first in chord order. `in_shortcut` says that a held modifier
    /// already makes this key part of a shortcut.
    pub fn presses(&self, layout: &Layout, in_shortcut: bool) -> Result<Vec<Press>> {
        let mut presses = self
            .modifiers
            .iter()
            .map(|code| Press::on(layout, *code, Role::Named))
            .collect::<Result<Vec<Press>>>()?;
        let character = match self.main {
            MainKey::Modifier => return Ok(presses),
            MainKey::Named(code) => {
                presses.push(Press::on(layout, code, Role::Named)?);
                return Ok(presses);
            }
            MainKey::Character(character) => character,
        };
        let shift = self.modifiers.contains(&SHIFT_KEYCODE);
        let is_letter = character.is_ascii_alphabetic();
        if is_letter && (in_shortcut || self.modifiers.iter().any(|code| *code != SHIFT_KEYCODE)) {
            let code = layout.shortcut_key(character).ok_or_else(|| {
                Error::invalid(format!(
                    "Cannot press {}: no configured keyboard layout has a usable '{character}' key \
                     (active layout: {}).\nAdd a layout with Latin letters to the desktop's keyboard \
                     settings.",
                    repr_str(self.text),
                    layout.name()
                ))
            })?;
            let role = Role::Character { character, modifiers: &[], as_on_us: false };
            presses.push(Press::on(layout, code, role)?);
            return Ok(presses);
        }

        let typed = if is_letter && shift { character.to_ascii_uppercase() } else { character };
        let stroke = layout.stroke(typed).ok_or_else(|| {
            Error::invalid(format!(
                "Cannot press {}: the active keyboard layout ({}) has no key for {}.\n\
                 Insert the character with keyboard_type(method=\"unicode\").",
                repr_str(self.text),
                layout.name(),
                repr_str(&typed.to_string())
            ))
        })?;
        // The modifiers of the layout replace the shift of the US spelling.
        presses.retain(|press| press.code != SHIFT_KEYCODE || stroke.shift);
        for code in stroke.modifiers().iter().copied() {
            if !presses.iter().any(|press| press.code == code) {
                presses.push(Press::on(layout, code, Role::Implied)?);
            }
        }
        let own_shift = stroke.shift && !(is_letter && shift);
        let role = Role::Character {
            character,
            modifiers: Stroke { shift: own_shift, ..stroke }.modifiers(),
            as_on_us: us_stroke(typed) == Some(stroke),
        };
        presses.push(Press::on(layout, stroke.code, role)?);
        Ok(presses)
    }

    /// Whether the main key is a symbol that this layout types with another press than US.
    pub fn is_moved_symbol(&self, layout: &Layout) -> bool {
        matches!(self.main, MainKey::Character(character)
            if !character.is_ascii_alphabetic() && layout.stroke(character) != us_stroke(character))
    }

    /// Whether every key of the chord is in `held`, on whatever layout it was pressed.
    pub fn is_held(&self, held: &[Press]) -> bool {
        self.held_release(held)
            .is_some_and(|codes| codes.iter().all(|code| held.iter().any(|key| key.code == *code)))
    }

    /// The keycodes that release this chord, main key last: those its character was pressed with,
    /// since the layout may have changed. `None` when its character is not held.
    pub fn held_release(&self, held: &[Press]) -> Option<Vec<u32>> {
        let MainKey::Character(character) = self.main else {
            let mut codes = self.modifiers.clone();
            if let MainKey::Named(code) = self.main {
                codes.push(code);
            }
            return Some(codes);
        };
        if let Some(main) = held.iter().find(|press| press.is_for(character)) {
            return Some(self.release_of(main, held));
        }
        // `shift` and `/` held one after the other make up `shift+/`.
        let base = us_unshifted(character)?;
        let main = held.iter().find(|press| press.is_for(base))?;
        let is_shift = |press: &Press| press.code == SHIFT_KEYCODE && press.role == Role::Named;
        if !self.modifiers.contains(&SHIFT_KEYCODE) || !held.iter().any(is_shift) {
            return None;
        }
        let mut codes = self.release_of(main, held);
        if !codes.contains(&SHIFT_KEYCODE) {
            codes.insert(0, SHIFT_KEYCODE);
        }
        Some(codes)
    }

    fn release_of(&self, main: &Press, held: &[Press]) -> Vec<u32> {
        let needed_by_others =
            |code: u32| held.iter().any(|press| press.role != main.role && press.needs(code));
        // The shift in the spelling of a symbol belongs to the symbol.
        let own = self.named_modifiers().filter(|code| !main.needs(*code));
        let shared = [SHIFT_KEYCODE, ALTGR_KEYCODE].into_iter();
        let shared = shared.filter(|code| main.needs(*code) && !needed_by_others(*code));
        own.chain(shared).chain([main.code]).collect()
    }

    /// The modifiers the chord names, without the shift that spells a symbol.
    fn named_modifiers(&self) -> impl Iterator<Item = u32> {
        let is_symbol = matches!(self.main, MainKey::Character(character)
            if !character.is_ascii_alphabetic());
        self.modifiers.iter().copied().filter(move |code| !(is_symbol && *code == SHIFT_KEYCODE))
    }

    /// The keycodes that release this chord on `layout` although its character is not held.
    ///
    /// A key that is down for another character stays out of it.
    pub fn unheld_release(&self, layout: &Layout, held: &[Press]) -> Result<Vec<u32>> {
        let presses = self.presses(layout, false)?;
        let free = |press: &Press| match press.role {
            Role::Named => true,
            Role::Implied => !held.iter().any(|key| key.needs(press.code)),
            Role::Character { .. } => held
                .iter()
                .find(|key| key.code == press.code)
                .is_none_or(|key| key.name(held) == press.name(&presses)),
        };
        Ok(presses.iter().filter(|press| free(press)).map(|press| press.code).collect())
    }

    /// The keycodes of the named modifiers in `held`.
    pub fn held_modifiers(&self, held: &[Press]) -> Vec<u32> {
        self.named_modifiers().filter(|code| held.iter().any(|key| key.code == *code)).collect()
    }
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::input::paste_chord;
    use crate::layout::Keymap;

    const SHIFT: u32 = 42;
    const CTRL: u32 = 29;
    const ALT: u32 = 56;
    const SUPER: u32 = 125;

    fn chord_keycodes(chord: &str) -> Result<Vec<u32>> {
        let presses = Chord::parse(chord)?.presses(&Layout::Us, false)?;
        Ok(presses.into_iter().map(|press| press.code).collect())
    }

    /// The keys of a German keyboard these tests use.
    fn german() -> Layout {
        let stroke = |code, shift, altgr| Stroke { code, shift, altgr };
        let strokes = vec![
            ('a', stroke(30, false, false)),
            ('y', stroke(44, false, false)),
            ('z', stroke(21, false, false)),
            ('+', stroke(27, false, false)),
            ('Z', stroke(21, true, false)),
            ('/', stroke(8, true, false)),
            ('?', stroke(12, true, false)),
            ('@', stroke(16, false, true)),
        ];
        let keymap = Keymap::from_strokes(vec![("German", strokes)]);
        Layout::Desktop { keymap: Arc::new(keymap), group: 0 }
    }

    fn german_presses(chord: &str) -> Vec<Press> {
        Chord::parse(chord).unwrap().presses(&german(), false).unwrap()
    }

    #[test]
    fn a_chord_follows_the_characters_of_the_layout() {
        let altgr = ALTGR_KEYCODE;
        let cases: [(&str, &[(u32, &str)]); 10] = [
            ("ctrl+z", &[(CTRL, "ctrl"), (21, "z")]),
            ("ctrl+shift+z", &[(CTRL, "ctrl"), (SHIFT, "shift"), (21, "z")]),
            ("shift+z", &[(SHIFT, "shift"), (21, "z")]),
            // A symbol on other keys than on US names every key it needs.
            ("?", &[(SHIFT, "?"), (12, "?")]),
            ("ctrl+?", &[(CTRL, "ctrl"), (SHIFT, "?"), (12, "?")]),
            ("/", &[(SHIFT, "/"), (8, "/")]),
            ("shift+2", &[(altgr, "@"), (16, "@")]),
            // A shift in the chord is a named key.
            ("shift+/", &[(SHIFT, "shift"), (12, "?")]),
            ("ctrl+plus", &[(CTRL, "ctrl"), (27, "plus")]),
            ("shift+Return", &[(SHIFT, "shift"), (28, "return")]),
        ];
        for (chord, expected) in cases {
            let presses = german_presses(chord);
            let presses: Vec<_> =
                presses.iter().map(|press| (press.code, press.name(&presses))).collect();
            let expected: Vec<_> =
                expected.iter().map(|(code, name)| (*code, (*name).to_owned())).collect();
            assert_eq!(presses, expected, "{chord}");
        }
    }

    #[test]
    fn held_keys_are_found_by_any_spelling_of_their_chord() {
        for (pressed, released) in [
            ("@", "shift+2"),
            ("shift+2", "@"),
            ("/", "/"),
            ("?", "shift+/"),
            ("shift+/", "?"),
            ("plus", "shift+="),
            ("ctrl+z", "ctrl+z"),
        ] {
            let held = german_presses(pressed);
            let codes: Vec<u32> = held.iter().map(|press| press.code).collect();
            let chord = Chord::parse(released).unwrap();
            assert_eq!(chord.held_release(&held), Some(codes), "{pressed} released as {released}");
            assert!(chord.is_held(&held), "{pressed} held as {released}");
        }
        for (pressed, other) in
            [("ctrl+z", "ctrl+shift+z"), ("ctrl", "ctrl+z"), ("?", "/"), ("shift+/", "/")]
        {
            let held = german_presses(pressed);
            assert!(!Chord::parse(other).unwrap().is_held(&held), "{pressed} held as {other}");
        }
    }

    #[test]
    fn a_character_without_a_key_is_refused() {
        let refusal = |chord: &str| {
            Chord::parse(chord).unwrap().presses(&german(), false).unwrap_err().to_string()
        };
        assert_eq!(
            refusal("ctrl+^"),
            "Cannot press 'ctrl+^': the active keyboard layout (German) has no key for '^'.\n\
             Insert the character with keyboard_type(method=\"unicode\")."
        );
        assert_eq!(
            refusal("ctrl+w"),
            "Cannot press 'ctrl+w': no configured keyboard layout has a usable 'w' key \
             (active layout: German).\nAdd a layout with Latin letters to the desktop's keyboard \
             settings."
        );
        assert_eq!(
            text_strokes("a^ `^", &german()),
            Err(Error::invalid(
                "keyboard_type cannot type '^', '`' with the active keyboard layout (German).\n\
                 Retry with method=\"unicode\"."
            ))
        );
    }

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
