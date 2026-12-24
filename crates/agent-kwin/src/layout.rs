//! What each key types on the desktop: the active layout of the XKB keymap KWin reads key events
//! with.

use std::ffi::{CStr, CString};
use std::sync::{Arc, LazyLock};

use regex::Regex;
use xkbcommon_dl::{
    XkbCommon, xkb_context, xkb_context_flags, xkb_key_direction, xkb_keymap,
    xkb_keymap_compile_flags, xkb_keymap_format, xkb_state, xkb_state_component, xkbcommon_option,
};

use crate::deps;
use crate::error::{Error, Result};
use crate::keymap::{ALTGR_KEYCODE, SHIFT_KEYCODE, us_stroke};

/// XKB keycodes are evdev keycodes plus 8.
const XKB_OFFSET: u32 = 8;

/// The keys that type characters: the four rows, the extra key next to the left shift of ISO
/// keyboards, and those of Japanese and Brazilian keyboards, Ro next to the right shift and Yen
/// next to backspace. The keypad is left out, since Num Lock changes what it types.
fn typing_keycodes() -> impl Iterator<Item = u32> {
    (2..=13).chain(16..=27).chain(30..=41).chain(43..=53).chain([86, 89, 124])
}

/// One key press with the modifiers that select a character on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stroke {
    pub code: u32,
    pub shift: bool,
    pub altgr: bool,
}

impl Stroke {
    pub fn modifiers(self) -> &'static [u32] {
        match (self.shift, self.altgr) {
            (false, false) => &[],
            (true, false) => &[SHIFT_KEYCODE],
            (false, true) => &[ALTGR_KEYCODE],
            (true, true) => &[SHIFT_KEYCODE, ALTGR_KEYCODE],
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Group {
    name: String,
    /// Every character a key types, fewest modifiers first. Dead keys type none.
    strokes: Vec<(char, Stroke)>,
}

impl Group {
    /// The key that types `character`: the one of the US layout if it does.
    fn stroke(&self, character: char, plain_only: bool) -> Option<Stroke> {
        let mut found = self
            .strokes
            .iter()
            .filter(|(typed, stroke)| {
                *typed == character && !(plain_only && (stroke.shift || stroke.altgr))
            })
            .map(|(_, stroke)| *stroke);
        us_stroke(character)
            .filter(|us| found.clone().any(|stroke| stroke == *us))
            .or_else(|| found.next())
    }

    fn types_ascii(&self, code: u32) -> bool {
        self.strokes.iter().any(|(character, stroke)| {
            *stroke == Stroke { code, shift: false, altgr: false } && character.is_ascii()
        })
    }
}

/// The layouts ("groups") of a keymap, in their configured order.
#[derive(Debug, PartialEq, Eq)]
pub struct Keymap {
    groups: Vec<Group>,
}

impl Keymap {
    /// Read the keymap `text` KWin sent.
    pub fn parse(text: &[u8]) -> Result<Self> {
        let xkb = xkbcommon_option().ok_or_else(|| {
            let missing = deps::missing("libxkbcommon");
            Error::runtime(format!("Cannot read the desktop's keyboard layout: {missing}"))
        })?;
        // KWin leaves out the terminating NUL; other senders of XKB keymaps include it.
        let text = CString::new(text.strip_suffix(b"\0").unwrap_or(text)).ok();
        text.and_then(|text| Some(XkbKeymap::compile(xkb, &text)?.groups(&text.to_string_lossy())))
            .filter(|groups| !groups.is_empty())
            .map(|groups| Self { groups })
            .ok_or_else(|| Error::runtime("Cannot read the desktop's keyboard layout"))
    }

    pub fn group_count(&self) -> usize {
        self.groups.len()
    }

    #[cfg(test)]
    pub(crate) fn from_strokes(groups: Vec<(&str, Vec<(char, Stroke)>)>) -> Self {
        let group = |(name, strokes): (&str, _)| Group { name: name.to_owned(), strokes };
        Self { groups: groups.into_iter().map(group).collect() }
    }
}

/// The layout key events are read with right now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Layout {
    /// The US layout every virtual session is pinned to.
    #[default]
    Us,
    /// One group of the desktop's keymap.
    Desktop { keymap: Arc<Keymap>, group: usize },
}

impl Layout {
    pub fn name(&self) -> &str {
        match self {
            Self::Us => "English (US)",
            Self::Desktop { keymap, group } => &keymap.groups[*group].name,
        }
    }

