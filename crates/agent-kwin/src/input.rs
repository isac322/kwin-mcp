//! Mouse, keyboard and touch gestures over the EIS client, and the state of held controls.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Condvar, Mutex, PoisonError};
use std::thread::sleep;
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use crate::clipboard::{self, MAX_COPY_BYTES, PasteEvent, PasteHelper, READY_BUDGET};
use crate::eis::{EisClient, InputClient, Role};
use crate::error::{Error, Result};
use crate::keymap::{
    ALT_KEYCODE, CTRL_KEYCODE, Chord, Press, SHIFT_KEYCODE, SUPER_KEYCODE, key_on,
    text_needs_layout, text_strokes, us_stroke,
};
use crate::layout::Layout;
use crate::lockfile::{ExclusiveLock, POLL_INTERVAL};
use crate::models::{HeldInput, MouseButtonName, RouteKind, TypeRoute};
use crate::process::check_sleep;
use crate::progress;
use crate::screenshot::x11_physical_point;
use crate::session::SessionEnv;
use crate::x11;

/// `InputBackend::revalidate` reports this once the EIS connection is gone. Nothing can be
/// released any more, and KWin 6.3.6 and 6.7.5 keep an emulated button down.
pub const EIS_DISCONNECTED_WARNING: &str =
    "EIS disconnected: held input is no longer tracked; KWin may keep it pressed";

/// Longest uninterrupted sleep while holding a button or touch point, so a long press can report
/// progress.
const HOLD_SLICE: Duration = Duration::from_millis(500);
const TYPE_REPORT_INTERVAL: Duration = Duration::from_millis(500);

/// Gives KWin time to dispatch each button transition while keeping consecutive presses inside
/// GTK's multi-click recognition window.
const CLICK_PRESS: Duration = Duration::from_millis(25);
const MULTI_CLICK_GAP: Duration = Duration::from_millis(60);
/// Gap between key events, and between the steps of a drag or a scroll.
const STEP: Duration = Duration::from_millis(10);
/// Time for a move or press to settle before the next button event.
const SETTLE: Duration = Duration::from_millis(20);

/// How long to wait for KWin's modifiers to be the expected ones, and how often to look.
const MODIFIERS_TIMEOUT: Duration = Duration::from_millis(250);
const MODIFIERS_POLL: Duration = Duration::from_millis(1);
const SCROLL_STEP_PIXELS: f64 = 15.0;
/// EIS expresses discrete scrolling in 120ths of a wheel detent.
const SCROLL_DISCRETE_UNIT: i64 = 120;
/// The most units of either kind that one event can carry. KWin passes both on as 15 px each, in
/// a signed 24.8 fixed-point number, and beyond its range the scroll changes its direction.
const MAX_SCROLL_UNITS: u64 = 559_240;
const FINGER_SPACING_PIXELS: f64 = 20.0;

/// Parent waits are the helper's own worst-case budgets plus a margin for process startup and
/// pipe latency, so a slow but successful step is never misreported. Ready also covers writing
/// the COPY request. The transfer bound is how long the focused app gets to request the text.
const CLIPBOARD_READY_TIMEOUT: Duration = READY_BUDGET.saturating_add(Duration::from_secs(2));
const CLIPBOARD_ARM_TIMEOUT: Duration = Duration::from_secs(2);
const CLIPBOARD_RESTORE_GRACE: Duration = Duration::from_millis(200);
const CLIPBOARD_TRANSFER_TIMEOUT: Duration = Duration::from_secs(4);
/// How long a paste waits for those of other clients. The slowest one takes 21 s by the bounds
/// above and that of the restore. Waiting and then pasting that slowly still ends within 60 s,
/// after which common MCP clients give up a call.
const CLIPBOARD_TURN_TIMEOUT: Duration = Duration::from_secs(30);

/// Set once the process is exiting: every long wait inside a gesture then stops at once, and the
/// gesture's own cleanup releases what it pressed, so the exit path can stop the session.
static ABORT: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());
/// Wakes the async waits when `ABORT` is set.
static ABORTED: Notify = Notify::const_new();

/// Make every current and later gesture wait end at once (process exit only).
pub fn abort_waits() {
    *ABORT.0.lock().unwrap_or_else(PoisonError::into_inner) = true;
    ABORT.1.notify_all();
    ABORTED.notify_waiters();
}

/// Completes once [`abort_waits`] was called.
pub async fn aborted() {
    // Created before the check, so that a call in between is not missed.
    let notified = ABORTED.notified();
    if *ABORT.0.lock().unwrap_or_else(PoisonError::into_inner) {
        return;
    }
    notified.await;
}

/// Sleep inside a gesture; fails once the process is exiting.
fn wait(duration: Duration) -> Result<()> {
    check_sleep(duration)?;
    let aborted = ABORT.0.lock().unwrap_or_else(PoisonError::into_inner);
    let (aborted, _) = ABORT
        .1
        .wait_timeout_while(aborted, duration, |aborted| !*aborted)
        .unwrap_or_else(PoisonError::into_inner);
    if *aborted {
        return Err(Error::Aborted(
            "agent-kwin is shutting down; the gesture stopped and released its input".to_owned(),
        ));
    }
    Ok(())
}

/// Wait in slices, reporting progress.
fn hold(duration: Duration, message: &str) -> Result<()> {
    let start = Instant::now();
    loop {
        let remaining = duration.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Ok(());
        }
        wait(remaining.min(HOLD_SLICE))?;
        progress::report(
            start.elapsed().min(duration).as_secs_f64(),
            Some(duration.as_secs_f64()),
            Some(message),
        );
    }
}

/// Report step-loop progress about every 10% of `total` steps and at the end.
fn report_step(done: i64, total: i64, message: &str) {
    if done == total || done % (total / 10).max(1) == 0 {
        progress::report(done as f64, Some(total as f64), Some(message));
    }
}

/// Negative durations count as zero.
fn millis(ms: i64) -> Duration {
    Duration::from_millis(u64::try_from(ms).unwrap_or(0))
}

fn button_code(button: MouseButtonName) -> u32 {
    match button {
        MouseButtonName::Left => 0x110,
        MouseButtonName::Right => 0x111,
        MouseButtonName::Middle => 0x112,
    }
}

fn button_names(buttons: &[MouseButtonName]) -> String {
    buttons.iter().map(|button| button.as_str()).collect::<Vec<_>>().join(", ")
}

/// The names of `keys`, some or all of the `held` ones. A symbol may hold several keys, all under
/// its name.
fn key_names(keys: &[Press], held: &[Press]) -> Vec<String> {
    let mut names = Vec::new();
    for key in keys {
        add_missing(&mut names, &[key.name(held)]);
    }
    names
}

fn keys_of(presses: &[Press]) -> Vec<u32> {
    presses.iter().map(|press| press.key).collect()
}

fn is_are(count: usize) -> &'static str {
    if count == 1 { "is" } else { "are" }
}

fn add_missing<T: Clone + PartialEq>(set: &mut Vec<T>, items: &[T]) {
    for item in items {
        if !set.contains(item) {
            set.push(item.clone());
        }
    }
}

/// Mirror an absolute move to the X display whose root window the X11 screenshot mode captures.
///
/// EIS takes global logical coordinates while the X display holds each KWin output at its
/// physical size. An unmappable point fails rather than moving the X cursor to a wrong pixel.
fn mirror_x11_pointer(dbus_address: &str, x: i64, y: i64) -> Result<()> {
    if std::env::var_os("AGENT_KWIN_X11_SCREENSHOT").is_none_or(|value| value != "1") {
        return Ok(());
    }
    let Some(display) = std::env::var("DISPLAY").ok().filter(|display| !display.is_empty()) else {
        return Ok(());
    };
    let (x, y) = x11_physical_point(dbus_address, &display, x, y)?;
    x11::warp_pointer(&display, x, y)
}

// GUI toolkits paste on Ctrl+V and ignore it otherwise, but a terminal that does not bind the
// sent chord forwards it to the pty as ^V (VLNEXT, or a line editor's quoted-insert), which
// alters the next keystroke long after the call has reported failure. No follow-up key can cancel
// that state without itself being inserted literally, so the chord must be right before anything
// is pressed. Terminals listed here paste the clipboard on Ctrl+Shift+V by default. Terminal-like
// classes that are not listed get no chord at all: xterm and urxvt have no default clipboard
// paste chord, and Shift+Insert pastes the primary selection in VTE, xterm and foot, which the
// helper does not own. Classes are compared lowercased.
const CTRL_SHIFT_V_TERMINALS: [&str; 15] = [
    "alacritty",
    "com.gexperts.tilix",
    "com.mitchellh.ghostty",
    "foot",
    "footclient",
    "gnome-terminal-server",
    "kitty",
    "org.gnome.console",
    "org.gnome.terminal",
    "org.kde.konsole",
    "org.kde.yakuake",
    "org.wezfurlong.wezterm",
    "st-256color",
    "terminator",
    "xfce4-terminal",
];
const PASTE_CHORD: &str = "ctrl+v";
const LETTERLESS_PASTE_CHORD: &str = "shift+insert";
const UNPASTEABLE_TERMINAL_MARKERS: [&str; 2] = ["term", "rxvt"];

/// The clipboard paste chord for the focused window, or `None` to skip pasting.
///
/// `resource_class` is KWin's resource class of the active window: empty when none is active,
/// `None` when it could not be determined. An unknown target may be a terminal, so it gets no
/// chord: a reported failure is recoverable, a stray ^V in someone's shell line is not.
pub fn paste_chord(resource_class: Option<&str>) -> Option<&'static str> {
    let class = resource_class?.to_lowercase();
    if CTRL_SHIFT_V_TERMINALS.contains(&class.as_str()) {
        return Some("ctrl+shift+v");
    }
    if UNPASTEABLE_TERMINAL_MARKERS.iter().any(|marker| class.contains(marker)) {
        return None;
    }
    Some(PASTE_CHORD)
}

/// The keys that make a letter part of a shortcut: ctrl, alt and super.
const SHORTCUT_MODIFIERS: [u32; 3] = [CTRL_KEYCODE, ALT_KEYCODE, SUPER_KEYCODE];

/// Input injection for one KWin session. Tracks the buttons and keys the raw hold calls leave
/// pressed.
pub struct InputBackend {
    dbus_address: String,
    client: Box<dyn InputClient>,
    /// Buttons pressed by `mouse_button_down` and not yet released, in press order. While any is
    /// held, pointer motion is part of a drag path the client records.
    held_buttons: Vec<MouseButtonName>,
    /// Keys pressed by `keyboard_key_down` and not yet released, in press order.
    held_keys: Vec<Press>,
    disconnect_reported: bool,
    /// The modifiers KWin counts as held while no gesture runs.
    idle_modifiers: u32,
    /// Whether KWin did not answer in time during this gesture; it is not waited for again.
    kwin_hangs: bool,
}

impl InputBackend {
    /// `us_layout` says that the session's keyboard layout is pinned to US.
    pub fn new(dbus_address: &str, us_layout: bool) -> Result<Self> {
        Ok(Self::over(dbus_address, Box::new(EisClient::new(dbus_address, us_layout)?)))
    }

    fn over(dbus_address: &str, client: Box<dyn InputClient>) -> Self {
        Self {
            dbus_address: dbus_address.to_owned(),
            client,
            held_buttons: Vec::new(),
            held_keys: Vec::new(),
            disconnect_reported: false,
            idle_modifiers: 0,
            kwin_hangs: false,
        }
    }

