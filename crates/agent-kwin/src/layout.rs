//! What each key types on the desktop: the active layout of the XKB keymap KWin reads key events
//! with.

use std::ffi::{CStr, CString};
use std::sync::{Arc, LazyLock};

use regex::Regex;
use xkbcommon_dl::{
    XkbCommon, keysyms, xkb_context, xkb_context_flags, xkb_key_direction, xkb_keymap,
    xkb_keymap_compile_flags, xkb_keymap_format, xkb_state, xkb_state_component, xkbcommon_option,
};

use crate::deps;
use crate::error::{Error, Result};
use crate::keymap::{
    ALT_KEYCODE, ALTGR_KEYCODE, CTRL_KEYCODE, SHIFT_KEYCODE, SUPER_KEYCODE, us_stroke,
};

/// XKB keycodes are evdev keycodes plus 8.
const XKB_OFFSET: u32 = 8;

/// The keys that type characters: the four rows, the extra key next to the left shift of ISO
/// keyboards, and those of Japanese and Brazilian keyboards, Ro next to the right shift and Yen
/// next to backspace. The keypad is left out, since Num Lock changes what it types.
fn typing_keycodes() -> impl Iterator<Item = u32> {
    (2..=13).chain(16..=27).chain(30..=41).chain(43..=53).chain([86, 89, 124])
}

/// What the key of a modifier must do.
struct Modifier {
    /// The key a keyboard without special options has it on, which also identifies the modifier.
    code: u32,
    keysyms: &'static [u32],
    /// The XKB modifier it must set; any for AltGr, whose modifier has no fixed name.
    name: Option<&'static CStr>,
}

static MODIFIERS: [Modifier; 5] = [
    Modifier {
        code: SHIFT_KEYCODE,
        keysyms: &[keysyms::Shift_L, keysyms::Shift_R],
        name: Some(c"Shift"),
    },
    Modifier {
        code: CTRL_KEYCODE,
        keysyms: &[keysyms::Control_L, keysyms::Control_R],
        name: Some(c"Control"),
    },
    Modifier { code: ALT_KEYCODE, keysyms: &[keysyms::Alt_L, keysyms::Alt_R], name: Some(c"Mod1") },
    Modifier {
        code: SUPER_KEYCODE,
        // `altwin:meta_win` and `altwin:hyper_win` rename the key; KWin goes by Mod4.
        keysyms: &[
            keysyms::Super_L,
            keysyms::Super_R,
            keysyms::Meta_L,
            keysyms::Meta_R,
            keysyms::Hyper_L,
            keysyms::Hyper_R,
        ],
        name: Some(c"Mod4"),
    },
    Modifier { code: ALTGR_KEYCODE, keysyms: &[keysyms::ISO_Level3_Shift], name: None },
];

/// The modifiers whose usual key does something else, each with the key it is on, if any.
type Moved = Vec<(u32, Option<u32>)>;