    /// The key that types `character`, if the layout has one.
    pub fn stroke(&self, character: char) -> Option<Stroke> {
        match self {
            Self::Us => us_stroke(character),
            Self::Desktop { keymap, group } => keymap.groups[*group].stroke(character, false),
        }
    }

    /// The key of `letter` in a shortcut.
    ///
    /// Toolkits read the shortcuts of a layout without Latin letters through the first other
    /// layout that has one on the pressed key. A key with an ASCII character of its own in the
    /// active or an earlier layout may be read as that character, so it is not used.
    pub fn shortcut_key(&self, letter: char) -> Option<u32> {
        let (keymap, active) = match self {
            Self::Us => return us_stroke(letter).map(|stroke| stroke.code),
            Self::Desktop { keymap, group } => (keymap, *group),
        };
        if let Some(stroke) = keymap.groups[active].stroke(letter, true) {
            return Some(stroke.code);
        }
        let (position, code) = keymap
            .groups
            .iter()
            .enumerate()
            .find_map(|(position, group)| Some((position, group.stroke(letter, true)?.code)))?;
        let mut read_first = keymap.groups[..position].iter().chain([&keymap.groups[active]]);
        (!read_first.any(|group| group.types_ascii(code))).then_some(code)
    }
}

/// The name of a group, for error messages. The bindings lack the call that returns it.
fn group_name(text: &str, group: u32) -> String {
    static NAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"\bname\[(?:Group)?(\d+)\]\s*=\s*"([^"]*)""#).expect("a valid pattern")
    });
    let number = (group + 1).to_string();
    NAME.captures_iter(text)
        .find(|captures| captures[1] == number)
        .map_or_else(|| format!("layout {number}"), |captures| captures[2].to_owned())
}

struct XkbContext {
    xkb: &'static XkbCommon,
    raw: *mut xkb_context,
}

impl Drop for XkbContext {
    fn drop(&mut self) {
        // SAFETY: `raw` is the context this value owns.
        unsafe { (self.xkb.xkb_context_unref)(self.raw) }
    }
}

struct XkbKeymap {
    xkb: &'static XkbCommon,
    raw: *mut xkb_keymap,
}

impl Drop for XkbKeymap {
    fn drop(&mut self) {
        // SAFETY: `raw` is the keymap this value owns.
        unsafe { (self.xkb.xkb_keymap_unref)(self.raw) }
    }
}

impl XkbKeymap {
    fn compile(xkb: &'static XkbCommon, text: &CStr) -> Option<Self> {
        // The keymap is complete, so no include path is needed.
        let flags = xkb_context_flags::XKB_CONTEXT_NO_DEFAULT_INCLUDES;
        // SAFETY: the call has no pointer arguments; a null result is checked.
        let context = unsafe { (xkb.xkb_context_new)(flags) };
        if context.is_null() {
            return None;
        }
        let context = XkbContext { xkb, raw: context };
        // SAFETY: the context is live and `text` is a NUL-terminated string; the keymap keeps its
        // own reference to the context.
        let raw = unsafe {
            (xkb.xkb_keymap_new_from_string)(
                context.raw,
                text.as_ptr(),
                xkb_keymap_format::XKB_KEYMAP_FORMAT_TEXT_V1,
                xkb_keymap_compile_flags::XKB_KEYMAP_COMPILE_NO_FLAGS,
            )
        };
        (!raw.is_null()).then_some(Self { xkb, raw })
    }

    fn groups(&self, text: &str) -> Vec<Group> {
        // SAFETY: the keymap is live.
        let count = unsafe { (self.xkb.xkb_keymap_num_layouts)(self.raw) };
        (0..count)
            .map(|group| Group { name: group_name(text, group), strokes: self.strokes(group) })
            .collect()
    }

    fn strokes(&self, group: u32) -> Vec<(char, Stroke)> {
        [(false, false), (true, false), (false, true), (true, true)]
            .into_iter()
            .filter_map(|(shift, altgr)| self.level(group, shift, altgr))
            .flatten()
            .collect()
    }