    /// The buttons and keys held pressed, each in press order.
    pub fn held(&self) -> HeldInput {
        HeldInput {
            buttons: self.held_buttons.iter().map(|button| button.as_str().to_owned()).collect(),
            keys: key_names(&self.held_keys, &self.held_keys),
        }
    }

    fn forget_held(&mut self) {
        self.held_buttons.clear();
        self.held_keys.clear();
    }

    /// Apply EIS events KWin already sent to the held state, and return one warning per event.
    ///
    /// A closed connection clears the held state. When KWin replaces the pointer or keyboard
    /// device, the app never receives a release for that device's pressed controls (checked on
    /// KWin 6.3.6 and 6.7.5): a held button stays pressed, and a held key stays down in the app
    /// although KWin resets its modifier state. They stay held here too, until released
    /// explicitly, by `session_stop` or at exit. This never presses or releases anything.
    pub fn revalidate(&mut self) -> Vec<String> {
        self.client.poll();
        if self.client.disconnected() {
            self.forget_held();
            if self.disconnect_reported {
                return Vec::new();
            }
            self.disconnect_reported = true;
            return vec![EIS_DISCONNECTED_WARNING.to_owned()];
        }
        let lost = self.client.take_lost_roles();
        let mut warnings = Vec::new();
        if lost.contains(&Role::Pointer) && !self.held_buttons.is_empty() {
            let names = button_names(&self.held_buttons);
            let verb = if self.held_buttons.len() == 1 { "stays" } else { "stay" };
            warnings
                .push(format!("KWin replaced the EIS pointer device: held {names} {verb} pressed"));
        }
        if lost.contains(&Role::Keyboard) && !self.held_keys.is_empty() {
            let names = key_names(&self.held_keys, &self.held_keys).join(", ");
            let (verb, them) = if key_names(&self.held_keys, &self.held_keys).len() == 1 {
                ("stays", "it as a modifier")
            } else {
                ("stay", "them as modifiers")
            };
            warnings.push(format!(
                "KWin replaced the EIS keyboard device: held {names} {verb} pressed until \
                 released, but new keys no longer see {them}"
            ));
        }
        warnings
    }

    /// Refuse a gesture that would press or release a held control, before any event is sent.
    pub fn check_not_held(
        &self,
        tool: &str,
        buttons: &[MouseButtonName],
        keys: &[u32],
    ) -> Result<()> {
        let mut held_buttons = self.held_buttons.clone();
        held_buttons.retain(|button| buttons.contains(button));
        let mut held_keys = self.held_keys.clone();
        held_keys.retain(|key| keys.contains(&key.key));
        if held_buttons.is_empty() && held_keys.is_empty() {
            return Ok(());
        }
        let mut clauses = Vec::new();
        let mut remedies = Vec::new();
        if !held_buttons.is_empty() {
            let names = button_names(&held_buttons);
            clauses.push(format!("{names} {} held by pointer_hold", is_are(held_buttons.len())));
            remedies.extend(held_buttons.iter().map(|button| {
                let name = button.as_str();
                format!("pointer_hold(phase='release', button='{name}', target={{x, y}})")
            }));
        }
        if !held_keys.is_empty() {
            let names = key_names(&held_keys, &self.held_keys);
            let verb = is_are(names.len());
            clauses.push(format!("{} {verb} held by keyboard_hold", names.join(", ")));
            let chord = names.join("+");
            remedies.push(format!("keyboard_hold(phase='release', keys='{chord}')"));
        }
        Err(Error::runtime(format!(
            "{tool} refused: {}; release it first.\nRelease with {}, then retry.",
            clauses.join(" and "),
            remedies.join("; "),
        )))
    }

    /// Refuse `pointer_move` while a button is held: the hover would become a drag.
    pub fn check_move_allowed(&self) -> Result<()> {
        if self.held_buttons.is_empty() {
            return Ok(());
        }
        Err(Error::runtime(format!(
            "pointer_move refused: {} {} held by pointer_hold.\nTo continue: use \
             pointer_hold(phase='move', button, target) to move a held button.",
            button_names(&self.held_buttons),
            is_are(self.held_buttons.len()),
        )))
    }

    /// Warning for a gesture that moves the pointer while a button other than `button` is held.
    pub fn moved_while_held(&self, button: Option<MouseButtonName>) -> Option<String> {
        let mut others = self.held_buttons.clone();
        others.retain(|held| Some(*held) != button);
        let verb = match others.len() {
            0 => return None,
            1 => "was",
            _ => "were",
        };
        Some(format!("moved while {} {verb} held", button_names(&others)))
    }

    /// Release every held key, then every held button, each in reverse press order.
    ///
    /// Buttons are released where the pointer is. A release EIS refuses is skipped, and the
    /// result names everything that was attempted. Waits for KWin to acknowledge the releases, so
    /// a teardown right after cannot drop the last one.
    pub fn release_all(&mut self) -> HeldInput {
        let released = self.held();
        for key in std::mem::take(&mut self.held_keys).into_iter().rev() {
            let _ = self.client.keyboard_key(key.key, false);
            sleep(STEP);
        }
        for button in std::mem::take(&mut self.held_buttons).into_iter().rev() {
            let _ = self.client.pointer_button(button_code(button), false);
            sleep(STEP);
        }
        self.forget_held();
        if !released.is_empty() {
            self.client.sync();
        }
        released
    }

    /// Close the EIS connection.
    pub fn close(&mut self) {
        self.client.close();
    }