/// The key to press for `code`, which is a modifier's usual key or any other key.
fn key_in(moved: &Moved, code: u32) -> Option<u32> {
    moved.iter().find(|(usual, _)| *usual == code).map_or(Some(code), |(_, key)| *key)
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
    moved: Moved,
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
        let group = |(name, strokes): (&str, _)| Group {
            name: name.to_owned(),
            strokes,
            moved: Moved::new(),
        };
        Self { groups: groups.into_iter().map(group).collect() }
    }

    /// This keymap with modifiers on other keys than usual, or on none.
    #[cfg(test)]
    pub(crate) fn with_moved(mut self, moved: &[(u32, Option<u32>)]) -> Self {
        for group in &mut self.groups {
            group.moved = moved.to_vec();
        }
        self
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

    /// The key to press for `code`: where the keymap has it if `code` is a modifier, else `code`.
    /// `None` when no key sets the modifier.
    pub fn key(&self, code: u32) -> Option<u32> {
        match self {
            Self::Us => Some(code),
            Self::Desktop { keymap, group } => key_in(&keymap.groups[*group].moved, code),
        }
    }

    /// The modifier keys to press for `stroke`.
    pub fn modifier_keys(&self, stroke: Stroke) -> Vec<u32> {
        // A stroke exists only where the layout has its modifiers.
        stroke.modifiers().iter().filter_map(|code| self.key(*code)).collect()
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
            .map(|group| {
                let moved = self.moved(group);
                Group { name: group_name(text, group), strokes: self.strokes(group, &moved), moved }
            })
            .collect()
    }

    /// The modifiers that keyboard options such as `ctrl:swapcaps` took off their usual key.
    fn moved(&self, group: u32) -> Moved {
        // SAFETY: the keymap is live.
        let (first, last) = unsafe {
            (
                (self.xkb.xkb_keymap_min_keycode)(self.raw),
                (self.xkb.xkb_keymap_max_keycode)(self.raw),
            )
        };
        let codes = first.saturating_sub(XKB_OFFSET)..=last.saturating_sub(XKB_OFFSET);
        MODIFIERS
            .iter()
            .filter(|modifier| !self.sets(group, modifier.code, modifier))
            .map(|modifier| {
                (modifier.code, codes.clone().find(|code| self.sets(group, *code, modifier)))
            })
            // Without an AltGr key, `level` finds out what its usual key does.
            .filter(|(code, key)| *code != ALTGR_KEYCODE || key.is_some())
            .collect()
    }

    /// Whether the key is one of `modifier` and sets it only while it is down.
    fn sets(&self, group: u32, code: u32, modifier: &Modifier) -> bool {
        let Some(state) = self.state(group) else { return false };
        if !modifier.keysyms.contains(&state.keysym(code)) {
            return false;
        }
        let wanted = modifier.name.map_or(u32::MAX, |name| {
            // SAFETY: the keymap is live and the name is a NUL-terminated string.
            let index = unsafe { (self.xkb.xkb_keymap_mod_get_index)(self.raw, name.as_ptr()) };
            1_u32.checked_shl(index).unwrap_or(0)
        });
        state.key(code, xkb_key_direction::XKB_KEY_DOWN);
        let set = state.modifiers() & wanted != 0 && state.group() == group;
        state.key(code, xkb_key_direction::XKB_KEY_UP);
        set && state.modifiers() == 0 && state.group() == group
    }

    fn strokes(&self, group: u32, moved: &Moved) -> Vec<(char, Stroke)> {
        [(false, false), (true, false), (false, true), (true, true)]
            .into_iter()
            .filter_map(|(shift, altgr)| self.level(group, moved, shift, altgr))
            .flatten()
            .collect()
    }

    /// A state in which no key is down and `group` is active.
    fn state(&self, group: u32) -> Option<XkbState> {
        // SAFETY: the keymap is live; a null result is checked.
        let raw = unsafe { (self.xkb.xkb_state_new)(self.raw) };
        if raw.is_null() {
            return None;
        }
        let state = XkbState { xkb: self.xkb, raw };
        state.lock_group(group);
        Some(state)
    }

    /// What every key types with these modifiers pressed.
    ///
    /// `None` when the keymap lacks a modifier key, or the key does something else, such as
    /// switching the layout or locking a modifier.
    fn level(
        &self,
        group: u32,
        moved: &Moved,
        shift: bool,
        altgr: bool,
    ) -> Option<Vec<(char, Stroke)>> {
        let state = self.state(group)?;
        let modifiers = Stroke { code: 0, shift, altgr }.modifiers().iter();
        let modifiers: Vec<u32> =
            modifiers.map(|code| key_in(moved, *code)).collect::<Option<_>>()?;
        for modifier in &modifiers {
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

    fn keysym(&self, code: u32) -> u32 {
        unsafe { (self.xkb.xkb_state_key_get_one_sym)(self.raw, code + XKB_OFFSET) }
    }

    /// The printable character a key types; a dead key types none.
    fn character(&self, code: u32) -> Option<char> {
        let typed = unsafe { (self.xkb.xkb_keysym_to_utf32)(self.keysym(code)) };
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
        compiled_with(&[(42, "Shift_L"), (100, "ISO_Level3_Shift")], keys)
    }

    /// Like [`compiled`], with these keysyms on the modifier keys.
    fn compiled_with(modifiers: &[(u32, &str)], keys: &[(u32, &str)]) -> Layout {
        let codes: String = modifiers
            .iter()
            .chain(keys)
            .map(|(code, _)| format!("<K{code}> = {};\n", code + XKB_OFFSET))
            .collect();
        let real = |keysym| match keysym {
            "Shift_L" | "Shift_R" => "Shift",
            "Control_L" => "Control",
            "Caps_Lock" => "Lock",
            "Alt_L" => "Mod1",
            "Super_L" | "Hyper_L" => "Mod4",
            _ => "Mod5",
        };
        let modifiers = modifiers.iter().map(|(code, keysym)| {
            format!(
                "key <K{code}> {{ type = \"MODIFIER\", [{keysym}] }};\n\
                 modifier_map {} {{ <K{code}> }};\n",
                real(keysym)
            )
        });
        let symbols: String = keys
            .iter()
            .map(|(code, levels)| format!("key <K{code}> {{ type = \"KEY\", [{levels}] }};\n"))
            .chain(modifiers)
            .collect();
        let text = format!(
            r#"xkb_keymap {{
            xkb_keycodes {{ minimum = 8; maximum = 255; {codes} }};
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
                interpret Shift_R {{ action = LockMods(modifiers=Shift); }};
                interpret Control_L {{ action = SetMods(modifiers=Control); }};
                interpret Caps_Lock {{ action = LockMods(modifiers=Lock); }};
                interpret Alt_L {{ action = SetMods(modifiers=Mod1); }};
                interpret Super_L {{ action = SetMods(modifiers=Mod4); }};
                interpret Hyper_L {{ action = SetMods(modifiers=Mod4); }};
                interpret ISO_Level3_Shift {{
                    virtualModifier = LevelThree;
                    action = SetMods(modifiers=LevelThree);
                }};
            }};
            xkb_symbols {{
                name[Group1] = "Test";
                {symbols}
            }};
            }};"#
        );
        Layout::Desktop { keymap: Arc::new(Keymap::parse(text.as_bytes()).unwrap()), group: 0 }
    }

    fn modifier_keys(layout: &Layout) -> [Option<u32>; 5] {
        [SHIFT_KEYCODE, CTRL_KEYCODE, ALT_KEYCODE, SUPER_KEYCODE, ALTGR_KEYCODE]
            .map(|code| layout.key(code))
    }

    #[test]
    fn modifiers_stay_on_their_usual_keys() {
        // A second key for each modifier has a lower keycode.
        let layout = compiled_with(
            &[
                (3, "Control_L"),
                (4, "Shift_L"),
                (5, "ISO_Level3_Shift"),
                (29, "Control_L"),
                (42, "Shift_L"),
                (56, "Alt_L"),
                (100, "ISO_Level3_Shift"),
                (125, "Super_L"),
            ],
            &[],
        );
        assert_eq!(modifier_keys(&layout), [Some(42), Some(29), Some(56), Some(125), Some(100)]);
        assert_eq!(layout.key(30), Some(30));
    }

    #[test]
    fn modifiers_are_found_where_keyboard_options_put_them() {
        // ctrl:swapcaps, altwin:swap_alt_win, and shift and AltGr on other keys. The first key with
        // a shift keysym locks the modifier, so it is no shift key.
        let layout = compiled_with(
            &[
                (29, "Caps_Lock"),
                (42, "Shift_R"),
                (54, "Shift_L"),
                (56, "Super_L"),
                (58, "Control_L"),
                (125, "Alt_L"),
                (127, "ISO_Level3_Shift"),
            ],
            &[(30, "a, A, at, Greek_OMEGA")],
        );
        assert_eq!(modifier_keys(&layout), [Some(54), Some(58), Some(125), Some(56), Some(127)]);
        // Characters are looked up with those keys.
        let stroke = layout.stroke('A').unwrap();
        assert_eq!(stroke, Stroke { code: 30, shift: true, altgr: false });
        assert_eq!(layout.modifier_keys(stroke), [54]);
        assert_eq!(layout.modifier_keys(layout.stroke('@').unwrap()), [127]);
        assert_eq!(layout.modifier_keys(layout.stroke('Ω').unwrap()), [54, 127]);
    }

    #[test]
    fn a_modifier_without_a_key_has_none() {
        let layout = compiled_with(&[(42, "Shift_L"), (125, "Control_L")], &[]);
        assert_eq!(modifier_keys(&layout), [Some(42), Some(125), None, None, Some(100)]);
        // altwin:hyper_win
        let layout = compiled_with(&[(125, "Hyper_L")], &[]);
        assert_eq!(layout.key(SUPER_KEYCODE), Some(125));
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