    /// What every key types with these modifiers pressed.
    ///
    /// `None` when the modifier keys do something else in this keymap, such as switching the
    /// layout or locking a modifier.
    fn level(&self, group: u32, shift: bool, altgr: bool) -> Option<Vec<(char, Stroke)>> {
        // SAFETY: the keymap is live; a null result is checked.
        let raw = unsafe { (self.xkb.xkb_state_new)(self.raw) };
        if raw.is_null() {
            return None;
        }
        let state = XkbState { xkb: self.xkb, raw };
        state.lock_group(group);
        let modifiers = Stroke { code: 0, shift, altgr }.modifiers();
        for modifier in modifiers {
            state.key(*modifier, xkb_key_direction::XKB_KEY_DOWN);
        }
        if state.group() != group {
            return None;
        }
        let typed = typing_keycodes()
            .filter_map(|code| Some((state.character(code)?, Stroke { code, shift, altgr })))
            .collect();
        for modifier in modifiers.iter().rev() {
            state.key(*modifier, xkb_key_direction::XKB_KEY_UP);
        }
        (state.group() == group && state.modifiers() == 0).then_some(typed)
    }
}

struct XkbState {
    xkb: &'static XkbCommon,
    raw: *mut xkb_state,
}

impl Drop for XkbState {
    fn drop(&mut self) {
        // SAFETY: `raw` is the state this value owns.
        unsafe { (self.xkb.xkb_state_unref)(self.raw) }
    }
}

// SAFETY of every call below: the state is live, and no other pointer is passed.
impl XkbState {
    fn lock_group(&self, group: u32) {
        unsafe { (self.xkb.xkb_state_update_mask)(self.raw, 0, 0, 0, 0, 0, group) };
    }

    fn key(&self, code: u32, direction: xkb_key_direction) {
        unsafe { (self.xkb.xkb_state_update_key)(self.raw, code + XKB_OFFSET, direction) };
    }

    fn group(&self) -> u32 {
        let component = xkb_state_component::XKB_STATE_LAYOUT_EFFECTIVE;
        unsafe { (self.xkb.xkb_state_serialize_layout)(self.raw, component) }
    }

    fn modifiers(&self) -> u32 {
        let component = xkb_state_component::XKB_STATE_MODS_EFFECTIVE;
        unsafe { (self.xkb.xkb_state_serialize_mods)(self.raw, component) }
    }

    /// The printable character a key types; a dead key types none.
    fn character(&self, code: u32) -> Option<char> {
        let typed = unsafe {
            let keysym = (self.xkb.xkb_state_key_get_one_sym)(self.raw, code + XKB_OFFSET);
            (self.xkb.xkb_keysym_to_utf32)(keysym)
        };
        char::from_u32(typed).filter(|character| !character.is_control())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(code: u32) -> Stroke {
        Stroke { code, shift: false, altgr: false }
    }

    fn desktop(groups: Vec<(&str, Vec<(char, Stroke)>)>, group: usize) -> Layout {
        Layout::Desktop { keymap: Arc::new(Keymap::from_strokes(groups)), group }
    }

    #[test]
    fn group_names_come_from_the_symbols_section() {
        let text = "level_name[1]= \"Base\"; name[1]=\"Spanish\";\n name[Group2]=\"English (US)\";";
        assert_eq!(group_name(text, 0), "Spanish");
        assert_eq!(group_name(text, 1), "English (US)");
        assert_eq!(group_name(text, 2), "layout 3");
    }

    #[test]
    fn the_us_key_wins_over_another_key_with_the_same_character() {
        let us_less = Stroke { code: 51, shift: true, altgr: false };
        let layout = desktop(vec![("us", vec![('<', plain(86)), ('<', us_less)])], 0);
        assert_eq!(layout.stroke('<'), Some(us_less));
        let layout = desktop(vec![("de", vec![('<', plain(86)), ('<', plain(87))])], 0);
        assert_eq!(layout.stroke('<'), Some(plain(86)));
    }

    /// The layout of a keymap with shift, AltGr and `keys`: each has an evdev keycode and its
    /// keysyms without a modifier, with shift, with AltGr and with both.
    fn compiled(keys: &[(u32, &str)]) -> Layout {
        let codes: String =
            keys.iter().map(|(code, _)| format!("<K{code}> = {};\n", code + XKB_OFFSET)).collect();
        let symbols: String = keys
            .iter()
            .map(|(code, levels)| format!("key <K{code}> {{ type = \"KEY\", [{levels}] }};\n"))
            .collect();
        let text = format!(
            r#"xkb_keymap {{
            xkb_keycodes {{ minimum = 8; maximum = 255; <SHFT> = 50; <ALGR> = 108; {codes} }};
            xkb_types {{
                virtual_modifiers LevelThree;
                type "MODIFIER" {{ modifiers = none; }};
                type "KEY" {{
                    modifiers = Shift+LevelThree;
                    map[Shift] = Level2;
                    map[LevelThree] = Level3;
                    map[Shift+LevelThree] = Level4;
                }};
            }};
            xkb_compat {{
                virtual_modifiers LevelThree;
                interpret Shift_L {{ action = SetMods(modifiers=Shift); }};
                interpret ISO_Level3_Shift {{
                    virtualModifier = LevelThree;
                    action = SetMods(modifiers=LevelThree);
                }};
            }};
            xkb_symbols {{
                name[Group1] = "Test";
                key <SHFT> {{ type = "MODIFIER", [Shift_L] }};
                key <ALGR> {{ type = "MODIFIER", [ISO_Level3_Shift] }};
                modifier_map Shift {{ <SHFT> }};
                modifier_map Mod5 {{ <ALGR> }};
                {symbols}
            }};
            }};"#
        );
        Layout::Desktop { keymap: Arc::new(Keymap::parse(text.as_bytes()).unwrap()), group: 0 }
    }