    /// Run `gesture` with `modifiers` pressed; everything pressed is released in reverse order
    /// even when a later event fails.
    fn with_modifiers(
        &mut self,
        modifiers: &[u32],
        gesture: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<()> {
        let mut pressed = 0;
        let mut outcome = Ok(());
        self.kwin_hangs = false;
        let mut expected = self.idle_modifiers();
        for &modifier in modifiers {
            outcome = self.change_modifier(modifier, true, &mut expected);
            if outcome.is_err() {
                break;
            }
            pressed += 1;
            sleep(STEP);
        }
        if outcome.is_ok() {
            if pressed > 0 {
                self.await_modifiers(expected);
            }
            outcome = gesture(self);
        }
        for &modifier in modifiers[..pressed].iter().rev() {
            sleep(STEP);
            self.change_modifier(modifier, false, &mut expected)?;
        }
        outcome
    }

    /// KWin's modifiers between two gestures, once the states of the last one are over. `None`
    /// while a key is held, which may be a modifier.
    fn idle_modifiers(&mut self) -> Option<u32> {
        if !self.held_keys.is_empty() {
            return None;
        }
        self.client.poll();
        if self.client.modifiers().is_some_and(|now| now != self.idle_modifiers) {
            self.await_modifiers(Some(0));
            // What stays is held by the user of a live desktop; do not wait for it again.
            self.idle_modifiers = self.client.modifiers().unwrap_or_default();
        }
        Some(self.idle_modifiers)
    }

    /// Press or release a modifier once KWin's modifiers are the `expected` ones, which this
    /// updates.
    fn change_modifier(
        &mut self,
        key: u32,
        pressed: bool,
        expected: &mut Option<u32>,
    ) -> Result<()> {
        self.await_modifiers(*expected);
        self.client.keyboard_key(key, pressed)?;
        self.kwin_hangs = self.kwin_hangs || !self.client.sync();
        *expected = self.client.modifiers();
        Ok(())
    }

    /// Wait, bounded, until KWin counts the `expected` modifiers as held.
    ///
    /// An input method such as plasma-keyboard sends every modifier state back to KWin, which
    /// takes it for the current one. When that is late, KWin goes through the old states once more.
    /// A modifier pressed or released meanwhile is combined with an old state for good: a chord
    /// loses a modifier, or KWin keeps one that no key holds.
    fn await_modifiers(&mut self, expected: Option<u32>) {
        let Some(expected) = expected else { return };
        let start = Instant::now();
        while !self.kwin_hangs {
            self.kwin_hangs = !self.client.sync();
            if self.client.modifiers().is_none_or(|now| now == expected)
                || start.elapsed() >= MODIFIERS_TIMEOUT
            {
                return;
            }
            sleep(MODIFIERS_POLL);
        }
    }

    /// The layout to look up modifier keys with. A client that cannot read the desktop's keymap
    /// (without libxkbcommon) presses them where a keyboard without special options has them.
    fn modifier_layout(&mut self) -> Layout {
        self.client.layout().unwrap_or_default()
    }

    /// The keys to press for `modifiers`, the codes of a pointer gesture's modifiers.
    pub fn modifier_keys(&mut self, modifiers: &[u32]) -> Result<Vec<u32>> {
        if modifiers.is_empty() {
            return Ok(Vec::new());
        }
        let layout = self.modifier_layout();
        modifiers.iter().map(|code| key_on(&layout, *code)).collect()
    }

    // -- Pointer ----------------------------------------------------------

    /// Move the pointer to absolute coordinates.
    ///
    /// KWin 6.3.6 drops an absolute motion that does not change the cursor position, and sends no
    /// motion when a surface is mapped or moved under a stationary cursor. A client whose window
    /// appeared beneath a parked cursor therefore keeps a stale surface-local position, and a
    /// button sent after a same-position move lands at that stale spot (issue #66).
    ///
    /// With no button held, the move first visits an adjacent pixel, so the final move is a
    /// position change. Output clamping, edge barriers or pointer confinement can still pin the
    /// adjacent point back onto the target. While a button is held the move goes straight there:
    /// a detour would become part of the drag path the client sees.
    pub fn mouse_move(&mut self, x: i64, y: i64) -> Result<()> {
        if self.held_buttons.is_empty() {
            let approach_x = if x > 0 { x - 1 } else { x + 1 };
            self.client.pointer_move_absolute(approach_x as f64, y as f64)?;
        }
        self.client.pointer_move_absolute(x as f64, y as f64)?;
        mirror_x11_pointer(&self.dbus_address, x, y)
    }

    /// Click `click_count` times; `hold_ms` prolongs the last press.
    pub fn mouse_click(
        &mut self,
        x: i64,
        y: i64,
        button: MouseButtonName,
        click_count: i64,
        modifiers: &[u32],
        hold_ms: i64,
    ) -> Result<()> {
        let code = button_code(button);
        self.mouse_move(x, y)?;
        sleep(SETTLE);
        self.with_modifiers(modifiers, |this| {
            for click in 0..click_count {
                if click > 0 {
                    sleep(MULTI_CLICK_GAP);
                }
                this.client.pointer_button(code, true)?;
                let held = if hold_ms > 0 && click == click_count - 1 {
                    let message = format!("Holding {} button", button.as_str());
                    hold(millis(hold_ms).max(CLICK_PRESS), &message)
                } else {
                    sleep(CLICK_PRESS);
                    Ok(())
                };
                this.client.pointer_button(code, false)?;
                held?;
            }
            Ok(())
        })
    }

    /// Scroll by `delta` (positive = down/right), split into `steps` increments. `discrete`
    /// counts wheel detents instead of smooth steps.
    pub fn mouse_scroll(
        &mut self,
        x: i64,
        y: i64,
        delta: i64,
        horizontal: bool,
        discrete: bool,
        steps: i64,
    ) -> Result<()> {
        let increments = steps.max(1).unsigned_abs();
        let magnitude = delta.unsigned_abs();
        if magnitude.div_ceil(increments) > MAX_SCROLL_UNITS {
            return Err(Error::invalid(format!(
                "pointer_scroll refused: delta {delta} is too large for KWin.\n\
                 Use at most {MAX_SCROLL_UNITS} per step: lower delta or raise steps."
            )));
        }
        self.mouse_move(x, y)?;
        if delta == 0 {
            return Ok(());
        }
        sleep(SETTLE);
        if discrete {
            // Split whole detents across the increments. The split works on the magnitude: floor
            // division on a negative delta would hand out more clicks than were asked for.
            for index in 0..increments {
                let extra = u64::from(index < magnitude % increments);
                let clicks = magnitude / increments + extra;
                if clicks == 0 {
                    continue;
                }
                let ticks = (delta.signum() * clicks as i64 * SCROLL_DISCRETE_UNIT) as i32;
                let (dx, dy) = if horizontal { (ticks, 0) } else { (0, ticks) };
                self.client.pointer_scroll_discrete(dx, dy)?;
                wait(STEP)?;
            }
        } else {
            let step = delta as f64 * SCROLL_STEP_PIXELS / increments as f64;
            let (dx, dy) = if horizontal { (step, 0.0) } else { (0.0, step) };
            for _ in 0..increments {
                self.client.pointer_scroll(dx, dy)?;
                if increments > 1 {
                    wait(STEP)?;
                }
            }
        }
        self.client.pointer_scroll_stop()
    }

    /// Drag through `waypoints` (x, y, dwell ms), pausing `dwell_ms` before the release for drop
    /// targets that need a hover.
    #[expect(clippy::too_many_arguments, reason = "mirrors the pointer_drag tool")]
    pub fn mouse_drag(
        &mut self,
        from_x: i64,
        from_y: i64,
        to_x: i64,
        to_y: i64,
        button: MouseButtonName,
        modifiers: &[u32],
        waypoints: &[(i64, i64, i64)],
        dwell_ms: i64,
    ) -> Result<()> {
        let code = button_code(button);
        self.mouse_move(from_x, from_y)?;
        sleep(Duration::from_millis(50));
        self.with_modifiers(modifiers, |this| {
            this.client.pointer_button(code, true)?;
            sleep(SETTLE);
            let outcome = this
                .drag_path((from_x, from_y), waypoints, (to_x, to_y))
                .and_then(|()| hold(millis(dwell_ms), "Dwelling at the drop target"));
            sleep(SETTLE);
            this.client.pointer_button(code, false)?;
            outcome
        })?;
        mirror_x11_pointer(&self.dbus_address, to_x, to_y)
    }

    fn drag_path(
        &mut self,
        from: (i64, i64),
        waypoints: &[(i64, i64, i64)],
        to: (i64, i64),
    ) -> Result<()> {
        let segments = waypoints.len() + 1;
        let stops = waypoints.iter().copied().chain([(to.0, to.1, 0)]);
        let (mut x, mut y) = from;
        for (segment, (to_x, to_y, dwell_ms)) in (1_u32..).zip(stops) {
            let (dx, dy) = ((to_x - x) as f64, (to_y - y) as f64);
            let steps = (((dx * dx + dy * dy).sqrt() / 10.0) as i64).max(10);
            for step in 1..=steps {
                let fraction = step as f64 / steps as f64;
                self.client
                    .pointer_move_absolute(x as f64 + dx * fraction, y as f64 + dy * fraction)?;
                wait(STEP)?;
            }
            if dwell_ms > 0 {
                wait(millis(dwell_ms))?;
            }
            progress::report(
                f64::from(segment),
                Some(segments as f64),
                Some(&format!("Drag segment {segment}/{segments}")),
            );
            (x, y) = (to_x, to_y);
        }
        Ok(())
    }

    /// Move and press a button without releasing it. For a button already held, only the pointer
    /// moves (as a drag segment). Returns whether the button was newly pressed.
    pub fn mouse_button_down(&mut self, x: i64, y: i64, button: MouseButtonName) -> Result<bool> {
        self.mouse_move(x, y)?;
        if self.held_buttons.contains(&button) {
            return Ok(false);
        }
        sleep(SETTLE);
        self.client.pointer_button(button_code(button), true)?;
        self.held_buttons.push(button);
        Ok(true)
    }

    /// Move with `button` held, as one drag segment.
    pub fn mouse_hold_move(&mut self, x: i64, y: i64, button: MouseButtonName) -> Result<()> {
        if !self.held_buttons.contains(&button) {
            let name = button.as_str();
            return Err(Error::runtime(format!(
                "pointer_hold(phase='move') refused: {name} is not held.\nPress it first with \
                 pointer_hold(phase='press', button='{name}', target={{x, y}})."
            )));
        }
        self.mouse_move(x, y)
    }

    /// Move and release a button. Returns whether it was held here.
    ///
    /// The release is always sent, also for a button pressed elsewhere (e.g. one stuck by another
    /// client). The button leaves the held set only once its release was sent, so after a failure
    /// a retry or `release_all` still sends it.
    pub fn mouse_button_up(&mut self, x: i64, y: i64, button: MouseButtonName) -> Result<bool> {
        let was_held = self.held_buttons.contains(&button);
        self.mouse_move(x, y)?;
        sleep(SETTLE);
        self.client.pointer_button(button_code(button), false)?;
        self.held_buttons.retain(|held| *held != button);
        Ok(was_held)
    }

    // -- Keyboard ---------------------------------------------------------

    /// Press and release `key` with `modifiers` around it.
    fn tap_key(&mut self, modifiers: &[u32], key: u32) -> Result<()> {
        self.with_modifiers(modifiers, |this| {
            this.client.keyboard_key(key, true)?;
            sleep(STEP);
            this.client.keyboard_key(key, false)
        })
    }

    /// The held modifiers that would change a press of `keys`.
    ///
    /// A shift the caller holds by name is meant for the next keys (`1` then types `!`), so it
    /// only gets in the way of a symbol this layout has elsewhere. A modifier held as part of a
    /// character is not.
    fn unwanted_modifiers(&self, keys: &[u32], moved_symbol: bool) -> impl Iterator<Item = u32> {
        self.held_keys
            .iter()
            .filter(move |key| key.is_implied() || (moved_symbol && key.code == SHIFT_KEYCODE))
            .map(|key| key.key)
            .filter(|key| !keys.contains(key))
    }

    /// The keys of `chord` on the current layout. Fails when the layout has no reliable key for
    /// it, before anything is sent.
    fn resolve(&mut self, tool: &str, chord: &Chord) -> Result<Vec<Press>> {
        let layout = if chord.needs_layout() {
            self.client.layout()?
        } else if chord.has_modifiers() {
            self.modifier_layout()
        } else {
            Layout::Us
        };
        let in_shortcut = self.held_keys.iter().any(|key| SHORTCUT_MODIFIERS.contains(&key.code));
        let presses = chord.presses(&layout, in_shortcut)?;
        let unwanted: Vec<u32> =
            self.unwanted_modifiers(&keys_of(&presses), chord.is_moved_symbol(&layout)).collect();
        self.check_not_held(tool, &[], &unwanted)?;
        Ok(presses)
    }

    /// The keys of a chord that is pressed and released, none of which may be held.
    fn resolve_tap(&mut self, tool: &str, chord: &str) -> Result<Vec<u32>> {
        let keys = keys_of(&self.resolve(tool, &Chord::parse(chord)?)?);
        self.check_not_held(tool, &[], &keys)?;
        Ok(keys)
    }

    /// Refuse a chord that `tool` cannot press now, before any event is sent.
    pub fn check_chord(&mut self, tool: &str, chord: &str) -> Result<()> {
        self.resolve_tap(tool, chord).map(drop)
    }

    /// Type text key by key. Fails before typing anything when the active keyboard layout cannot
    /// produce a character (`keyboard_type_unicode` can), and stops when the layout changes.
    pub fn keyboard_type(&mut self, text: &str) -> Result<()> {
        const TOOL: &str = "keyboard_type";
        let layout = if text_needs_layout(text) {
            Some(self.client.layout().map_err(|error| match self.client.disconnected() {
                true => error,
                false => Error::runtime(format!("{error}\nRetry with method=\"unicode\".")),
            })?)
        } else {
            None
        };
        let typing_layout = layout.as_ref().unwrap_or(&Layout::Us);
        let strokes = text_strokes(text, typing_layout)?;
        // Collected over the whole text, so that one error names every key to release.
        let mut conflicts = Vec::new();
        for (character, stroke) in text.chars().zip(&strokes) {
            let mut keys = typing_layout.modifier_keys(*stroke);
            keys.push(stroke.code);
            let moved = !character.is_ascii_alphabetic() && us_stroke(character) != Some(*stroke);
            conflicts.extend(self.unwanted_modifiers(&keys, moved));
            conflicts.append(&mut keys);
        }
        self.check_not_held(TOOL, &[], &conflicts)?;

        let total = strokes.len();
        let report = |typed: usize| {
            progress::report(
                typed as f64,
                Some(total as f64),
                Some(&format!("Typed {typed}/{total} characters")),
            );
        };
        let mut last_report = Instant::now();
        let mut reported = 0;
        for (typed, stroke) in (1..).zip(strokes) {
            if let Some(layout) = &layout {
                let reason = match self.client.layout() {
                    Ok(current) if current == *layout => None,
                    Ok(_) => Some("the keyboard layout changed".to_owned()),
                    Err(error) => Some(error.to_string()),
                };
                if let Some(reason) = reason {
                    return Err(Error::runtime(format!(
                        "keyboard_type stopped after {} of {total} characters: {reason}.\n\
                         Check the text, then type the rest.",
                        typed - 1
                    )));
                }
            }
            self.tap_key(&typing_layout.modifier_keys(stroke), stroke.code)?;
            // No key is down here. An exit that cut in later would disconnect with one pressed,
            // which can crash KWin.
            wait(SETTLE)?;
            if last_report.elapsed() >= TYPE_REPORT_INTERVAL {
                last_report = Instant::now();
                reported = typed;
                report(typed);
            }
        }
        // Always end at the total; a repeated equal value would open a new phase.
        if reported < total {
            report(total);
        }
        Ok(())
    }

    /// Press a key combination such as `ctrl+c` for `tool`.
    pub fn keyboard_key(&mut self, tool: &str, chord: &str) -> Result<()> {
        match self.resolve_tap(tool, chord)?.split_last() {
            Some((key, modifiers)) => self.tap_key(modifiers, *key)?,
            None => return Ok(()),
        }
        // The next call may press a modifier again. Without a pause, a late state of this chord can
        // still reach KWin after `await_modifiers` has looked.
        sleep(SETTLE);
        Ok(())
    }

    /// Press and hold the keys of a chord that are not held yet, modifiers first. Returns whether
    /// any key was newly pressed.
    pub fn keyboard_key_down(&mut self, chord: &str) -> Result<bool> {
        let chord = Chord::parse(chord)?;
        // Held keys may have been pressed on another layout, so look for the chord there first.
        if chord.is_held(&self.held_keys) {
            return Ok(false);
        }
        let mut changed = false;
        for press in self.resolve("keyboard_hold", &chord)? {
            if self.held_keys.iter().any(|key| key.code == press.code || key.key == press.key) {
                continue;
            }
            self.client.keyboard_key(press.key, true)?;
            self.held_keys.push(press);
            changed = true;
            sleep(STEP);
        }
        Ok(changed)
    }

    /// Release every key of a chord, main key first. Returns whether any was held here.
    ///
    /// Held keys are released with the keycodes they were pressed with, whatever the layout is
    /// now. Like [`Self::mouse_button_up`], the release is also sent for a key that is not held,
    /// and a key leaves the held set only once its release was sent.
    pub fn keyboard_key_up(&mut self, chord: &str) -> Result<bool> {
        let chord = Chord::parse(chord)?;
        let keycodes = match chord.held_release(&self.held_keys) {
            Some(keycodes) => keycodes,
            None => {
                let layout = self.client.layout();
                match layout.and_then(|layout| chord.unheld_release(&layout, &self.held_keys)) {
                    Ok(keycodes) => keycodes,
                    Err(error) => match chord.held_modifiers(&self.held_keys) {
                        modifiers if modifiers.is_empty() => return Err(error),
                        modifiers => modifiers,
                    },
                }
            }
        };
        let was_held = self.held_keys.iter().any(|key| keycodes.contains(&key.code));
        for keycode in keycodes.into_iter().rev() {
            let held = self.held_keys.iter().find(|key| key.code == keycode).map(|key| key.key);
            let key = match held {
                Some(key) => key,
                None => {
                    let key = self.modifier_layout().key(keycode).unwrap_or(keycode);
                    if self.held_keys.iter().any(|held| held.key == key) {
                        continue; // down for another name, which stays held
                    }
                    key
                }
            };
            self.client.keyboard_key(key, false)?;
            self.held_keys.retain(|key| key.code != keycode);
            sleep(STEP);
        }
        Ok(was_held)
    }

    /// Insert arbitrary Unicode text through a virtual keyboard or a temporary clipboard paste.
    ///
    /// The paste chord is only sent after the helper owns the selection and has armed transfer
    /// counting, so a failed or slow copy never pastes stale content. `focused_class` is resolved
    /// only when the paste route is reached; `before_paste` then gets the chord before the
    /// clipboard is touched, and its error propagates.
    ///
    /// Returns `None` without touching the clipboard or pressing any key for a target with no safe
    /// paste chord and for text over the helper's limit; also when any step or the restoration of
    /// the prior selection fails or times out.
    pub fn keyboard_type_unicode(
        &mut self,
        text: &str,
        env: &SessionEnv,
        focused_class: &mut dyn FnMut() -> Option<String>,
        before_paste: &mut dyn FnMut(&mut InputBackend, &str) -> Result<()>,
    ) -> Result<Option<TypeRoute>> {
        // KWin does not offer the virtual-keyboard protocol to every client, so a failure here is
        // expected on Plasma and falls through to the clipboard route. A timeout propagates
        // instead: part of the text may already be typed.
        if clipboard::virtual_keyboard_type(env, text)? {
            return Ok(Some(TypeRoute { kind: RouteKind::Wtype, chord: None }));
        }
        // Before the focus is looked at, which can change during the wait.
        let _turn = clipboard_turn(env)?;
        let Some(chord) = paste_chord(focused_class().as_deref()) else { return Ok(None) };
        let chord = self.reachable_paste_chord(chord)?;
        before_paste(self, chord)?;
        if !self.paste_via_clipboard(text, env, chord)? {
            return Ok(None);
        }
        Ok(Some(TypeRoute { kind: RouteKind::Paste, chord: Some(chord.to_owned()) }))
    }

    /// `chord`, or the paste chord without a letter when no V key can be found for it.
    ///
    /// Terminals paste the primary selection on Shift+Insert, so for them the refusal stands. Held
    /// keys that change the chord are not looked at here: they refuse either chord.
    fn reachable_paste_chord(&mut self, chord: &'static str) -> Result<&'static str> {
        let parsed = Chord::parse(chord)?;
        match self.client.layout().and_then(|layout| parsed.presses(&layout, false)) {
            Ok(_) => Ok(chord),
            Err(_) if chord == PASTE_CHORD && !self.client.disconnected() => {
                Ok(LETTERLESS_PASTE_CHORD)
            }
            Err(error) => Err(error),
        }
    }

    fn paste_via_clipboard(&mut self, text: &str, env: &SessionEnv, chord: &str) -> Result<bool> {
        if text.len() > MAX_COPY_BYTES {
            return Ok(false); // the helper would reject it; touch nothing
        }
        let Ok(mut helper) = PasteHelper::spawn(env) else { return Ok(false) };
        let transferred = self.paste_with(&mut helper, text, chord);
        let restored = helper.release();
        Ok(transferred? && restored)
    }

    fn paste_with(&mut self, helper: &mut PasteHelper, text: &str, chord: &str) -> Result<bool> {
        // Writing the request shares the ready deadline, so a helper that stops reading cannot
        // block the call indefinitely.
        let request = format!("COPY {}\n{text}", text.len());
        if !request_step(helper, request.as_bytes(), CLIPBOARD_READY_TIMEOUT, PasteEvent::Ready) {
            return Ok(false);
        }
        // Transfers finishing before Armed (e.g. a clipboard manager that reads every new
        // selection) are served but never counted.
        if !request_step(helper, b"ARM\n", CLIPBOARD_ARM_TIMEOUT, PasteEvent::Armed) {
            return Ok(false);
        }
        self.keyboard_key("keyboard_type", chord)?;
        let transferred =
            helper.next_event(CLIPBOARD_TRANSFER_TIMEOUT) == Some(PasteEvent::Transferred);
        if transferred {
            // Toolkits also read every new selection on their own, and that read can be the one
            // counted. Keep offering the text while the paste itself may still ask for it.
            sleep(CLIPBOARD_RESTORE_GRACE);
        }
        Ok(transferred)
    }

    // -- Touch ------------------------------------------------------------

    /// Tap; `hold_ms` prolongs the contact.
    pub fn touch_tap(&mut self, x: i64, y: i64, hold_ms: i64) -> Result<()> {
        let touch = self.client.touch_down(x as f64, y as f64)?;
        let held = if hold_ms > 0 {
            hold(millis(hold_ms).max(STEP), "Holding touch")
        } else {
            sleep(STEP);
            Ok(())
        };
        self.lift_touches(&[touch], held)
    }

    pub fn touch_swipe(
        &mut self,
        from_x: i64,
        from_y: i64,
        to_x: i64,
        to_y: i64,
        duration_ms: i64,
    ) -> Result<()> {
        self.swipe((from_x, from_y), (to_x, to_y), 1, duration_ms, "Swiping")
    }

    /// Swipe with several fingers, spread vertically around the path.
    pub fn touch_multi_swipe(
        &mut self,
        from_x: i64,
        from_y: i64,
        to_x: i64,
        to_y: i64,
        fingers: i64,
        duration_ms: i64,
    ) -> Result<()> {
        let message = format!("{fingers}-finger swipe");
        self.swipe((from_x, from_y), (to_x, to_y), fingers, duration_ms, &message)
    }

    fn swipe(
        &mut self,
        from: (i64, i64),
        to: (i64, i64),
        fingers: i64,
        duration_ms: i64,
        message: &str,
    ) -> Result<()> {
        let (dx, dy) = ((to.0 - from.0) as f64, (to.1 - from.1) as f64);
        self.glide(fingers, duration_ms, message, |finger, fraction| {
            let offset = (finger as f64 - (fingers - 1) as f64 / 2.0) * FINGER_SPACING_PIXELS;
            (from.0 as f64 + dx * fraction, from.1 as f64 + dy * fraction + offset)
        })
    }

    /// Pinch with two fingers placed symmetrically on the x-axis.
    pub fn touch_pinch(
        &mut self,
        center_x: i64,
        center_y: i64,
        start_distance: i64,
        end_distance: i64,
        duration_ms: i64,
    ) -> Result<()> {
        let (start, end) = (start_distance as f64 / 2.0, end_distance as f64 / 2.0);
        self.glide(2, duration_ms, "Pinching", |finger, fraction| {
            let half = start + (end - start) * fraction;
            let side = if finger == 0 { -half } else { half };
            (center_x as f64 + side, center_y as f64)
        })
    }

    /// Put `fingers` down, move them along `position(finger, fraction)`, and lift them.
    fn glide(
        &mut self,
        fingers: i64,
        duration_ms: i64,
        message: &str,
        position: impl Fn(i64, f64) -> (f64, f64),
    ) -> Result<()> {
        let mut touches = Vec::new();
        let outcome = self.glide_touches(&mut touches, fingers, duration_ms, message, position);
        self.lift_touches(&touches, outcome)
    }

    fn glide_touches(
        &mut self,
        touches: &mut Vec<u32>,
        fingers: i64,
        duration_ms: i64,
        message: &str,
        position: impl Fn(i64, f64) -> (f64, f64),
    ) -> Result<()> {
        for finger in 0..fingers {
            let (x, y) = position(finger, 0.0);
            touches.push(self.client.touch_down(x, y)?);
        }
        let steps = (duration_ms / 10).max(10);
        let step_delay = millis(duration_ms).div_f64(steps as f64).max(Duration::from_millis(1));
        for step in 1..=steps {
            let fraction = step as f64 / steps as f64;
            for (finger, &touch) in (0..).zip(touches.iter()) {
                let (x, y) = position(finger, fraction);
                self.client.touch_move(touch, x, y)?;
            }
            wait(step_delay)?;
            report_step(step, steps, message);
        }
        Ok(())
    }

    /// End a touch gesture. After a failure every contact is lifted as far as possible and the
    /// original error is kept.
    fn lift_touches(&mut self, touches: &[u32], outcome: Result<()>) -> Result<()> {
        for &touch in touches {
            let lifted = self.client.touch_up(touch);
            if outcome.is_ok() {
                lifted?;
            }
        }
        outcome
    }
}

/// Wait until no other process pastes into the compositor of `env`, and keep them waiting.
///
/// A paste that overlaps another one takes the other's read of the clipboard for the app's.
/// Returns `None` when there can be no lock file; the paste then goes on without.
fn clipboard_turn(env: &SessionEnv) -> Result<Option<ExclusiveLock>> {
    // The socket's inode names the compositor however the client spelled its display.
    let Ok(socket) = fs::metadata(env.wayland_socket()) else { return Ok(None) };
    let name = format!("agent-kwin-paste-{:x}-{:x}", socket.dev(), socket.ino());
    let lock = |suffix| env.runtime_dir().join(format!("{name}{suffix}.lock"));
    let deadline = Instant::now() + CLIPBOARD_TURN_TIMEOUT;
    // Held only while waiting, so that a client that pastes without a pause cannot get its next
    // turn before the one that waits.
    let _next = wait_for_lock(&lock("-next"), deadline)?;
    wait_for_lock(&lock(""), deadline)
}

fn wait_for_lock(path: &Path, deadline: Instant) -> Result<Option<ExclusiveLock>> {
    loop {
        match ExclusiveLock::try_new(path.to_owned()) {
            Ok(None) => {}
            Ok(lock) => return Ok(lock),
            Err(_) => return Ok(None),
        }
        if progress::is_cancelled() {
            return Err(Error::Aborted("Request cancelled".to_owned()));
        }
        if Instant::now() >= deadline {
            return Err(Error::Runtime(format!(
                "Another client has been pasting text into this desktop for {} s; nothing was \
                 typed.\nTry again when it is done.",
                CLIPBOARD_TURN_TIMEOUT.as_secs()
            )));
        }
        wait(POLL_INTERVAL)?;
    }
}

/// Send one request to the paste helper and wait for `expected`, all within `timeout`.
fn request_step(
    helper: &mut PasteHelper,
    request: &[u8],
    timeout: Duration,
    expected: PasteEvent,
) -> bool {
    let deadline = Instant::now() + timeout;
    helper.send(request, deadline)
        && helper.next_event(deadline.saturating_duration_since(Instant::now())) == Some(expected)
}

#[cfg(test)]
mod tests {

    use std::collections::{BTreeMap, VecDeque};
    use std::process::Command;
    use std::sync::{Arc, Mutex, MutexGuard};

    use super::*;
    use crate::layout::{Keymap, Stroke};
    use MouseButtonName::{Left, Middle, Right};

    const BTN_LEFT: u32 = 0x110;
    const BTN_RIGHT: u32 = 0x111;
    const SHIFT: u32 = 42;
    const CTRL: u32 = 29;
    const ALT: u32 = 56;
    const KEY_A: u32 = 30;

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Event {
        Motion(f64, f64),
        Button(u32, bool),
        Scroll(f64, f64),
        ScrollDiscrete(i32, i32),
        ScrollStop,
        Key(u32, bool),
        TouchDown(u32, f64, f64),
        TouchMove(u32, f64, f64),
        TouchUp(u32),
    }
    use Event::{Button, Key, Motion, TouchDown, TouchMove, TouchUp};

    type Fault = Box<dyn FnMut(&Event) -> bool + Send>;

    #[derive(Default)]
    struct FakeState {
        events: Vec<Event>,
        disconnected: bool,
        lost_roles: Vec<Role>,
        /// Fails the events it returns true for, before they are recorded.
        fault: Option<Fault>,
        next_touch: u32,
        syncs: u32,
        /// Whether KWin answers no sync.
        hangs: bool,
        /// The modifiers KWin reports, and what each sync changes them to.
        modifiers: Option<u32>,
        late_modifiers: VecDeque<u32>,
        /// The modifiers KWin reported when each event was sent.
        modifiers_seen: Vec<Option<u32>>,
        layout: Layout,
        /// The layout to switch to once this many key events were sent.
        switch: Option<(usize, Layout)>,
    }

    #[derive(Clone, Default)]
    struct FakeClient(Arc<Mutex<FakeState>>);

    impl FakeClient {
        fn state(&self) -> MutexGuard<'_, FakeState> {
            self.0.lock().unwrap()
        }

        fn take(&self) -> Vec<Event> {
            std::mem::take(&mut self.state().events)
        }

        fn fail_on(&self, fault: impl FnMut(&Event) -> bool + Send + 'static) {
            self.state().fault = Some(Box::new(fault));
        }

        fn record(&self, event: Event) -> Result<()> {
            let mut state = self.state();
            if state.disconnected {
                return Err(Error::runtime("KWin closed the EIS connection"));
            }
            if state.fault.as_mut().is_some_and(|fault| fault(&event)) {
                return Err(boom());
            }
            let modifiers = state.modifiers;
            state.modifiers_seen.push(modifiers);
            state.events.push(event);
            Ok(())
        }
    }

    impl InputClient for FakeClient {
        fn poll(&mut self) {}
        fn disconnected(&self) -> bool {
            self.state().disconnected
        }
        fn take_lost_roles(&mut self) -> Vec<Role> {
            std::mem::take(&mut self.state().lost_roles)
        }
        fn sync(&mut self) -> bool {
            let mut state = self.state();
            state.syncs += 1;
            if let Some(modifiers) = state.late_modifiers.pop_front() {
                state.modifiers = Some(modifiers);
            }
            !state.hangs
        }
        fn pointer_move_absolute(&mut self, x: f64, y: f64) -> Result<()> {
            self.record(Motion(x, y))
        }
        fn pointer_button(&mut self, button: u32, pressed: bool) -> Result<()> {
            self.record(Button(button, pressed))
        }
        fn pointer_scroll(&mut self, dx: f64, dy: f64) -> Result<()> {
            self.record(Event::Scroll(dx, dy))
        }
        fn pointer_scroll_discrete(&mut self, dx: i32, dy: i32) -> Result<()> {
            self.record(Event::ScrollDiscrete(dx, dy))
        }
        fn pointer_scroll_stop(&mut self) -> Result<()> {
            self.record(Event::ScrollStop)
        }
        fn keyboard_key(&mut self, keycode: u32, pressed: bool) -> Result<()> {
            self.record(Key(keycode, pressed))
        }

        fn modifiers(&self) -> Option<u32> {
            self.state().modifiers
        }

        fn layout(&mut self) -> Result<Layout> {
            let mut state = self.state();
            let sent = state.events.len();
            if let Some((_, layout)) = state.switch.take_if(|(after, _)| sent >= *after) {
                state.layout = layout;
            }
            Ok(state.layout.clone())
        }
        fn touch_down(&mut self, x: f64, y: f64) -> Result<u32> {
            let touch = self.state().next_touch;
            self.record(TouchDown(touch, x, y))?;
            self.state().next_touch += 1;
            Ok(touch)
        }
        fn touch_move(&mut self, touch_id: u32, x: f64, y: f64) -> Result<()> {
            self.record(TouchMove(touch_id, x, y))
        }
        fn touch_up(&mut self, touch_id: u32) -> Result<()> {
            self.record(TouchUp(touch_id))
        }
        fn close(&mut self) {}
    }

    fn boom() -> Error {
        Error::runtime("boom")
    }

    fn setup() -> (InputBackend, FakeClient) {
        let fake = FakeClient::default();
        (InputBackend::over("unix:path=/nonexistent", Box::new(fake.clone())), fake)
    }

    fn held(buttons: &[&str], keys: &[&str]) -> HeldInput {
        let owned = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
        HeldInput { buttons: owned(buttons), keys: owned(keys) }
    }

    fn refusal(result: Result<()>) -> String {
        result.unwrap_err().to_string()
    }

    // -- Held state -------------------------------------------------------

    #[test]
    fn pressing_held_controls_again_sends_no_press() {
        let (mut backend, fake) = setup();
        assert_eq!(backend.mouse_button_down(10, 10, Left), Ok(true));
        assert_eq!(fake.take(), [Motion(9.0, 10.0), Motion(10.0, 10.0), Button(BTN_LEFT, true)]);
        // The pointer still moves, straight: a drag segment without the nudge.
        assert_eq!(backend.mouse_button_down(20, 30, Left), Ok(false));
        assert_eq!(fake.take(), [Motion(20.0, 30.0)]);

        assert_eq!(backend.keyboard_key_down("shift"), Ok(true));
        fake.take();
        assert_eq!(backend.keyboard_key_down("Shift"), Ok(false));
        assert!(fake.take().is_empty());
        assert_eq!(backend.keyboard_key_down("ctrl+shift+a"), Ok(true));
        assert_eq!(fake.take(), [Key(CTRL, true), Key(KEY_A, true)]);
        assert_eq!(backend.held(), held(&["left"], &["shift", "ctrl", "a"]));
    }

    #[test]
    fn releases_are_sent_even_when_nothing_is_held() {
        let (mut backend, fake) = setup();
        assert_eq!(backend.mouse_button_up(0, 6, Left), Ok(false));
        assert_eq!(fake.take(), [Motion(1.0, 6.0), Motion(0.0, 6.0), Button(BTN_LEFT, false)]);
        assert_eq!(backend.keyboard_key_up("shift"), Ok(false));
        assert_eq!(fake.take(), [Key(SHIFT, false)]);
        assert!(backend.held().is_empty());
    }

    #[test]
    fn held_controls_move_and_release() {
        let (mut backend, fake) = setup();
        assert_eq!(
            refusal(backend.mouse_hold_move(30, 40, Left)),
            "pointer_hold(phase='move') refused: left is not held.\n\
             Press it first with pointer_hold(phase='press', button='left', target={x, y})."
        );
        assert!(fake.take().is_empty());
        backend.mouse_button_down(10, 10, Left).unwrap();
        backend.keyboard_key_down("ctrl+shift").unwrap();
        fake.take();
        backend.mouse_hold_move(30, 40, Left).unwrap();
        assert_eq!(backend.mouse_button_up(40, 50, Left), Ok(true));
        assert_eq!(backend.keyboard_key_up("ctrl+shift"), Ok(true));
        assert_eq!(
            fake.take(),
            [
                Motion(30.0, 40.0),
                Motion(40.0, 50.0),
                Button(BTN_LEFT, false),
                Key(SHIFT, false),
                Key(CTRL, false),
            ]
        );
        assert!(backend.held().is_empty());
    }

    #[test]
    fn gestures_touching_held_controls_are_refused() {
        let (mut backend, fake) = setup();
        backend.mouse_button_down(10, 10, Left).unwrap();
        fake.take();
        assert_eq!(
            refusal(backend.check_not_held("pointer_click", &[Left], &[])),
            "pointer_click refused: left is held by pointer_hold; release it first.\n\
             Release with pointer_hold(phase='release', button='left', target={x, y}), then retry."
        );
        assert_eq!(
            refusal(backend.check_move_allowed()),
            "pointer_move refused: left is held by pointer_hold.\nTo continue: use \
             pointer_hold(phase='move', button, target) to move a held button."
        );
        assert!(fake.take().is_empty());

        backend.keyboard_key_down("ctrl+shift").unwrap();
        assert_eq!(
            refusal(backend.check_not_held("pointer_click", &[Left], &[SHIFT, CTRL])),
            "pointer_click refused: left is held by pointer_hold and ctrl, shift are held by \
             keyboard_hold; release it first.\nRelease with pointer_hold(phase='release', \
             button='left', target={x, y}); keyboard_hold(phase='release', keys='ctrl+shift'), \
             then retry."
        );
        assert_eq!(
            refusal(backend.check_not_held("pointer_drag", &[Right], &[CTRL])),
            "pointer_drag refused: ctrl is held by keyboard_hold; release it first.\n\
             Release with keyboard_hold(phase='release', keys='ctrl'), then retry."
        );
    }

    #[test]
    fn a_gesture_is_refused_only_for_the_held_controls_it_touches() {
        let modifiers = |chord| crate::keymap::modifier_keycodes(Some(chord)).unwrap();
        let chord = |chord| {
            let presses = Chord::parse(chord).unwrap().presses(&Layout::Us, false).unwrap();
            keys_of(&presses)
        };
        // The buttons and keys of a gesture, and the held controls that refuse it.
        let gestures: [(&[MouseButtonName], Vec<u32>, &[&str]); 7] = [
            (&[Left], vec![], &["left"]),
            (&[Right], modifiers("ctrl"), &["right", "ctrl"]),
            (&[Left], modifiers("shift"), &["left", "shift"]),
            (&[], vec![], &[]),
            (&[], chord("ctrl+shift+t"), &["ctrl", "shift"]),
            (&[], chord("a"), &[]),
            (&[], chord("ctrl+v"), &["ctrl"]),
        ];
        for (control, button) in
            [("left", Some(Left)), ("right", Some(Right)), ("ctrl", None), ("shift", None)]
        {
            let (mut backend, fake) = setup();
            let holder = match button {
                Some(button) => {
                    backend.mouse_button_down(1, 1, button).unwrap();
                    "pointer_hold"
                }
                None => {
                    backend.keyboard_key_down(control).unwrap();
                    "keyboard_hold"
                }
            };
            fake.take();
            for (buttons, keycodes, refused_by) in &gestures {
                let result = backend.check_not_held("gesture", buttons, keycodes);
                let context = format!("{control} held: {buttons:?} {keycodes:?}");
                if refused_by.contains(&control) {
                    let expected = format!("gesture refused: {control} is held by {holder};");
                    assert!(refusal(result).starts_with(&expected), "{context}");
                } else {
                    assert_eq!(result, Ok(()), "{context}");
                }
            }
            assert!(fake.take().is_empty());
        }
    }

    #[test]
    fn typing_is_refused_only_for_the_held_shift_it_needs() {
        let (mut backend, fake) = setup();
        backend.keyboard_key_down("shift").unwrap();
        fake.take();
        for text in ["Ab", "a!"] {
            let error = refusal(backend.keyboard_type(text));
            assert!(error.starts_with("keyboard_type refused: shift is held"), "{error}");
        }
        assert!(fake.take().is_empty());
        assert_eq!(backend.keyboard_type("b"), Ok(()));
        assert_eq!(backend.keyboard_key("keyboard_press", "1"), Ok(()));
        assert_eq!(fake.take().len(), 4);
    }

    #[test]
    fn a_chord_waits_for_late_modifier_states() {
        let (mut backend, fake) = setup();
        {
            let mut state = fake.state();
            state.modifiers = Some(5);
            // The last chord fades out, and the state before each press comes back once.
            state.late_modifiers = [4, 0, 0, 4, 0, 4, 5, 1, 5, 1, 5, 4, 5, 4, 0].into();
        }
        backend.keyboard_key("keyboard_press", "ctrl+shift+a").unwrap();
        let events = [
            (CTRL, true),
            (SHIFT, true),
            (KEY_A, true),
            (KEY_A, false),
            (SHIFT, false),
            (CTRL, false),
        ];
        assert_eq!(fake.take(), events.map(|(key, pressed)| Key(key, pressed)));
        assert_eq!(fake.state().modifiers_seen, [0, 4, 5, 5, 5, 4].map(Some));
    }

    #[test]
    fn a_modifier_the_user_holds_is_waited_for_once() {
        let (mut backend, fake) = setup();
        fake.state().modifiers = Some(1);
        backend.keyboard_key("keyboard_press", "ctrl+a").unwrap();
        let events = [(CTRL, true), (KEY_A, true), (KEY_A, false), (CTRL, false)];
        assert_eq!(fake.take(), events.map(|(key, pressed)| Key(key, pressed)));
        let syncs = fake.state().syncs;
        backend.keyboard_type("abc").unwrap();
        assert_eq!(fake.state().syncs, syncs);
        // The user lets go, and presses it again.
        fake.state().modifiers = Some(0);
        backend.keyboard_type("a").unwrap();
        fake.state().modifiers = Some(1);
        backend.keyboard_type("a").unwrap();
        assert!(fake.state().syncs > syncs + 1);
    }

    #[test]
    fn a_chord_waits_once_for_a_kwin_that_hangs() {
        let (mut backend, fake) = setup();
        fake.state().hangs = true;
        backend.keyboard_key("keyboard_press", "ctrl+shift+a").unwrap();
        assert_eq!(fake.take().len(), 6);
        assert_eq!(fake.state().syncs, 1);
        backend.keyboard_key("keyboard_press", "ctrl+a").unwrap();
        assert_eq!(fake.state().syncs, 2);
    }

    #[test]
    fn a_letter_waits_for_the_late_states_of_a_chord() {
        let (mut backend, fake) = setup();
        fake.state().modifiers = Some(5);
        fake.state().late_modifiers = [4, 0].into();
        backend.keyboard_type("a").unwrap();
        assert_eq!(fake.state().modifiers_seen, [Some(0); 2]);
    }

    #[test]
    fn a_chord_expects_the_modifiers_of_held_keys() {
        let (mut backend, fake) = setup();
        backend.keyboard_key_down("shift").unwrap();
        fake.state().modifiers = Some(1);
        fake.state().modifiers_seen.clear();
        fake.state().late_modifiers = [5].into();
        backend.keyboard_key("keyboard_press", "ctrl+a").unwrap();
        assert_eq!(fake.state().modifiers_seen[..2], [Some(1), Some(5)]);
    }

    #[test]
    fn typing_names_every_held_key_it_needs() {
        let (mut backend, fake) = setup();
        for key in ["b", "shift", "a", "c"] {
            backend.keyboard_key_down(key).unwrap();
        }
        fake.take();
        assert_eq!(
            refusal(backend.keyboard_type("xaBd")),
            "keyboard_type refused: b, shift, a are held by keyboard_hold; release it first.\n\
             Release with keyboard_hold(phase='release', keys='b+shift+a'), then retry."
        );
        assert!(fake.take().is_empty());
    }

    // -- Desktop layouts --------------------------------------------------

    /// Group 0 is part of the US layout, group 1 of the French and group 2 of the Russian one.
    fn desktop(group: usize) -> Layout {
        let stroke = |code, shift| Stroke { code, shift, altgr: false };
        let us = vec![('a', stroke(30, false)), ('/', stroke(53, false)), ('v', stroke(47, false))];
        let french = vec![
            ('a', stroke(16, false)),
            ('/', stroke(52, true)),
            ('!', stroke(53, false)),
            ('1', stroke(2, true)),
        ];
        let russian = vec![('/', stroke(43, true)), ('ф', stroke(30, false))];
        let groups = vec![("us", us), ("fr", french), ("ru", russian)];
        Layout::Desktop { keymap: Arc::new(Keymap::from_strokes(groups)), group }
    }

    fn setup_desktop(group: usize) -> (InputBackend, FakeClient) {
        let (backend, fake) = setup();
        fake.state().layout = desktop(group);
        (backend, fake)
    }

    #[test]
    fn keys_follow_the_active_layout() {
        let (mut backend, fake) = setup_desktop(1);
        backend.keyboard_type("a/").unwrap();
        let slash = [Key(SHIFT, true), Key(52, true), Key(52, false), Key(SHIFT, false)];
        assert_eq!(fake.take(), [&[Key(16, true), Key(16, false)][..], &slash].concat());
        backend.keyboard_key("keyboard_press", "ctrl+a").unwrap();
        assert_eq!(fake.take(), [Key(CTRL, true), Key(16, true), Key(16, false), Key(CTRL, false)]);
    }

    #[test]
    fn modifiers_press_the_keys_the_layout_has_them_on() {
        const CAPS: u32 = 58;
        const RIGHT_SHIFT: u32 = 54;
        let stroke = |shift| Stroke { code: KEY_A, shift, altgr: false };
        let strokes = vec![('a', stroke(false)), ('A', stroke(true))];
        let moved = [(CTRL, Some(CAPS)), (SHIFT, Some(RIGHT_SHIFT)), (125, None)];
        let keymap = Arc::new(Keymap::from_strokes(vec![("us", strokes)]).with_moved(&moved));
        let (mut backend, fake) = setup();
        fake.state().layout = Layout::Desktop { keymap, group: 0 };

        backend.keyboard_key("keyboard_press", "ctrl+a").unwrap();
        assert_eq!(
            fake.take(),
            [Key(CAPS, true), Key(KEY_A, true), Key(KEY_A, false), Key(CAPS, false)]
        );
        backend.keyboard_key("keyboard_press", "ctrl+Return").unwrap();
        assert_eq!(fake.take()[0], Key(CAPS, true));
        backend.keyboard_type("A").unwrap();
        assert_eq!(fake.take()[0], Key(RIGHT_SHIFT, true));
        assert_eq!(backend.modifier_keys(&[CTRL, ALT]), Ok(vec![CAPS, ALT]));
        assert_eq!(
            refusal(backend.keyboard_key("keyboard_press", "super+a")),
            "Cannot press super: the active keyboard layout (us) has no key for it."
        );
        assert!(fake.take().is_empty());

        // The held key keeps its name, is found by it, and refuses the other name of the key.
        backend.keyboard_key_down("ctrl+shift").unwrap();
        assert_eq!(fake.take(), [Key(CAPS, true), Key(RIGHT_SHIFT, true)]);
        assert_eq!(backend.held(), held(&[], &["ctrl", "shift"]));
        for chord in ["ctrl+a", "caps_lock"] {
            let error = refusal(backend.keyboard_key("keyboard_press", chord));
            assert!(error.contains("ctrl is held by keyboard_hold"), "{chord}: {error}");
        }
        assert_eq!(backend.keyboard_key_up("caps_lock"), Ok(false));
        assert!(fake.take().is_empty());
        // It goes up with the key it went down with, whatever the layout is now.
        fake.state().layout = Layout::Us;
        assert_eq!(backend.keyboard_key_up("ctrl"), Ok(true));
        assert_eq!(fake.take(), [Key(CAPS, false)]);
        assert_eq!(backend.release_all(), held(&[], &["shift"]));
        assert_eq!(fake.take(), [Key(RIGHT_SHIFT, false)]);
    }

    #[test]
    fn letters_missing_from_the_layout_are_shortcuts_only() {
        let (mut backend, fake) = setup_desktop(2);
        assert!(refusal(backend.keyboard_type("/a")).contains("cannot type 'a' with"));
        assert!(refusal(backend.keyboard_key("keyboard_press", "a")).contains("no key for 'a'"));
        assert!(fake.take().is_empty());
        backend.keyboard_key("keyboard_press", "ctrl+a").unwrap();
        assert_eq!(fake.take()[1], Key(KEY_A, true));
        // A held modifier makes a shortcut of the letter as well.
        backend.keyboard_key_down("ctrl").unwrap();
        backend.keyboard_key("keyboard_press", "a").unwrap();
        assert_eq!(fake.take()[1], Key(KEY_A, true));
    }

    #[test]
    fn a_layout_change_stops_typing_and_says_how_far_it_got() {
        let (mut backend, fake) = setup_desktop(0);
        fake.state().switch = Some((4, desktop(1)));
        assert_eq!(
            refusal(backend.keyboard_type("aaaa")),
            "keyboard_type stopped after 2 of 4 characters: the keyboard layout changed.\n\
             Check the text, then type the rest."
        );
        assert_eq!(fake.take().len(), 4);
    }

    #[test]
    fn a_held_key_is_released_with_the_keycode_it_was_pressed_with() {
        for (chord, name) in [("a", "a"), ("/", "/"), ("1", "1")] {
            let (mut backend, fake) = setup_desktop(1);
            backend.keyboard_key_down(chord).unwrap();
            let pressed = fake.take();
            assert_eq!(backend.held(), held(&[], &[name]));
            fake.state().layout = desktop(0);
            // Pressing it again under the other layout must not hold a second key.
            assert_eq!(backend.keyboard_key_down(chord), Ok(false));
            assert_eq!(backend.keyboard_key_up(chord), Ok(true));
            let released: Vec<Event> = pressed
                .iter()
                .rev()
                .map(|event| match event {
                    Key(code, true) => Key(*code, false),
                    other => panic!("{other:?}"),
                })
                .collect();
            assert_eq!(fake.take(), released, "{chord}");
            assert!(backend.held().is_empty());
        }
    }

    #[test]
    fn a_held_shift_refuses_only_symbols_the_layout_moved() {
        let (mut backend, fake) = setup_desktop(1);
        backend.keyboard_key_down("shift").unwrap();
        fake.take();
        // Shift on the key of `!` types something else here.
        for refused in [backend.keyboard_type("!"), backend.keyboard_key("keyboard_press", "!")] {
            assert!(refusal(refused).contains("shift is held by keyboard_hold"));
        }
        assert!(fake.take().is_empty());
        assert_eq!(backend.keyboard_type("a"), Ok(()));
    }

    #[test]
    fn the_paste_chord_does_without_a_letter_the_layout_lacks() {
        let (mut backend, fake) = setup_desktop(2);
        assert_eq!(backend.reachable_paste_chord("ctrl+v"), Ok("ctrl+v"));
        let no_latin = Arc::new(Keymap::from_strokes(vec![("ru", vec![])]));
        fake.state().layout = Layout::Desktop { keymap: no_latin, group: 0 };
        assert_eq!(backend.reachable_paste_chord("ctrl+v"), Ok("shift+insert"));
        assert!(backend.reachable_paste_chord("ctrl+shift+v").is_err());
    }

    // Keys of the German layout: `/` is shift+7, `?` is shift+ß and `@` is AltGr+Q.
    const DE_SLASH: u32 = 8;
    const DE_QUESTION: u32 = 12;
    const DE_AT: u32 = 16;

    fn setup_german() -> (InputBackend, FakeClient) {
        let key = |code, shift, altgr| Stroke { code, shift, altgr };
        let strokes = vec![
            ('z', key(21, false, false)),
            ('v', key(47, false, false)),
            ('/', key(DE_SLASH, true, false)),
            ('?', key(DE_QUESTION, true, false)),
            ('@', key(DE_AT, false, true)),
        ];
        let (backend, fake) = setup();
        let keymap = Arc::new(Keymap::from_strokes(vec![("German", strokes)]));
        fake.state().layout = Layout::Desktop { keymap, group: 0 };
        (backend, fake)
    }

    #[test]
    fn a_modifier_held_for_a_character_refuses_other_chords() {
        for symbol in ["/", "@"] {
            let (mut backend, fake) = setup_german();
            backend.keyboard_key_down(symbol).unwrap();
            fake.take();
            for chord in ["ctrl+z", "z", "ctrl+Return"] {
                let error = refusal(backend.keyboard_key("keyboard_press", chord));
                let remedy = format!("keyboard_hold(phase='release', keys='{symbol}')");
                assert!(error.contains(&remedy), "{symbol}, {chord}: {error}");
            }
            assert!(refusal(backend.keyboard_type("z")).contains("held by keyboard_hold"));
            assert!(
                refusal(backend.keyboard_key_down("ctrl+z").map(drop))
                    .contains("held by keyboard_hold")
            );
            assert!(fake.take().is_empty(), "{symbol}");
        }
        // The caller knows about a shift held by name: ctrl+z becomes ctrl+shift+z.
        let (mut backend, fake) = setup_german();
        backend.keyboard_key_down("shift").unwrap();
        fake.take();
        assert_eq!(backend.keyboard_key("keyboard_press", "ctrl+z"), Ok(()));
        assert_eq!(fake.take().len(), 4);
    }

    #[test]
    fn symbols_that_share_a_modifier_are_held_apart() {
        let slash = Key(DE_SLASH, false);
        let question = Key(DE_QUESTION, false);
        let shift = Key(SHIFT, false);
        for (first, second, up) in
            [("?", "/", [question, slash, shift]), ("/", "?", [slash, question, shift])]
        {
            for (released, kept, expected) in
                [(first, second, [up[0], up[1], shift]), (second, first, [up[1], up[0], shift])]
            {
                let (mut backend, fake) = setup_german();
                assert_eq!(backend.keyboard_key_down(first), Ok(true));
                assert_eq!(backend.keyboard_key_down(second), Ok(true));
                assert_eq!(backend.held(), held(&[], &[first, second]));
                assert_eq!(fake.take().len(), 3);
                assert_eq!(backend.keyboard_key_up(released), Ok(true));
                assert_eq!(backend.held(), held(&[], &[kept]));
                assert_eq!(backend.keyboard_key_up(kept), Ok(true));
                assert_eq!(fake.take(), expected, "{first}, {second}: {released} first");
                assert!(backend.held().is_empty());
            }
        }
    }

    #[test]
    fn releasing_a_symbol_that_is_not_held_keeps_the_shift_of_another() {
        let (mut backend, fake) = setup_german();
        backend.keyboard_key_down("?").unwrap();
        fake.take();
        assert_eq!(backend.keyboard_key_up("/"), Ok(false));
        assert_eq!(fake.take(), [Key(DE_SLASH, false)]);
        assert_eq!(backend.held(), held(&[], &["?"]));
    }

    #[test]
    fn a_symbol_held_as_shift_and_key_is_released_as_their_chord() {
        let (mut backend, fake) = setup_desktop(0);
        backend.keyboard_key_down("shift").unwrap();
        backend.keyboard_key_down("/").unwrap();
        fake.take();
        fake.state().layout = desktop(1);
        assert_eq!(backend.keyboard_key_up("shift+/"), Ok(true));
        assert_eq!(fake.take(), [Key(53, false), Key(SHIFT, false)]);
        assert!(backend.held().is_empty());
    }

    #[test]
    fn a_held_key_does_not_change_the_paste_chord() {
        let (mut backend, fake) = setup_german();
        backend.keyboard_key_down("@").unwrap();
        fake.take();
        let mut chords = Vec::new();
        let refused = backend.keyboard_type_unicode(
            "한글",
            &session_without_compositor(),
            &mut || Some("org.kde.kwrite".to_owned()),
            &mut |backend, chord| {
                chords.push(chord.to_owned());
                backend.check_chord("keyboard_type", chord)
            },
        );
        assert!(refusal(refused.map(drop)).contains("@ is held by keyboard_hold"));
        assert_eq!(chords, ["ctrl+v"]);
        assert!(fake.take().is_empty());
    }

    #[test]
    fn other_gestures_warn_about_held_buttons() {
        let (mut backend, fake) = setup();
        assert_eq!(backend.check_move_allowed(), Ok(()));
        assert_eq!(backend.moved_while_held(Some(Right)), None);
        backend.mouse_button_down(10, 10, Left).unwrap();
        assert_eq!(backend.moved_while_held(None).as_deref(), Some("moved while left was held"));
        assert_eq!(backend.moved_while_held(Some(Left)), None);
        backend.mouse_button_down(10, 10, Middle).unwrap();
        assert_eq!(
            backend.moved_while_held(Some(Right)).as_deref(),
            Some("moved while left, middle were held")
        );
        // The gesture itself skips the approach nudge.
        fake.take();
        backend.mouse_click(50, 60, Right, 1, &[], 0).unwrap();
        assert_eq!(
            fake.take(),
            [Motion(50.0, 60.0), Button(BTN_RIGHT, true), Button(BTN_RIGHT, false)]
        );
    }

    #[test]
    fn a_disconnect_clears_everything_and_warns_once() {
        let (mut backend, fake) = setup();
        backend.mouse_button_down(10, 10, Left).unwrap();
        backend.keyboard_key_down("shift").unwrap();
        assert!(backend.revalidate().is_empty());
        fake.state().disconnected = true;
        assert_eq!(backend.revalidate(), [EIS_DISCONNECTED_WARNING]);
        assert!(backend.held().is_empty());
        assert!(backend.revalidate().is_empty());
        assert!(backend.mouse_button_up(10, 10, Left).is_err());
    }

    #[test]
    fn replaced_devices_keep_controls_held() {
        let (mut backend, fake) = setup();
        fake.state().lost_roles = vec![Role::Pointer, Role::Keyboard];
        assert!(backend.revalidate().is_empty());

        backend.mouse_button_down(10, 10, Left).unwrap();
        backend.keyboard_key_down("ctrl+shift").unwrap();
        fake.take();
        fake.state().lost_roles = vec![Role::Keyboard];
        assert_eq!(
            backend.revalidate(),
            ["KWin replaced the EIS keyboard device: held ctrl, shift stay pressed until \
              released, but new keys no longer see them as modifiers"]
        );
        fake.state().lost_roles = vec![Role::Pointer, Role::Touch];
        assert_eq!(
            backend.revalidate(),
            ["KWin replaced the EIS pointer device: held left stays pressed"]
        );
        assert!(backend.revalidate().is_empty());
        assert!(fake.take().is_empty());
        assert_eq!(backend.held(), held(&["left"], &["ctrl", "shift"]));

        assert_eq!(backend.keyboard_key_up("ctrl+shift"), Ok(true));
        assert_eq!(fake.take(), [Key(SHIFT, false), Key(CTRL, false)]);
        // The drag goes on until its release.
        backend.mouse_hold_move(30, 30, Left).unwrap();
        assert_eq!(fake.take(), [Motion(30.0, 30.0)]);
        assert_eq!(backend.mouse_button_up(40, 40, Left), Ok(true));
        assert_eq!(fake.take(), [Motion(40.0, 40.0), Button(BTN_LEFT, false)]);
    }

    #[test]
    fn a_failed_release_stays_held_until_release_all() {
        let (mut backend, fake) = setup();
        backend.mouse_button_down(10, 10, Left).unwrap();
        backend.keyboard_key_down("ctrl+shift").unwrap();
        fake.fail_on(|event| matches!(event, Key(..) | Button(..)));
        assert_eq!(backend.keyboard_key_up("shift"), Err(boom()));
        assert_eq!(backend.mouse_button_up(40, 40, Left), Err(boom()));
        assert_eq!(backend.held(), held(&["left"], &["ctrl", "shift"]));

        fake.state().fault = None;
        fake.take();
        assert_eq!(backend.release_all(), held(&["left"], &["ctrl", "shift"]));
        assert_eq!(fake.take(), [Key(SHIFT, false), Key(CTRL, false), Button(BTN_LEFT, false)]);
        assert!(backend.held().is_empty());
        assert_eq!(fake.state().syncs, 1);
        assert!(backend.release_all().is_empty());
        assert_eq!(fake.state().syncs, 1);
    }

    #[test]
    fn release_all_ignores_a_closed_connection() {
        let (mut backend, fake) = setup();
        backend.mouse_button_down(10, 10, Left).unwrap();
        backend.keyboard_key_down("shift").unwrap();
        fake.state().disconnected = true;
        assert_eq!(backend.release_all(), held(&["left"], &["shift"]));
        assert!(backend.held().is_empty());
    }

    // -- Gesture sequences ------------------------------------------------

    #[test]
    fn click_wraps_presses_in_modifiers() {
        let (mut backend, fake) = setup();
        backend.mouse_click(300, 200, Left, 2, &[CTRL, SHIFT], 0).unwrap();
        assert_eq!(
            fake.take(),
            [
                Motion(299.0, 200.0),
                Motion(300.0, 200.0),
                Key(CTRL, true),
                Key(SHIFT, true),
                Button(BTN_LEFT, true),
                Button(BTN_LEFT, false),
                Button(BTN_LEFT, true),
                Button(BTN_LEFT, false),
                Key(SHIFT, false),
                Key(CTRL, false),
            ]
        );
    }

    #[test]
    fn scroll_units_and_steps() {
        use Event::{Scroll, ScrollDiscrete, ScrollStop};
        let cases: [(i64, bool, bool, i64, &[Event]); 5] = [
            (3, false, false, 1, &[Scroll(0.0, 45.0)]),
            (3, true, false, 1, &[Scroll(45.0, 0.0)]),
            (3, false, false, 3, &[Scroll(0.0, 15.0), Scroll(0.0, 15.0), Scroll(0.0, 15.0)]),
            (-3, false, true, 2, &[ScrollDiscrete(0, -240), ScrollDiscrete(0, -120)]),
            (1, true, true, 3, &[ScrollDiscrete(120, 0)]),
        ];
        for (delta, horizontal, discrete, steps, expected) in cases {
            let (mut backend, fake) = setup();
            backend.mouse_scroll(300, 200, delta, horizontal, discrete, steps).unwrap();
            let events = fake.take();
            assert_eq!(events[..2], [Motion(299.0, 200.0), Motion(300.0, 200.0)]);
            assert_eq!(events[2..events.len() - 1], *expected, "{delta} {steps}");
            assert_eq!(events.last(), Some(&ScrollStop));
        }
    }

    #[test]
    fn a_scroll_beyond_what_an_event_carries_is_refused_before_any_input() {
        let limit = MAX_SCROLL_UNITS as i64;
        for discrete in [false, true] {
            let (mut backend, fake) = setup();
            let refused =
                [(limit + 1, 1), (-limit - 1, 0), (2 * limit + 1, 2), (i64::MAX, 1), (i64::MIN, 9)];
            for (delta, steps) in refused {
                let error = refusal(backend.mouse_scroll(1, 1, delta, false, discrete, steps));
                assert_eq!(
                    error,
                    format!(
                        "pointer_scroll refused: delta {delta} is too large for KWin.\n\
                         Use at most 559240 per step: lower delta or raise steps."
                    )
                );
                assert!(fake.take().is_empty());
            }
            backend.mouse_scroll(1, 1, -2 * limit, false, discrete, 2).unwrap();
            let step = if discrete {
                Event::ScrollDiscrete(0, -67_108_800)
            } else {
                Event::Scroll(0.0, -8_388_600.0)
            };
            assert_eq!(fake.take()[2..4], [step, step]);
        }
    }

    #[test]
    fn an_endless_dwell_fails_and_releases_the_button() {
        let (mut backend, fake) = setup();
        let waypoints = [(10, 0, 9_000_000_000_000_000)];
        let drag = backend.mouse_drag(0, 0, 20, 0, Left, &[], &waypoints, 0);
        assert_eq!(refusal(drag), "timestamp out of range for platform time_t");
        assert_eq!(fake.take().last(), Some(&Button(BTN_LEFT, false)));
    }

    #[test]
    fn a_scroll_by_nothing_only_moves() {
        for discrete in [false, true] {
            let (mut backend, fake) = setup();
            backend.mouse_scroll(10, 20, 0, false, discrete, 3).unwrap();
            assert_eq!(fake.take(), [Motion(9.0, 20.0), Motion(10.0, 20.0)]);
        }
    }

    #[test]
    fn drag_visits_waypoints_in_steps_of_ten_pixels() {
        let (mut backend, fake) = setup();
        backend.mouse_drag(100, 300, 100, 100, Left, &[], &[(150, 300, 5)], 0).unwrap();
        let events = fake.take();
        assert_eq!(
            events[..3],
            [Motion(99.0, 300.0), Motion(100.0, 300.0), Button(BTN_LEFT, true)]
        );
        // 50 px take the minimum of 10 steps, the diagonal of 206 px takes 20.
        assert_eq!(events.len(), 3 + 10 + 20 + 1);
        assert_eq!(events[3], Motion(105.0, 300.0));
        assert_eq!(events[12], Motion(150.0, 300.0));
        assert_eq!(events[32..], [Motion(100.0, 100.0), Button(BTN_LEFT, false)]);
    }

    #[test]
    fn typing_wraps_shifted_characters_and_reports_the_total() {
        let (mut backend, fake) = setup();
        let reports = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&reports);
        progress::scope(
            Box::new(move |value, total, _| sink.lock().unwrap().push((value, total))),
            || backend.keyboard_type("Ab\n"),
        )
        .unwrap();
        assert_eq!(
            fake.take(),
            [
                Key(SHIFT, true),
                Key(KEY_A, true),
                Key(KEY_A, false),
                Key(SHIFT, false),
                Key(48, true),
                Key(48, false),
                Key(28, true),
                Key(28, false),
            ]
        );
        assert_eq!(reports.lock().unwrap().last(), Some(&(3.0, Some(3.0))));
        assert!(backend.keyboard_type("a한").is_err());
        assert!(fake.take().is_empty());
    }

    #[test]
    fn typing_reports_progress_once_per_interval_and_at_the_end() {
        // A key press this slow makes every character, or every second one, due for a report.
        for (press_ms, text, expected) in
            [(510, "abc", &[1, 2, 3][..]), (260, "abcde", &[2, 4, 5][..])]
        {
            let (mut backend, fake) = setup();
            fake.fail_on(move |event| {
                if matches!(event, Key(_, true)) {
                    sleep(Duration::from_millis(press_ms));
                }
                false
            });
            let reports = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&reports);
            progress::scope(
                Box::new(move |value, total, message| {
                    let message = message.map(str::to_owned);
                    sink.lock().unwrap().push((value, total, message));
                }),
                || backend.keyboard_type(text),
            )
            .unwrap();
            let total = text.len();
            let expected: Vec<_> = expected
                .iter()
                .map(|&typed| {
                    let message = format!("Typed {typed}/{total} characters");
                    (f64::from(typed), Some(total as f64), Some(message))
                })
                .collect();
            assert_eq!(*reports.lock().unwrap(), expected);
        }
    }

    #[test]
    fn touch_gestures_place_and_move_every_finger() {
        let (mut backend, fake) = setup();
        backend.touch_tap(5, 6, 0).unwrap();
        assert_eq!(fake.take(), [TouchDown(0, 5.0, 6.0), TouchUp(0)]);

        backend.touch_pinch(500, 320, 100, 300, 100).unwrap();
        let events = fake.take();
        assert_eq!(events.len(), 2 + 20 + 2);
        assert_eq!(
            events[..4],
            [
                TouchDown(1, 450.0, 320.0),
                TouchDown(2, 550.0, 320.0),
                TouchMove(1, 440.0, 320.0),
                TouchMove(2, 560.0, 320.0),
            ]
        );
        assert_eq!(
            events[20..],
            [TouchMove(1, 350.0, 320.0), TouchMove(2, 650.0, 320.0), TouchUp(1), TouchUp(2)]
        );

        backend.touch_multi_swipe(300, 100, 300, 200, 2, 100).unwrap();
        let events = fake.take();
        assert_eq!(events[..2], [TouchDown(3, 300.0, 90.0), TouchDown(4, 300.0, 110.0)]);
        assert_eq!(
            events[20..],
            [TouchMove(3, 300.0, 190.0), TouchMove(4, 300.0, 210.0), TouchUp(3), TouchUp(4)]
        );
    }

    // -- Release on failure -----------------------------------------------

    #[test]
    fn failed_gestures_release_what_they_pressed() {
        let (mut backend, fake) = setup();
        // The fault hits the first motion of the second segment: 2 approach motions, then 10.
        let mut motions = 0;
        fake.fail_on(move |event| {
            motions += i32::from(matches!(event, Motion(..)));
            motions == 13 && matches!(event, Motion(..))
        });
        let drag = backend.mouse_drag(10, 10, 60, 10, Left, &[CTRL], &[(20, 10, 0)], 0);
        assert_eq!(drag, Err(boom()));
        let mut events = fake.take();
        events.retain(|event| !matches!(event, Motion(..)));
        assert_eq!(
            events,
            [Key(CTRL, true), Button(BTN_LEFT, true), Button(BTN_LEFT, false), Key(CTRL, false)]
        );

        fake.fail_on(|event| *event == Key(KEY_A, true));
        assert_eq!(backend.keyboard_key("keyboard_press", "alt+a"), Err(boom()));
        assert_eq!(fake.take(), [Key(ALT, true), Key(ALT, false)]);
        assert_eq!(backend.keyboard_type("A"), Err(boom()));
        assert_eq!(fake.take(), [Key(SHIFT, true), Key(SHIFT, false)]);

        fake.fail_on(|event| matches!(event, TouchMove(..)));
        assert_eq!(backend.touch_swipe(10, 10, 100, 10, 100), Err(boom()));
        assert_eq!(backend.touch_pinch(50, 50, 20, 80, 100), Err(boom()));
        assert_eq!(backend.touch_multi_swipe(10, 10, 100, 10, 3, 100), Err(boom()));
        let events = fake.take();
        let lifted = events.iter().filter(|event| matches!(event, TouchUp(_))).count();
        assert_eq!(lifted, 1 + 2 + 3);
        assert!(backend.held().is_empty());
    }

    /// Aborting is final for the whole process, so the gestures run in a child process.
    #[test]
    fn aborted_holds_release_what_they_pressed() {
        const NAME: &str = "input::tests::aborted_holds_release_what_they_pressed";
        const CHILD: &str = "AGENT_KWIN_TEST_ABORTED_HOLDS";
        if std::env::var_os(CHILD).is_none() {
            let child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&child.stdout);
            assert!(child.status.success() && stdout.contains("1 passed"), "{stdout}");
            return;
        }
        abort_waits();
        let (mut backend, fake) = setup();
        let click = backend.mouse_click(10, 10, Left, 1, &[CTRL, SHIFT], 60_000);
        assert!(matches!(click, Err(Error::Aborted(_))), "{click:?}");
        assert_eq!(
            fake.take()[2..],
            [
                Key(CTRL, true),
                Key(SHIFT, true),
                Button(BTN_LEFT, true),
                Button(BTN_LEFT, false),
                Key(SHIFT, false),
                Key(CTRL, false),
            ]
        );
        let typed = backend.keyboard_type("aaa");
        assert!(matches!(typed, Err(Error::Aborted(_))), "{typed:?}");
        assert_eq!(fake.take(), [Key(KEY_A, true), Key(KEY_A, false)]);
        let tap = backend.touch_tap(5, 6, 60_000);
        assert!(matches!(tap, Err(Error::Aborted(_))), "{tap:?}");
        assert_eq!(fake.take(), [TouchDown(0, 5.0, 6.0), TouchUp(0)]);
        assert!(backend.held().is_empty());
    }

    // -- Paste chord ------------------------------------------------------

    #[test]
    fn paste_chord_depends_on_the_focused_class() {
        for (class, expected) in [
            (Some("org.kde.kate"), Some("ctrl+v")),
            (Some(""), Some("ctrl+v")),
            (Some("org.kde.konsole"), Some("ctrl+shift+v")),
            (Some("Alacritty"), Some("ctrl+shift+v")),
            (Some("xterm"), None),
            (Some("XTerm"), None),
            (Some("urxvt"), None),
            (Some("rxvt-unicode"), None),
            (Some("my-terminal-app"), None),
            (None, None),
        ] {
            assert_eq!(paste_chord(class), expected, "{class:?}");
        }
    }

    /// A session whose compositor is gone, so typing falls through to the clipboard route.
    fn session_without_compositor() -> SessionEnv {
        let display = ("WAYLAND_DISPLAY".into(), "/nonexistent/wayland-0".into());
        SessionEnv::new(BTreeMap::from([display]))
    }

    #[test]
    fn a_target_without_a_paste_chord_gets_no_input() {
        for class in [Some("xterm"), Some("rxvt-unicode"), None] {
            let (mut backend, fake) = setup();
            let route = backend.keyboard_type_unicode(
                "한글",
                &session_without_compositor(),
                &mut || class.map(str::to_owned),
                &mut |_, chord| panic!("{chord} for {class:?}"),
            );
            assert!(matches!(route, Ok(None)), "{class:?}: {route:?}");
            assert!(fake.take().is_empty());
        }
    }

    #[test]
    fn a_refused_paste_chord_ends_the_call_before_any_input() {
        let (mut backend, fake) = setup();
        backend.keyboard_key_down("shift").unwrap();
        fake.take();
        let mut chords = Vec::new();
        let refused = backend.keyboard_type_unicode(
            "한글",
            &session_without_compositor(),
            &mut || Some("org.kde.konsole".to_owned()),
            &mut |backend, chord| {
                chords.push(chord.to_owned());
                backend.check_chord("keyboard_type", chord)
            },
        );
        let error = refused.unwrap_err().to_string();
        assert!(error.contains("shift is held by keyboard_hold"), "{error}");
        assert_eq!(chords, ["ctrl+shift+v"]);
        assert!(fake.take().is_empty());
        assert_eq!(backend.held(), held(&[], &["shift"]));
    }
}