    #[test]
    fn japanese_backslash_underscore_and_bar_are_on_the_ro_and_yen_keys() {
        let layout = compiled(&[
            (43, "bracketright, braceright"),
            (89, "backslash, underscore"),
            (124, "yen, bar"),
        ]);
        let shift = |code| Stroke { code, shift: true, altgr: false };
        assert_eq!(layout.stroke('\\'), Some(plain(89)));
        assert_eq!(layout.stroke('_'), Some(shift(89)));
        assert_eq!(layout.stroke('|'), Some(shift(124)));
        assert_eq!(layout.stroke(']'), Some(plain(43)));
    }

    #[test]
    fn brazilian_slash_and_question_mark_need_no_altgr() {
        let layout = compiled(&[
            (16, "q, Q, slash, slash"),
            (17, "w, W, question, question"),
            (89, "slash, question, degree, questiondown"),
        ]);
        assert_eq!(layout.stroke('/'), Some(plain(89)));
        assert_eq!(layout.stroke('?'), Some(Stroke { code: 89, shift: true, altgr: false }));
        // Without a cheaper key, AltGr still selects a character.
        assert_eq!(layout.stroke('°'), Some(Stroke { code: 89, shift: false, altgr: true }));
    }

    #[test]
    fn a_main_key_wins_over_an_extra_key_at_equal_cost() {
        let layout = compiled(&[(53, "minus, underscore"), (89, "minus, underscore")]);
        assert_eq!(layout.stroke('-'), Some(plain(53)));
        assert_eq!(layout.stroke('_'), Some(Stroke { code: 53, shift: true, altgr: false }));
    }

    #[test]
    fn a_shortcut_letter_comes_from_the_first_layout_that_has_it() {
        let ru = || ("ru", vec![('я', plain(44)), ('н', plain(21))]);
        let us = || ("us", vec![('z', plain(44)), ('y', plain(21))]);
        let de = || ("de", vec![('y', plain(44)), ('z', plain(21))]);
        assert_eq!(desktop(vec![us(), ru()], 1).shortcut_key('z'), Some(44));
        assert_eq!(desktop(vec![ru(), de(), us()], 0).shortcut_key('z'), Some(21));
        // The active layout wins when it has the letter.
        assert_eq!(desktop(vec![us(), de()], 1).shortcut_key('z'), Some(21));
        assert_eq!(desktop(vec![ru()], 0).shortcut_key('z'), None);
    }

    #[test]
    fn a_shortcut_key_with_its_own_ascii_character_is_not_used() {
        // Hebrew has an apostrophe on the W key: the app could see ctrl+' instead of ctrl+w.
        let layout =
            desktop(vec![("us", vec![('w', plain(17))]), ("il", vec![('\'', plain(17))])], 1);
        assert_eq!(layout.shortcut_key('w'), None);
    }
}
