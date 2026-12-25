//! The automation engine: one method per tool, independent of the MCP server and the CLI.
//!
//! Argument errors are decided before the session is consulted, so a caller without a
//! session still learns how to fix its call, and before anything is changed.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with};

use crate::a11y::{Accessibility, Reading};
use crate::clipboard;
use crate::dbus_call;
use crate::error::{Error, Result};
use crate::input::{EIS_DISCONNECTED_WARNING, InputBackend};
use crate::keymap::{Chord, check_typeable, modifier_keycodes};
use crate::kwin::{
    DesktopRefusal, GeometryReply, KWin, SetDesktopReply, select_one, select_windows,
    window_from_kwin,
};
use crate::models::{
    AccessibilityState, ActionBase, AppLaunchResult, AppLogResult, Capture, ClipboardText,
    ClipboardWriteResult, CloseConsent, CloseRefusal, DbusReply, DesktopList, Dispatch,
    ElementActResult, ElementAddress, ElementList, ElementWaitResult, Frame, HeldInput, HomeMode,
    InputBackendKind, KeyboardHoldPhase, KeyboardHoldResult, KeyboardPressResult,
    KeyboardTypeResult, PartialRect, PlaceApplied, PlaceBefore, Point, PointerClickResult,
    PointerDragResult, PointerHoldPhase, PointerHoldResult, PointerMoveResult, PointerScrollResult,
    Rect, Retention, ScreenSize, ScrollAxis, ScrollUnit, SessionInfo, SessionInfoResult,
    SessionKind, SessionStopResult, Target, ToolResult, TouchPinchResult, TouchSwipeResult,
    TouchTapResult, TypeMethod, UIElement, Wait, WaylandGlobals, Window, WindowCloseResult,
    WindowFocusResult, WindowList, WindowPlaceResult, WindowSelector,
};
use crate::process::{registry, temp_dir};
use crate::progress;
use crate::pyfmt::{bare_field, quoted_field, repr_str, text_echo};
use crate::schema::{
    AppLaunchParams, AppLogParams, Call, ClipboardWriteParams, DbusCallParams, ElementActParams,
    ElementQueryParams, Gate, KeyboardHoldParams, KeyboardPressParams, KeyboardTypeParams,
    PointerClickParams, PointerDragParams, PointerHoldParams, PointerMoveParams,
    PointerScrollParams, ScreenCaptureParams, SessionConnectParams, SessionStartParams,
    TouchPinchParams, TouchSwipeParams, TouchTapParams, WaylandListParams, WindowFocusParams,
    WindowPlaceParams,
};
use crate::screenshot::{capture_frame_burst, capture_screenshot, reframe, to_frame};
use crate::session::{Session, SessionConfig, SessionEnv, Stopped, accessibility_enabled};
use crate::wayland_globals;

pub const SESSION_RUNNING_TEXT: &str = "Session already running.\nCall session_stop first.";
/// How long a compositor may take to answer before it counts as busy, not as gone.
const COMPOSITOR_ANSWER: Duration = Duration::from_secs(2);
pub const NO_SESSION_TEXT: &str = "No session running.\n\
     Call session_start (virtual) or session_connect (live desktop).";
pub const NO_INPUT_TEXT: &str = "No input backend (KWin EIS unavailable); \
     install kwin-common or reconnect.\n\
     Call session_stop, then session_start or session_connect again.";
pub const NO_CLIPBOARD_TEXT: &str = "Clipboard not enabled.\n\
     Pass enable_clipboard=true to session_start, or use session_connect \
     (clipboard is always enabled for live sessions).";

/// The supervisor's startup warning when it could not activate the AT-SPI bus.
/// How long `window_place` waits for a requested frame to be committed.
const PLACE_SETTLE: Duration = Duration::from_millis(500);
/// How long an app gets to handle the last input before the session goes away.
const INPUT_SETTLE: Duration = Duration::from_millis(50);
const PLACE_POLL: Duration = Duration::from_millis(15);
/// The most contacts libeis 1.6 lets a device have down (`EIS_MAX_TOUCHES`); with one more KWin
/// closes the input connection.
const MAX_FINGERS: i64 = 16;
const A11Y_ACTIVATION_FAILED: &str =
    "AT-SPI bus activation failed, accessibility tools may be unavailable";

/// The one window a `window_close` selector names, as the consent prompt shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseTarget {
    pub window_id: String,
    pub app_id: String,
    pub caption: String,
    pub closeable: bool,
}

pub struct Engine {
    /// Bound of the long edge of every saved image in pixels; 0 keeps full resolution.
    screenshot_max_edge: i64,
    session: Option<Session>,
    input: Option<InputBackend>,
    a11y: Accessibility,
    clipboard_enabled: bool,
    // What session_start/session_connect decided, reported by session_info.
    retention: Retention,
    screen: Option<ScreenSize>,
    accessibility: AccessibilityState,
    session_warnings: Vec<String>,
    eis_lost: bool,
}

impl Engine {
    pub fn new(screenshot_max_edge: i64) -> Result<Self> {
        if screenshot_max_edge < 0 {
            return Err(Error::Invalid(format!(
                "screenshot_max_edge must be 0 or positive, got {screenshot_max_edge}"
            )));
        }
        Ok(Self {
            screenshot_max_edge,
            session: None,
            input: None,
            a11y: Accessibility::new(),
            clipboard_enabled: false,
            retention: Retention::default(),
            screen: None,
            accessibility: AccessibilityState::On,
            session_warnings: Vec::new(),
            eis_lost: false,
        })
    }

    /// Run one tool. `consent` is what the caller's consent step for `window_close`
    /// concluded, or `NotRequired` when there was none.
    pub fn execute(&mut self, call: Call, consent: CloseConsent) -> Result<ToolResult> {
        Ok(match call {
            Call::SessionStart(params) => ToolResult::SessionInfo(self.session_start(params)?),
            Call::SessionConnect(params) => ToolResult::SessionInfo(self.session_connect(params)?),
            Call::SessionStop(_) => ToolResult::SessionStopResult(self.session_stop()),
            Call::SessionInfo(_) => ToolResult::SessionInfoResult(self.session_info()),
            Call::AppLaunch(params) => ToolResult::AppLaunchResult(self.app_launch(params)?),
            Call::AppLog(params) => ToolResult::AppLogResult(self.app_log(params)?),
            Call::ScreenCapture(params) => ToolResult::Frame(self.screen_capture(params)?),
            Call::ElementQuery(params) => ToolResult::ElementList(self.element_query(params)?),
            Call::ElementAct(params) => ToolResult::ElementActResult(self.element_act(params)?),
            Call::WindowList(params) => ToolResult::WindowList(self.window_list(params.filter)?),
            Call::DesktopList(_) => ToolResult::DesktopList(self.desktop_list()?),
            Call::WindowFocus(params) => ToolResult::WindowFocusResult(self.window_focus(params)?),
            Call::WindowPlace(params) => ToolResult::WindowPlaceResult(self.window_place(params)?),
            Call::WindowClose(params) => ToolResult::WindowCloseResult(self.window_close(
                &params.window,
                params.capture.as_ref(),
                consent,
            )?),
            Call::PointerClick(params) => {
                ToolResult::PointerClickResult(self.pointer_click(params)?)
            }
            Call::PointerMove(params) => ToolResult::PointerMoveResult(self.pointer_move(params)?),
            Call::PointerScroll(params) => {
                ToolResult::PointerScrollResult(self.pointer_scroll(params)?)
            }
            Call::PointerDrag(params) => ToolResult::PointerDragResult(self.pointer_drag(params)?),
            Call::PointerHold(params) => ToolResult::PointerHoldResult(self.pointer_hold(params)?),
            Call::KeyboardPress(params) => {
                ToolResult::KeyboardPressResult(self.keyboard_press(params)?)
            }
            Call::KeyboardType(params) => {
                ToolResult::KeyboardTypeResult(self.keyboard_type(params)?)
            }
            Call::KeyboardHold(params) => {
                ToolResult::KeyboardHoldResult(self.keyboard_hold(params)?)
            }
            Call::TouchTap(params) => ToolResult::TouchTapResult(self.touch_tap(params)?),
            Call::TouchSwipe(params) => ToolResult::TouchSwipeResult(self.touch_swipe(params)?),
            Call::TouchPinch(params) => ToolResult::TouchPinchResult(self.touch_pinch(params)?),
            Call::ClipboardRead(_) => ToolResult::ClipboardText(self.clipboard_read()?),
            Call::ClipboardWrite(params) => {
                ToolResult::ClipboardWriteResult(self.clipboard_write(params)?)
            }
            Call::DbusCall(params) => ToolResult::DbusReply(self.dbus_call(params)?),
            Call::WaylandList(params) => ToolResult::WaylandGlobals(self.wayland_list(params)?),
        })
    }

    // -- Gates ---------------------------------------------------------------

    /// The check a front end makes before it runs a tool's body. The body checks again, after
    /// its arguments, and also refuses a session whose compositor has exited.
    pub fn gate(&mut self, gate: Gate) -> Result<()> {
        match gate {
            Gate::None => return Ok(()),
            Gate::NoSession => return self.require_no_session(),
            Gate::Session | Gate::Input | Gate::Clipboard => {}
        }
        if self.session.is_none() {
            return Err(Error::runtime(NO_SESSION_TEXT));
        }
        if gate == Gate::Input && self.input.is_none() {
            return Err(Error::runtime(NO_INPUT_TEXT));
        }
        if gate == Gate::Clipboard && !self.clipboard_enabled {
            return Err(Error::runtime(NO_CLIPBOARD_TEXT));
        }
        Ok(())
    }

    /// Whether a session exists and its compositor still runs.
    pub fn is_running(&mut self) -> bool {
        self.require_session().is_ok()
    }

    fn require_session(&mut self) -> Result<&mut Session> {
        self.session
            .as_mut()
            .and_then(|session| session.is_running().then_some(session))
            .ok_or_else(|| Error::runtime(NO_SESSION_TEXT))
    }

    /// Whether the current session keeps a new one from starting. A virtual one whose compositor
    /// is gone does not, although its supervisor may still be shutting the rest down.
    pub fn blocks_start(&mut self) -> bool {
        let Ok(session) = self.require_session() else { return false };
        session.kind() == SessionKind::Live
            || !clipboard::compositor_is_gone(&session.env(), COMPOSITOR_ANSWER)
    }

    fn require_no_session(&mut self) -> Result<()> {
        if self.blocks_start() {
            return Err(Error::runtime(SESSION_RUNNING_TEXT));
        }
        Ok(())
    }

    fn require_input(&mut self) -> Result<&mut InputBackend> {
        self.require_session()?;
        self.input.as_mut().ok_or_else(|| Error::runtime(NO_INPUT_TEXT))
    }

    fn require_clipboard(&mut self) -> Result<SessionEnv> {
        let env = self.require_session()?.env();
        if !self.clipboard_enabled {
            return Err(Error::runtime(NO_CLIPBOARD_TEXT));
        }
        Ok(env)
    }

    fn kwin(&mut self) -> Result<KWin> {
        Ok(KWin::new(&self.require_session()?.info().dbus_address))
    }

    // -- State for the front ends --------------------------------------------

    pub fn is_live(&self) -> bool {
        self.session.as_ref().is_some_and(|session| session.kind() == SessionKind::Live)
    }

    pub fn launched_pids(&mut self) -> Vec<i64> {
        let apps = self.session.as_mut().map(Session::apps).unwrap_or_default();
        apps.into_iter().map(|app| app.pid).collect()
    }

    pub fn screenshot_dir(&self) -> Option<PathBuf> {
        self.session.as_ref().map(|session| session.info().screenshot_dir.clone())
    }

    // -- Shared steps --------------------------------------------------------

    /// Turn targets into global points, resolving every element in one request.
    ///
    /// A `Point` passes through. An `ElementPoint` re-reads its element's live rect and aims
    /// at its centre plus `(dx, dy)`.
    fn resolve_targets<const N: usize>(
        &mut self,
        targets: [&Target; N],
    ) -> Result<[(Point, Option<UIElement>); N]> {
        let mut refs: Vec<String> = Vec::new();
        for target in targets {
            if let Target::Element(element) = target {
                self.a11y.check_ref(&element.r#ref)?;
                if !refs.contains(&element.r#ref) {
                    refs.push(element.r#ref.clone());
                }
            }
        }
        let elements = if refs.is_empty() {
            Vec::new()
        } else {
            let env = self.require_session()?.env();
            self.a11y.resolve(&env, &refs)?
        };
        let mut resolved = std::array::from_fn(|_| (Point { x: 0, y: 0 }, None));
        for (slot, target) in resolved.iter_mut().zip(targets) {
            *slot = aim(target, &elements)?;
        }
        Ok(resolved)
    }

    /// The frames `capture` asks for, taken after the action committed.
    ///
    /// A capture failure cannot undo the action, so it becomes a warning instead of an error
    /// that would invite a duplicate retry.
    fn capture(&mut self, capture: Option<&Capture>, warnings: &mut Vec<String>) -> Vec<Frame> {
        let Some(capture) = capture.filter(|capture| !capture.delays_ms.is_empty()) else {
            return Vec::new();
        };
        self.capture_frames(capture).unwrap_or_else(|error| {
            warnings.push(format!("frame capture failed after the action: {error}"));
            Vec::new()
        })
    }

    fn capture_frames(&mut self, capture: &Capture) -> Result<Vec<Frame>> {
        let max_edge = capture.max_edge.unwrap_or(self.screenshot_max_edge);
        let info = self.require_session()?.info();
        capture_frame_burst(
            info,
            &capture.delays_ms,
            capture.include_cursor,
            capture.region,
            max_edge,
        )?
        .into_iter()
        .map(|(delay_ms, path, mapping)| to_frame(&path, &mapping, Some(delay_ms)))
        .collect()
    }

    /// Dispatch pending EIS events; the warnings name held input KWin dropped.
    fn revalidate(&mut self) -> Vec<String> {
        let warnings = self.input.as_mut().map(InputBackend::revalidate).unwrap_or_default();
        if warnings.iter().any(|warning| warning == EIS_DISCONNECTED_WARNING) {
            self.eis_lost = true;
        }
        warnings
    }

    /// Gate an input tool and revalidate held state before it sends anything.
    fn input_prologue(&mut self) -> Result<Vec<String>> {
        self.require_input()?;
        Ok(self.revalidate())
    }

    /// Capture frames, then report held input as it is after the action.
    fn input_epilogue(
        &mut self,
        tool: &str,
        at: Option<Point>,
        element: Option<UIElement>,
        mut warnings: Vec<String>,
        capture: Option<&Capture>,
    ) -> ActionBase {
        let frames = self.capture(capture, &mut warnings);
        warnings.extend(self.revalidate());
        let held = self.held();
        ActionBase { tool: tool.to_owned(), at, element, frames, held, warnings }
    }

    fn held(&self) -> HeldInput {
        self.input.as_ref().map(InputBackend::held).unwrap_or_default()
    }

    // -- Session -------------------------------------------------------------

    /// Start an isolated virtual KWin Wayland session (one at a time).
    fn session_start(&mut self, params: SessionStartParams) -> Result<SessionInfo> {
        const TOTAL_STEPS: f64 = 4.0;
        check_session_start(&params)?;
        self.require_no_session()?;
        // Whatever an earlier session that crashed left behind is bound to that session's bus.
        let leftovers = self.reset_session_state();

        let SessionStartParams {
            screen_width,
            screen_height,
            enable_clipboard,
            home,
            retention,
            output_count,
        } = params;
        let config = SessionConfig {
            screen_width,
            screen_height,
            enable_clipboard,
            home,
            retention,
            output_count,
            ..SessionConfig::default()
        };
        // Nothing after this step can fail, so a failed start leaves no session behind.
        let session = Session::start_virtual(config, TOTAL_STEPS)?;
        let dbus_address = session.info().dbus_address.clone();
        let mut warnings = leftovers;
        warnings.extend_from_slice(&session.info().startup_warnings);
        self.session = Some(session);
        self.clipboard_enabled = enable_clipboard;
        self.retention = retention;
        // Virtual sessions pin KWin's keymap to US.
        self.connect_input(&dbus_address, true, &mut warnings);
        // The supervisor switches IsEnabled on; report what the bus actually says, so a failed
        // switch is not claimed as "on" (its own warning is already in the startup warnings).
        self.accessibility = if warnings.iter().any(|w| w.contains(A11Y_ACTIVATION_FAILED)) {
            AccessibilityState::Unavailable
        } else {
            match accessibility_enabled(&dbus_address) {
                Ok(true) => AccessibilityState::On,
                Ok(false) => AccessibilityState::Off,
                Err(error) => {
                    warnings.push(format!("org.a11y.Status unavailable ({error})"));
                    AccessibilityState::Unavailable
                }
            }
        };
        self.screen = if output_count == 1 {
            Some(ScreenSize { width: screen_width, height: screen_height })
        } else {
            workspace_screen_size(&dbus_address, &mut warnings)
        };
        self.session_warnings = warnings;
        progress::report(TOTAL_STEPS, Some(TOTAL_STEPS), Some("Input backend ready"));
        self.describe_session()
    }

    fn connect_input(&mut self, dbus_address: &str, us_layout: bool, warnings: &mut Vec<String>) {
        match InputBackend::new(dbus_address, us_layout) {
            Ok(input) => self.input = Some(input),
            Err(error) => warnings.push(format!("No input backend available ({error})")),
        }
    }

    /// Attach to an already running KWin session (the real desktop or a container).
    fn session_connect(&mut self, params: SessionConnectParams) -> Result<SessionInfo> {
        let SessionConnectParams { dbus_address, wayland_display, enable_accessibility, retention } =
            params;
        if retention.home {
            return Err(Error::invalid(
                "retention.home is not available on session_connect: live sessions use \
                 the host HOME.\nDrop retention.home.",
            ));
        }
        self.require_no_session()?;

        let dbus_address = or_env(dbus_address, "DBUS_SESSION_BUS_ADDRESS").ok_or_else(|| {
            Error::runtime(
                "No D-Bus address available. Provide dbus_address parameter \
                 or ensure $DBUS_SESSION_BUS_ADDRESS is set.",
            )
        })?;
        let wayland_display = or_env(wayland_display, "WAYLAND_DISPLAY").ok_or_else(|| {
            Error::runtime(
                "No Wayland display available. Provide wayland_display parameter \
                 or ensure $WAYLAND_DISPLAY is set.",
            )
        })?;
        dbus_call::require_service(&dbus_address, "org.kde.KWin").map_err(|error| {
            Error::Runtime(format!("Cannot reach KWin on D-Bus ({dbus_address}): {error}"))
        })?;
        progress::report(1.0, Some(3.0), Some("KWin reachable on D-Bus"));
        check_wayland_display(&wayland_display).map_err(|why| {
            Error::Runtime(format!("Cannot reach Wayland display ({wayland_display}): {why}"))
        })?;
        progress::report(2.0, Some(3.0), Some("Wayland display reachable"));
        // Only now: a failed attempt leaves a crashed session to session_stop.
        let leftovers = self.reset_session_state();

        let screenshot_dir = tempfile::Builder::new()
            .prefix("agent-kwin-screenshots-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(temp_dir()?)?;
        // Record the removable screenshot dir so the exit path (when it cannot run
        // session_stop) mirrors session_stop's retention semantics: a retained dir is the
        // caller's to keep, so it is not recorded.
        if !retention.artifacts {
            registry().register_temp_dir(screenshot_dir.path())?;
        }
        let mut session = Session::connect_live(
            dbus_address.clone(),
            wayland_display,
            screenshot_dir.keep(),
            retention,
        );
        let mut warnings = leftovers;
        self.connect_input(&dbus_address, false, &mut warnings);
        self.accessibility =
            live_accessibility(&mut session, &dbus_address, enable_accessibility, &mut warnings);
        self.session = Some(session);
        self.retention = retention;
        self.clipboard_enabled = true;
        self.screen = workspace_screen_size(&dbus_address, &mut warnings);
        self.session_warnings = warnings;
        progress::report(3.0, Some(3.0), Some("Input backend ready"));
        self.describe_session()
    }

    /// The current session as session_start, session_connect and session_info report it.
    fn describe_session(&mut self) -> Result<SessionInfo> {
        let session = self.require_session()?;
        let kind = session.kind();
        let info = session.info();
        let wayland_socket = info.wayland_socket.clone();
        let dbus_address = info.dbus_address.clone();
        let home_dir = info.home_dir.as_deref().map(path_text);
        let artifacts_dir = path_text(&info.screenshot_dir);
        let loss = session.loss();
        let mut warnings = self.session_warnings.clone();
        warnings.extend(loss.map(str::to_owned));
        let has_input = self.input.is_some() && !self.eis_lost;
        Ok(SessionInfo {
            kind,
            wayland_socket,
            dbus_address,
            screen: self.screen,
            home_dir,
            retention: self.retention,
            artifacts_dir,
            input_backend: has_input.then_some(InputBackendKind::Eis),
            clipboard: self.clipboard_enabled,
            accessibility: self.accessibility,
            warnings,
        })
    }

    /// Returns a warning for each temporary path that could not be removed.
    fn reset_session_state(&mut self) -> Vec<String> {
        self.a11y.reset();
        // A session that died on its own is still here, with its files and its apps.
        let leftovers =
            self.session.take().map(|mut session| session.stop().warnings).unwrap_or_default();
        self.input = None;
        self.clipboard_enabled = false;
        self.retention = Retention::default();
        self.screen = None;
        self.accessibility = AccessibilityState::On;
        self.session_warnings = Vec::new();
        self.eis_lost = false;
        leftovers
    }

    /// End the current session, releasing held input. Idempotent.
    pub fn session_stop(&mut self) -> SessionStopResult {
        let mut warnings = self.revalidate();
        let Some(mut session) = self.session.take() else {
            return SessionStopResult {
                stopped: false,
                kind: None,
                kept: Default::default(),
                released: HeldInput::default(),
                warnings: Vec::new(),
            };
        };
        let mut released = HeldInput::default();
        if let Some(input) = &mut self.input {
            // revalidate() reports the loss once; the stop still states it.
            if self.eis_lost && !warnings.iter().any(|w| w == EIS_DISCONNECTED_WARNING) {
                warnings.push(EIS_DISCONNECTED_WARNING.to_owned());
            }
            released = input.release_all();
            input.close();
            // GTK 3 crashes when the last accessibility client leaves while it is still handling
            // the events just sent.
            thread::sleep(INPUT_SETTLE);
        }
        // The accessibility client is bound to this session's bus; drop it before the bus goes.
        self.a11y.reset();
        let kind = session.kind();
        let Stopped { kept, warnings: leftovers } = session.stop();
        warnings.extend(leftovers);
        self.reset_session_state();
        SessionStopResult { stopped: true, kind: Some(kind), kept, released, warnings }
    }

    /// The current session (or none), its backends, launched apps and held input.
    fn session_info(&mut self) -> SessionInfoResult {
        let Ok(session) = self.require_session() else {
            return SessionInfoResult::default();
        };
        let apps = session.apps();
        let warnings = self.revalidate();
        let held = self.held();
        SessionInfoResult { session: self.describe_session().ok(), apps, held, warnings }
    }

    // -- Apps ----------------------------------------------------------------

    /// Launch a program in the session (shell-style split, no shell); output goes to a log.
    fn app_launch(&mut self, params: AppLaunchParams) -> Result<AppLaunchResult> {
        let AppLaunchParams { command, env } = params;
        let env = env.unwrap_or_default();
        let argv = split_command(&command, "command")?;
        check_env(&env)?;
        let session = self.require_session()?;
        let app = session.launch_app(&argv, &env).map_err(|error| match error {
            Error::Runtime(why) => Error::Runtime(format!(
                "Failed to launch {}: {why}\n\
                 The session is still running; call session_stop to roll back.",
                repr_str(&command)
            )),
            other => other,
        })?;
        Ok(AppLaunchResult {
            pid: app.pid,
            command,
            log_path: path_text(&app.log_path),
            log_uri: format!("kwin://apps/{}/log", app.pid),
        })
    }

    /// The tail of the captured stdout/stderr of a launched app (0 = whole log).
    fn app_log(&mut self, params: AppLogParams) -> Result<AppLogResult> {
        let AppLogParams { pid, last_n_lines } = params;
        if last_n_lines < 0 {
            return Err(Error::Invalid(format!(
                "last_n_lines must be 0 (all) or a positive integer, got {last_n_lines}"
            )));
        }
        self.require_session()?.read_app_log(pid, last_n_lines)
    }

    // -- Screen and elements -------------------------------------------------

    /// Capture the workspace, or a rectangle of it, with its coordinate mapping.
    fn screen_capture(&mut self, params: ScreenCaptureParams) -> Result<Frame> {
        let ScreenCaptureParams { region, max_edge, include_cursor } = params;
        let max_edge = max_edge.unwrap_or(self.screenshot_max_edge);
        if max_edge < 0 {
            return Err(Error::Invalid(format!("max_edge must be 0 or positive, got {max_edge}")));
        }
        let info = self.require_session()?.info();
        let (path, captured) = capture_screenshot(info, include_cursor)?;
        let mapping = reframe(&path, &captured, region, max_edge).inspect_err(|_| {
            // The caller gets no path for this capture, so do not leave it behind.
            let _ = fs::remove_file(&path);
        })?;
        to_frame(&path, &mapping, None)
    }

    /// AT-SPI2 elements matching the locator, in pre-order; with `wait`, poll first.
    fn element_query(&mut self, params: ElementQueryParams) -> Result<ElementList> {
        let ElementQueryParams { locator, max_depth, wait } = params;
        let env = self.require_session()?.env();
        let max_depth = max_depth.unwrap_or_else(|| locator.default_max_depth());
        let (reading, wait) = match wait {
            None => (self.a11y.query(&env, &locator, max_depth)?, None),
            Some(Wait { until, timeout_ms, poll_interval_ms }) => {
                let (reading, satisfied, elapsed_ms) = self.a11y.wait(
                    &env,
                    &locator,
                    max_depth,
                    until,
                    timeout_ms,
                    poll_interval_ms,
                )?;
                (reading, Some(ElementWaitResult { until, timeout_ms, satisfied, elapsed_ms }))
            }
        };
        let Reading { elements, warnings, unanswered, depth_limit } = reading;
        Ok(ElementList { locator, elements, wait, warnings, unanswered, depth_limit })
    }

    /// Invoke a named AT-SPI action on exactly one element.
    ///
    /// Refusals are errors. A matched action whose dispatch the application did not confirm
    /// is reported as sent, since it may have run.
    fn element_act(&mut self, params: ElementActParams) -> Result<ElementActResult> {
        let ElementActParams { element, action, capture } = params;
        let actions = action_names(&action)?;
        if let ElementAddress::Strict(address) = &element
            && !address.strict.names_elements()
        {
            return Err(Error::invalid(
                "element_act needs a locator that names the element.\n\
                 Add query, role or states to strict, or pass a ref from element_query.",
            ));
        }
        let env = self.require_session()?.env();
        if let ElementAddress::Ref(address) = &element {
            self.a11y.check_ref(&address.r#ref)?;
        }
        let invoked = self.a11y.invoke(&env, &element, &actions)?;
        let base = self.input_epilogue("element_act", None, None, Vec::new(), capture.as_ref());
        Ok(ElementActResult {
            base: ActionBase { element: Some(invoked.element), ..base },
            action: invoked.action,
            dispatch: match invoked.error {
                Some(_) => Dispatch::SentUnconfirmed,
                None => Dispatch::Confirmed,
            },
            dispatch_error: invoked.error,
        })
    }

    // -- Windows and desktops ------------------------------------------------

    fn window_list(&mut self, filter: Option<WindowSelector>) -> Result<WindowList> {
        let windows = select_windows(list_windows(&self.kwin()?)?, filter.as_ref())?;
        Ok(WindowList { filter, windows })
    }

    fn desktop_list(&mut self) -> Result<DesktopList> {
        let reply = self
            .kwin()?
            .desktops(None)
            .map_err(|error| Error::Runtime(format!("Virtual desktops unavailable: {error}")))?;
        Ok(DesktopList { desktops: reply.desktops, current_desktop_id: Some(reply.current) })
    }

    /// Raise and activate exactly one window, then read it back.
    fn window_focus(&mut self, params: WindowFocusParams) -> Result<WindowFocusResult> {
        let WindowFocusParams { window, capture } = params;
        check_selector(&window)?;
        let kwin = self.kwin()?;
        let window_id = select_one(list_windows(&kwin)?, &window)?.id;
        kwin.activate(&window_id).map_err(|error| {
            Error::Runtime(format!("Failed to focus {}: {error}", repr_str(&window_id)))
        })?;
        let (window, observation_error) = observe_window(&kwin, &window_id);
        let mut warnings = Vec::new();
        let frames = self.capture(capture.as_ref(), &mut warnings);
        Ok(WindowFocusResult { window_id, window, observation_error, frames, warnings })
    }

    /// Set the frame and/or virtual desktop of exactly one window, then read it back.
    ///
    /// A desktop move KWin would carry over to related windows is refused before anything is
    /// assigned. The readback is post-action compositor state, not proof that every requested
    /// field was applied.
    fn window_place(&mut self, params: WindowPlaceParams) -> Result<WindowPlaceResult> {
        let WindowPlaceParams { window, frame, desktop, capture } = params;
        let requested = requested_fields(frame.as_ref(), desktop.as_deref())?;
        check_selector(&window)?;
        let kwin = self.kwin()?;
        let target = select_one(list_windows(&kwin)?, &window)?;
        let window_id = target.id;
        let mut before = PlaceBefore {
            app_id: target.app_id,
            caption: target.caption,
            frame: target.frame,
            desktops: target.desktops,
            on_all_desktops: target.on_all_desktops,
            moveable: target.moveable,
            resizeable: target.resizeable,
        };
        let mut current_desktop_before = None;
        if let Some(desktop) = &desktop {
            // Every desktop refusal must leave the window untouched, so the checks run before
            // the frame changes; the assignment itself comes last.
            set_desktop(&kwin, &window_id, desktop, true)?;
        }
        if let Some(frame) = &frame {
            // KWin does not apply frameGeometry to a window on a non-current (hidden) desktop,
            // so the frame is set before the desktop move.
            let reply = kwin
                .set_geometry(&window_id, frame.x, frame.y, frame.width, frame.height)
                .map_err(|error| {
                    let id = repr_str(&window_id);
                    Error::Runtime(format!("Failed to set geometry for {id}: {error}"))
                })?;
            check_geometry_reply(&window_id, frame, &reply)?;
            if let Some(values) = reply.before {
                before.frame = rect_from(values);
            }
            before.app_id = reply.app.unwrap_or(before.app_id);
            before.caption = reply.caption.unwrap_or(before.caption);
            before.moveable = reply.moveable.unwrap_or(before.moveable);
            before.resizeable = reply.resizeable.unwrap_or(before.resizeable);
        }
        if let Some(desktop) = &desktop {
            let assigned = set_desktop(&kwin, &window_id, desktop, false)?;
            before.desktops = assigned.before.unwrap_or(before.desktops);
            before.on_all_desktops =
                assigned.before_on_all_desktops.unwrap_or(before.on_all_desktops);
            current_desktop_before = Some(assigned.current);
        }
        // KWin commits frameGeometry changes only after the client has redrawn, so the
        // post-action state is read until it matches the request. A client may also round or
        // refuse the size; then the last state read is the answer.
        let deadline = Instant::now() + PLACE_SETTLE;
        let (window, observation_error, applied, pending) = loop {
            let (window, error) = observe_window(&kwin, &window_id);
            let (applied, pending) =
                placement_outcome(&requested, desktop.as_deref(), window.as_ref(), error.is_some());
            let settled = window.is_none() || pending.is_empty();
            if settled || Instant::now() >= deadline {
                break (window, error, applied, pending);
            }
            thread::sleep(PLACE_POLL);
        };
        let current_desktop_after = desktop
            .as_ref()
            .and_then(|_| kwin.desktops(Some(&window_id)).ok())
            .map(|readback| readback.current);
        let mut warnings = Vec::new();
        let frames = self.capture(capture.as_ref(), &mut warnings);
        Ok(WindowPlaceResult {
            window_id,
            requested_frame: frame,
            requested_desktop: desktop,
            window,
            observation_error,
            before,
            applied,
            pending,
            current_desktop_before,
            current_desktop_after,
            frames,
            warnings,
        })
    }

    /// The one window the selector names, or None when an id-only selector matches nothing.
    /// Other selectors that match no window or several are errors, as for every mutator.
    pub fn close_target(&mut self, window: &WindowSelector) -> Result<Option<CloseTarget>> {
        check_selector(window)?;
        let windows = list_windows(&self.kwin()?)?;
        let id_only = WindowSelector { id: None, ..window.clone() }.is_empty();
        let target = match &window.id {
            Some(id) if id_only => windows.into_iter().find(|window| window.id == *id),
            _ => Some(select_one(windows, window)?),
        };
        Ok(target.map(|Window { id, app_id, caption, closeable, .. }| CloseTarget {
            window_id: id,
            app_id,
            caption,
            closeable,
        }))
    }

    /// Ask exactly one window to close (the app may refuse), honouring the consent outcome.
    ///
    /// The session kind is checked here again: a live session needs `Accepted`, so a session
    /// that turned live after the caller decided no consent was needed refuses. The window is
    /// resolved again too, so one that vanished meanwhile is reported, not closed.
    fn window_close(
        &mut self,
        window: &WindowSelector,
        capture: Option<&Capture>,
        consent: CloseConsent,
    ) -> Result<WindowCloseResult> {
        check_selector(window)?;
        self.require_session()?;
        let consent = effective_consent(self.is_live(), consent);
        let Some(target) = self.close_target(window)? else {
            return Ok(no_such_window(window.id.clone().unwrap_or_default()));
        };
        let refusal = if !target.closeable {
            Some(CloseRefusal::NotCloseable)
        } else if !matches!(consent, CloseConsent::NotRequired | CloseConsent::Accepted) {
            Some(CloseRefusal::NoConsent)
        } else {
            None
        };
        let mut result = WindowCloseResult {
            window_id: target.window_id,
            app_id: Some(target.app_id),
            caption: Some(target.caption),
            requested: false,
            consent: Some(consent),
            refusal,
            frames: Vec::new(),
            warnings: Vec::new(),
        };
        if refusal.is_some() {
            return Ok(result);
        }
        let reply = self.kwin()?.close(&result.window_id).map_err(|error| {
            let id = repr_str(&result.window_id);
            Error::Runtime(format!("Failed to close window {id}: {error}"))
        })?;
        if !reply.found {
            return Ok(no_such_window(result.window_id));
        }
        result.app_id = reply.app.or(result.app_id);
        result.caption = reply.caption.or(result.caption);
        if reply.closeable != Some(true) {
            result.refusal = Some(CloseRefusal::NotCloseable);
            return Ok(result);
        }
        result.requested = true;
        result.frames = self.capture(capture, &mut result.warnings);
        Ok(result)
    }

    // -- Pointer -------------------------------------------------------------

    fn pointer_click(&mut self, params: PointerClickParams) -> Result<PointerClickResult> {
        let PointerClickParams { target, button, count, modifiers, hold_ms, capture } = params;
        let modifiers = modifiers.filter(|chord| !chord.is_empty());
        if !(1..=3).contains(&count) {
            return Err(Error::Invalid(format!("count must be 1, 2 or 3, got {count}.")));
        }
        let modifier_codes = modifier_keycodes(modifiers.as_deref())?;
        let mut warnings = self.input_prologue()?;
        let [(point, element)] = self.resolve_targets([&target])?;
        let input = self.require_input()?;
        let modifier_keys = input.modifier_keys(&modifier_codes)?;
        input.check_not_held("pointer_click", &[button], &modifier_keys)?;
        warnings.extend(input.moved_while_held(Some(button)));
        input.mouse_click(point.x, point.y, button, count, &modifier_keys, hold_ms)?;
        Ok(PointerClickResult {
            action: self.input_epilogue(
                "pointer_click",
                Some(point),
                element,
                warnings,
                capture.as_ref(),
            ),
            button,
            count,
            modifiers,
            hold_ms,
        })
    }

    fn pointer_move(&mut self, params: PointerMoveParams) -> Result<PointerMoveResult> {
        let PointerMoveParams { target, capture } = params;
        let warnings = self.input_prologue()?;
        let [(point, element)] = self.resolve_targets([&target])?;
        let input = self.require_input()?;
        input.check_move_allowed()?;
        input.mouse_move(point.x, point.y)?;
        Ok(PointerMoveResult {
            action: self.input_epilogue(
                "pointer_move",
                Some(point),
                element,
                warnings,
                capture.as_ref(),
            ),
        })
    }

    /// Move to a target and scroll the wheel (positive delta = down/right).
    fn pointer_scroll(&mut self, params: PointerScrollParams) -> Result<PointerScrollResult> {
        let PointerScrollParams { target, delta, axis, unit, steps, capture } = params;
        let steps = steps.max(1);
        let mut warnings = self.input_prologue()?;
        let [(point, element)] = self.resolve_targets([&target])?;
        let input = self.require_input()?;
        warnings.extend(input.moved_while_held(None));
        let horizontal = axis == ScrollAxis::Horizontal;
        let discrete = unit == ScrollUnit::Detent;
        input.mouse_scroll(point.x, point.y, delta, horizontal, discrete, steps)?;
        Ok(PointerScrollResult {
            action: self.input_epilogue(
                "pointer_scroll",
                Some(point),
                element,
                warnings,
                capture.as_ref(),
            ),
            delta,
            axis,
            unit,
            steps,
        })
    }

    /// Press a button at one target, move through waypoints, release at another.
    fn pointer_drag(&mut self, params: PointerDragParams) -> Result<PointerDragResult> {
        let PointerDragParams { from, to, button, modifiers, waypoints, dwell_ms, capture } =
            params;
        let modifiers = modifiers.filter(|chord| !chord.is_empty());
        let modifier_codes = modifier_keycodes(modifiers.as_deref())?;
        let waypoints: Vec<(i64, i64, i64)> =
            waypoints.unwrap_or_default().iter().map(|w| (w.x, w.y, w.dwell_ms)).collect();
        let mut warnings = self.input_prologue()?;
        let [(start, _), (end, element)] = self.resolve_targets([&from, &to])?;
        let input = self.require_input()?;
        let modifier_keys = input.modifier_keys(&modifier_codes)?;
        input.check_not_held("pointer_drag", &[button], &modifier_keys)?;
        warnings.extend(input.moved_while_held(Some(button)));
        input.mouse_drag(
            start.x,
            start.y,
            end.x,
            end.y,
            button,
            &modifier_keys,
            &waypoints,
            dwell_ms,
        )?;
        Ok(PointerDragResult {
            action: self.input_epilogue(
                "pointer_drag",
                Some(end),
                element,
                warnings,
                capture.as_ref(),
            ),
            start,
            button,
            modifiers,
            waypoints: waypoints.len() as i64,
            dwell_ms,
        })
    }

    /// Press, move or release one mouse button across calls; each phase moves to the target.
    fn pointer_hold(&mut self, params: PointerHoldParams) -> Result<PointerHoldResult> {
        let PointerHoldParams { phase, target, button, capture } = params;
        let warnings = self.input_prologue()?;
        let [(point, element)] = self.resolve_targets([&target])?;
        let input = self.require_input()?;
        let changed = match phase {
            PointerHoldPhase::Press => input.mouse_button_down(point.x, point.y, button)?,
            PointerHoldPhase::Move => {
                input.mouse_hold_move(point.x, point.y, button)?;
                false
            }
            PointerHoldPhase::Release => input.mouse_button_up(point.x, point.y, button)?,
        };
        Ok(PointerHoldResult {
            action: self.input_epilogue(
                "pointer_hold",
                Some(point),
                element,
                warnings,
                capture.as_ref(),
            ),
            phase,
            button,
            changed,
        })
    }

    // -- Keyboard ------------------------------------------------------------

    /// Press and release one key or chord, e.g. `Return` or `ctrl+shift+t`.
    fn keyboard_press(&mut self, params: KeyboardPressParams) -> Result<KeyboardPressResult> {
        let KeyboardPressParams { keys, capture } = params;
        Chord::parse(&keys)?;
        let warnings = self.input_prologue()?;
        let input = self.require_input()?;
        input.keyboard_key("keyboard_press", &keys)?;
        Ok(KeyboardPressResult {
            action: self.input_epilogue("keyboard_press", None, None, warnings, capture.as_ref()),
            keys,
        })
    }

    /// Insert text at the keyboard focus: key events on the active keyboard layout, or Unicode text.
    fn keyboard_type(&mut self, params: KeyboardTypeParams) -> Result<KeyboardTypeResult> {
        let KeyboardTypeParams { text, method, capture } = params;
        match method {
            TypeMethod::Keys => check_typeable(&text)?,
            TypeMethod::Unicode if text.contains('\0') => {
                return Err(Error::invalid("text must not contain NUL characters"));
            }
            TypeMethod::Unicode => {}
        }
        let warnings = self.input_prologue()?;
        let route = match method {
            TypeMethod::Keys => {
                let input = self.require_input()?;
                input.keyboard_type(&text)?;
                "keys".to_owned()
            }
            // Nothing to insert: the paste route would still send the chord.
            TypeMethod::Unicode if text.is_empty() => "wtype".to_owned(),
            TypeMethod::Unicode => self.type_unicode(&text)?,
        };
        Ok(KeyboardTypeResult {
            action: self.input_epilogue("keyboard_type", None, None, warnings, capture.as_ref()),
            method,
            route,
            chars: text.chars().count() as i64,
            echo: text_echo(&text),
        })
    }

    fn type_unicode(&mut self, text: &str) -> Result<String> {
        let kwin = self.kwin()?;
        let env = self.require_session()?.env();
        // The paste chord depends on the focused app: an unbound Ctrl+V in a terminal reaches
        // the pty as ^V and alters the next keystroke. A callable keeps the query off the
        // virtual-keyboard route.
        let mut focused_class = || kwin.active_class().ok();
        let mut before_paste =
            |input: &mut InputBackend, chord: &str| input.check_chord("keyboard_type", chord);
        let input = self.require_input()?;
        input
            .keyboard_type_unicode(text, &env, &mut focused_class, &mut before_paste)?
            .map(|route| route.render())
            .ok_or_else(|| Error::Runtime(format!("Failed to type unicode: {}", text_echo(text))))
    }

    /// Press or release one key or chord across calls (modifiers first on press).
    fn keyboard_hold(&mut self, params: KeyboardHoldParams) -> Result<KeyboardHoldResult> {
        let KeyboardHoldParams { phase, keys, capture } = params;
        Chord::parse(&keys)?;
        let warnings = self.input_prologue()?;
        let input = self.require_input()?;
        let changed = match phase {
            KeyboardHoldPhase::Press => input.keyboard_key_down(&keys)?,
            KeyboardHoldPhase::Release => input.keyboard_key_up(&keys)?,
        };
        Ok(KeyboardHoldResult {
            action: self.input_epilogue("keyboard_hold", None, None, warnings, capture.as_ref()),
            phase,
            keys,
            changed,
        })
    }

    // -- Touch ---------------------------------------------------------------

    /// Tap a target with one touch contact (does not move the pointer).
    fn touch_tap(&mut self, params: TouchTapParams) -> Result<TouchTapResult> {
        let TouchTapParams { target, hold_ms, capture } = params;
        let warnings = self.input_prologue()?;
        let [(point, element)] = self.resolve_targets([&target])?;
        self.require_input()?.touch_tap(point.x, point.y, hold_ms)?;
        Ok(TouchTapResult {
            action: self.input_epilogue(
                "touch_tap",
                Some(point),
                element,
                warnings,
                capture.as_ref(),
            ),
            hold_ms,
        })
    }

    /// Swipe with N parallel contacts from one target to another.
    fn touch_swipe(&mut self, params: TouchSwipeParams) -> Result<TouchSwipeResult> {
        let TouchSwipeParams { from, to, fingers, duration_ms, capture } = params;
        if fingers < 1 {
            return Err(Error::Invalid(format!(
                "touch_swipe fingers must be at least 1, got {fingers}"
            )));
        }
        if fingers > MAX_FINGERS {
            return Err(Error::Invalid(format!(
                "touch_swipe fingers must be at most {MAX_FINGERS}, got {fingers}"
            )));
        }
        let warnings = self.input_prologue()?;
        let [(start, _), (end, element)] = self.resolve_targets([&from, &to])?;
        let input = self.require_input()?;
        if fingers == 1 {
            input.touch_swipe(start.x, start.y, end.x, end.y, duration_ms)?;
        } else {
            input.touch_multi_swipe(start.x, start.y, end.x, end.y, fingers, duration_ms)?;
        }
        Ok(TouchSwipeResult {
            action: self.input_epilogue(
                "touch_swipe",
                Some(end),
                element,
                warnings,
                capture.as_ref(),
            ),
            start,
            fingers,
            duration_ms,
        })
    }

    /// Move two contacts symmetrically toward or away from a centre.
    fn touch_pinch(&mut self, params: TouchPinchParams) -> Result<TouchPinchResult> {
        let TouchPinchParams { center, start_distance, end_distance, duration_ms, capture } =
            params;
        let warnings = self.input_prologue()?;
        let [(point, element)] = self.resolve_targets([&center])?;
        self.require_input()?.touch_pinch(
            point.x,
            point.y,
            start_distance,
            end_distance,
            duration_ms,
        )?;
        Ok(TouchPinchResult {
            action: self.input_epilogue(
                "touch_pinch",
                Some(point),
                element,
                warnings,
                capture.as_ref(),
            ),
            start_distance,
            end_distance,
            duration_ms,
        })
    }

    // -- Clipboard -----------------------------------------------------------

    fn clipboard_read(&mut self) -> Result<ClipboardText> {
        let env = self.require_clipboard()?;
        Ok(ClipboardText { text: clipboard::read_text(&env)? })
    }

    fn clipboard_write(&mut self, params: ClipboardWriteParams) -> Result<ClipboardWriteResult> {
        let ClipboardWriteParams { text } = params;
        let env = self.require_clipboard()?;
        clipboard::write_text(&env, &text)?;
        Ok(ClipboardWriteResult { length: text.chars().count() as i64, echo: text_echo(&text) })
    }

    // -- Escape hatches ------------------------------------------------------

    fn dbus_call(&mut self, params: DbusCallParams) -> Result<DbusReply> {
        let DbusCallParams { service, path, interface, method, args } = params;
        let address = &self.require_session()?.info().dbus_address;
        dbus_call::call(address, &service, &path, &interface, &method, &args.unwrap_or_default())
    }

    fn wayland_list(&mut self, params: WaylandListParams) -> Result<WaylandGlobals> {
        let env = self.require_session()?.env();
        wayland_globals::list(&env, &params.filter)
    }
}

// -- Arguments ---------------------------------------------------------------

fn check_session_start(params: &SessionStartParams) -> Result<()> {
    for (name, value) in [
        ("screen_width", params.screen_width),
        ("screen_height", params.screen_height),
        ("output_count", params.output_count),
    ] {
        if value <= 0 {
            return Err(Error::Invalid(format!("{name} must be a positive integer, got {value}")));
        }
    }
    if params.retention.home && params.home == HomeMode::Host {
        return Err(Error::invalid(
            "retention.home=true needs home='isolated'.\n\
             Pass home='isolated', or drop retention.home.",
        ));
    }
    Ok(())
}

/// Split a shell-style command line exactly like Python's `shlex.split`, rejecting empty and
/// malformed ones. `field` names the argument in the error.
///
/// The `shlex` crate differs: it starts comments at `#` and unescapes `$` and backquotes
/// inside double quotes.
fn split_command(text: &str, field: &str) -> Result<Vec<String>> {
    let invalid = |why: &str| Error::Invalid(format!("Invalid {field}: {why}"));
    if text.contains('\0') {
        return Err(invalid("it contains a NUL byte"));
    }
    let mut argv = Vec::new();
    // None between words, so that a quoted empty word still counts as one.
    let mut word: Option<String> = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\r' | '\n' => argv.extend(word.take()),
            '\\' => {
                let escaped = chars.next().ok_or_else(|| invalid("No escaped character"))?;
                word.get_or_insert_default().push(escaped);
            }
            '\'' | '"' => {
                let word = word.get_or_insert_default();
                loop {
                    match chars.next().ok_or_else(|| invalid("No closing quotation"))? {
                        end if end == c => break,
                        '\\' if c == '"' => {
                            let escaped =
                                chars.next().ok_or_else(|| invalid("No escaped character"))?;
                            if !matches!(escaped, '"' | '\\') {
                                word.push('\\');
                            }
                            word.push(escaped);
                        }
                        other => word.push(other),
                    }
                }
            }
            other => word.get_or_insert_default().push(other),
        }
    }
    argv.extend(word);
    if argv.is_empty() {
        return Err(Error::Invalid(format!("{field} must contain a command to launch")));
    }
    Ok(argv)
}

/// Refuse environment entries that execve cannot pass on, before anything spawns.
fn check_env(env: &BTreeMap<String, String>) -> Result<()> {
    for (name, value) in env {
        if name.is_empty() || name.contains(['=', '\0']) {
            return Err(Error::Invalid(format!(
                "Invalid env name {}: it must be non-empty, without '=' or a NUL byte",
                repr_str(name)
            )));
        }
        if value.contains('\0') {
            return Err(Error::Invalid(format!(
                "Invalid env value for {name}: it contains a NUL byte"
            )));
        }
    }
    Ok(())
}

/// Refuse an empty or `kind=[]` selector before any session lookup, with the teaching error
/// `select_one` raises for it.
fn check_selector(window: &WindowSelector) -> Result<()> {
    if window.is_empty() || window.kind.as_ref().is_some_and(Vec::is_empty) {
        select_one(Vec::new(), window)?;
    }
    Ok(())
}

/// The `|`-separated action names, trimmed and without case-insensitive duplicates.
fn action_names(action: &str) -> Result<Vec<String>> {
    if action.trim().is_empty() {
        return Err(Error::invalid("element_act needs an action name, e.g. \"Press\"."));
    }
    let mut names: Vec<String> = Vec::new();
    for name in action.split('|').map(str::trim) {
        if name.is_empty() {
            return Err(Error::invalid("element_act action names must be non-blank strings."));
        }
        if !names.iter().any(|seen| seen.to_lowercase() == name.to_lowercase()) {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

/// The frame fields `window_place` was asked to set, by name.
fn requested_fields(
    frame: Option<&PartialRect>,
    desktop: Option<&str>,
) -> Result<Vec<(&'static str, i64)>> {
    if frame.is_none() && desktop.is_none() {
        return Err(Error::invalid(
            "window_place needs at least one of frame/desktop.\n\
             Pass frame={x, y, width, height} and/or desktop=<id from desktop_list>.",
        ));
    }
    let Some(frame) = frame else { return Ok(Vec::new()) };
    let mut requested = Vec::new();
    for (field, value) in
        [("x", frame.x), ("y", frame.y), ("width", frame.width), ("height", frame.height)]
    {
        let Some(value) = value else { continue };
        // KWin geometry is a QRectF; the signed 32-bit range keeps the value exact on its way
        // through JSON and the script's JS numbers.
        if i32::try_from(value).is_err() {
            return Err(Error::Invalid(format!(
                "window_place frame.{field} must be within the signed 32-bit range, got {value}."
            )));
        }
        requested.push((field, value));
    }
    Ok(requested)
}

// -- Targets -----------------------------------------------------------------

/// The global point `target` names, given the live state of the elements it may refer to.
fn aim(target: &Target, elements: &[UIElement]) -> Result<(Point, Option<UIElement>)> {
    let target = match target {
        Target::Point(point) => return Ok((*point, None)),
        Target::Element(target) => target,
    };
    let Some(element) = elements.iter().find(|element| element.r#ref == target.r#ref) else {
        return Err(Error::Runtime(format!(
            "Stale ref {} (element no longer exists); re-run element_query.",
            target.r#ref
        )));
    };
    let Some(rect) = element.rect else {
        return Err(Error::Runtime(format!(
            "Element {} has no screen position (unavailable: {}).\n\
             Use element_act(element={{ref}}, action) or pick another element.",
            target.r#ref,
            element.unavailable.as_deref().unwrap_or("None")
        )));
    };
    let offset = |name: &str, centre: i64, offset: i64| {
        centre.checked_add(offset).ok_or_else(|| {
            Error::Invalid(format!("{name}={offset} puts the target out of the integer range."))
        })
    };
    let point = Point {
        x: offset("dx", rect.x + rect.width / 2, target.dx)?,
        y: offset("dy", rect.y + rect.height / 2, target.dy)?,
    };
    Ok((point, Some(element.clone())))
}

// -- Sessions ----------------------------------------------------------------

/// `value`, or the environment variable `name` when it is empty.
fn or_env(value: String, name: &str) -> Option<String> {
    if value.is_empty() {
        env::var(name).ok().filter(|value| !value.is_empty())
    } else {
        Some(value)
    }
}

/// Check that a compositor listens on the Wayland display; the error says why not.
fn check_wayland_display(display: &str) -> Result<(), String> {
    let mut path = PathBuf::from(display);
    if !path.is_absolute() {
        let runtime_dir = env::var_os("XDG_RUNTIME_DIR")
            .filter(|dir| !dir.is_empty())
            .ok_or("XDG_RUNTIME_DIR is not set")?;
        path = Path::new(&runtime_dir).join(path);
    }
    let shown = path.display();
    let metadata = fs::metadata(&path)
        .map_err(|error| format!("{}: {}", os_error(&error), repr_str(&path_text(&path))))?;
    if !metadata.file_type().is_socket() {
        return Err(format!("{shown} is not a Unix socket"));
    }
    // Non-blocking: a compositor whose backlog is full must not hang the call.
    let flags = SocketFlags::NONBLOCK | SocketFlags::CLOEXEC;
    SocketAddrUnix::new(path.as_path())
        .and_then(|address| {
            let probe = socket_with(AddressFamily::UNIX, SocketType::STREAM, flags, None)?;
            connect(&probe, &address)
        })
        .map_err(|errno| os_error(&errno.into()))
}

/// `[Errno N] text`, as Python prints an OSError.
fn os_error(error: &io::Error) -> String {
    let text = error.to_string();
    match error.raw_os_error() {
        Some(code) => {
            let reason = text.strip_suffix(&format!(" (os error {code})")).unwrap_or(&text);
            format!("[Errno {code}] {reason}")
        }
        None => text,
    }
}

/// Apply `enable` and read the desktop's accessibility switch.
fn live_accessibility(
    session: &mut Session,
    dbus_address: &str,
    enable: bool,
    warnings: &mut Vec<String>,
) -> AccessibilityState {
    let state = if enable {
        session.enable_accessibility().map(|switched| {
            if switched {
                warnings.push(
                    "switched on for this connection; an app that reads it only at startup \
                     must be restarted"
                        .to_owned(),
                );
                AccessibilityState::SwitchedOn
            } else {
                AccessibilityState::On
            }
        })
    } else {
        accessibility_enabled(dbus_address).map(|enabled| {
            if enabled {
                AccessibilityState::On
            } else {
                warnings.push("Reconnect with enable_accessibility=true".to_owned());
                AccessibilityState::Off
            }
        })
    };
    state.unwrap_or_else(|error| {
        warnings.push(format!("org.a11y.Status unavailable ({error})"));
        AccessibilityState::Unavailable
    })
}

/// The KWin workspace union, with the same meaning for virtual and live sessions.
fn workspace_screen_size(dbus_address: &str, warnings: &mut Vec<String>) -> Option<ScreenSize> {
    match KWin::new(dbus_address).outputs() {
        Ok(outputs) => outputs.virtual_rect.map(|[_, _, width, height]| ScreenSize {
            width: width.round_ties_even() as i64,
            height: height.round_ties_even() as i64,
        }),
        Err(error) => {
            warnings.push(format!("workspace size unavailable ({error})"));
            None
        }
    }
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

// -- Windows -----------------------------------------------------------------

/// Every KWin window, in KWin's order.
fn list_windows(kwin: &KWin) -> Result<Vec<Window>> {
    let windows = kwin
        .windows()
        .map_err(|error| Error::Runtime(format!("Window list unavailable: {error}")))?;
    Ok(windows.iter().map(window_from_kwin).collect())
}

/// Read one window back after a request: (window or None if gone, error).
fn observe_window(kwin: &KWin, window_id: &str) -> (Option<Window>, Option<String>) {
    match kwin.windows() {
        Ok(windows) => {
            let window = windows.iter().find(|window| window.id == window_id);
            (window.map(window_from_kwin), None)
        }
        Err(error) => (None, Some(error.to_string())),
    }
}

/// KWin may report fractional geometry and zero sizes.
fn rect_from(values: [f64; 4]) -> Rect {
    let [x, y, width, height] = values.map(|value| value.round_ties_even() as i64);
    Rect { x, y, width: width.max(1), height: height.max(1) }
}

/// Put one window on exactly one desktop; refusals are errors. `check_only` runs the same
/// checks, with the same refusals, without assigning anything.
fn set_desktop(
    kwin: &KWin,
    window_id: &str,
    desktop_id: &str,
    check_only: bool,
) -> Result<SetDesktopReply> {
    let id = repr_str(window_id);
    let reply = kwin.set_desktop(window_id, desktop_id, check_only).map_err(|error| {
        Error::Runtime(if check_only {
            format!("Failed to check the desktop move of {id}: {error}; nothing was changed.")
        } else {
            // The script may have assigned the window before its reply was lost.
            format!(
                "Failed to confirm the desktop of {id}: {error}. The window may already have moved."
            )
        })
    })?;
    let known_desktops = || {
        let known = kwin.desktops(None).ok()?;
        Some(known.desktops.into_iter().map(|desktop| desktop.id).collect())
    };
    check_desktop_reply(window_id, desktop_id, &reply, known_desktops)?;
    Ok(reply)
}

/// The script assigns nothing unless both the window and the desktop exist and no other
/// window would move along.
fn check_desktop_reply(
    window_id: &str,
    desktop_id: &str,
    reply: &SetDesktopReply,
    known_desktops: impl FnOnce() -> Option<Vec<String>>,
) -> Result<()> {
    let id = repr_str(window_id);
    let problem = if !reply.window_found {
        format!("No window with id {id}.")
    } else if !reply.desktop_found {
        let remedy = match known_desktops() {
            Some(ids) => {
                let ids: Vec<String> = ids.iter().map(|id| repr_str(id)).collect();
                format!("Use an id from desktop_list: {}.", ids.join(", "))
            }
            None => "Use an id from desktop_list.".to_owned(),
        };
        format!(
            "No virtual desktop with id {} (unknown desktop id); nothing was changed.\n{remedy}",
            repr_str(desktop_id)
        )
    } else {
        match reply.refused {
            None => return Ok(()),
            Some(DesktopRefusal::Unsupported) => format!(
                "Refused: a window with an unresolvable transient relationship \
                 (X11 group transient) exists, so KWin could move windows besides {id}; \
                 nothing was changed."
            ),
            Some(DesktopRefusal::Related) => {
                let related = reply.related.as_deref().unwrap_or_default();
                let listed: Vec<String> = related
                    .iter()
                    .map(|window| {
                        let (app, caption) =
                            (bare_field(&window.app), quoted_field(&window.caption));
                        format!("{} {app} {caption}", window.id)
                    })
                    .collect();
                format!(
                    "Refused: KWin would also move {} related window(s) of {id} \
                     (transient or modal relationships): {}; nothing was changed.",
                    related.len(),
                    listed.join("; ")
                )
            }
        }
    };
    Err(Error::Runtime(problem))
}

/// The script refuses sizes beyond the live workspace without assigning anything, so there is
/// no post-action state to observe then.
fn check_geometry_reply(window_id: &str, frame: &PartialRect, reply: &GeometryReply) -> Result<()> {
    if !reply.found {
        return Err(Error::Runtime(format!("No window with id {}.", repr_str(window_id))));
    }
    let Some(rejected) = &reply.rejected else { return Ok(()) };
    let oversized = if rejected == "width" { frame.width } else { frame.height };
    Err(Error::Invalid(format!(
        "window_place frame.{rejected} must be at most {} (the KWin workspace {rejected}; \
         start the session with a larger screen for bigger windows), got {}.",
        reply.limit.unwrap_or_default(),
        oversized.unwrap_or_default()
    )))
}

/// Which requested parts the observed window shows, and the frame fields it does not.
///
/// A window that is gone has nothing pending; one that could not be read has everything.
fn placement_outcome(
    requested: &[(&'static str, i64)],
    desktop: Option<&str>,
    observed: Option<&Window>,
    observation_failed: bool,
) -> (PlaceApplied, Vec<String>) {
    let pending: Vec<String> = requested
        .iter()
        .filter(|(field, value)| match observed {
            Some(Window { frame, .. }) => {
                let actual = match *field {
                    "x" => frame.x,
                    "y" => frame.y,
                    "width" => frame.width,
                    _ => frame.height,
                };
                actual != *value
            }
            None => observation_failed,
        })
        .map(|(field, _)| (*field).to_owned())
        .collect();
    let applied = PlaceApplied {
        frame: (!requested.is_empty()).then(|| observed.is_some() && pending.is_empty()),
        desktop: desktop.map(|desktop| {
            observed.is_some_and(|window| window.desktops == [desktop] && !window.on_all_desktops)
        }),
    };
    (applied, pending)
}

/// A live session closes only what the user accepted: closing can discard unsaved work on the
/// real desktop.
fn effective_consent(live: bool, consent: CloseConsent) -> CloseConsent {
    match consent {
        CloseConsent::NotRequired if live => CloseConsent::Unsupported,
        other => other,
    }
}

/// Nothing was asked or attempted, so consent is null.
fn no_such_window(window_id: String) -> WindowCloseResult {
    WindowCloseResult {
        window_id,
        app_id: None,
        caption: None,
        requested: false,
        consent: None,
        refusal: Some(CloseRefusal::NoWindow),
        frames: Vec::new(),
        warnings: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::kwin::RelatedWindow;
    use crate::kwin::fake::{Answer, FakeKWin, record};
    use crate::models::{ElementPoint, WindowKind};
    use crate::schema::parse_call;

    const WINDOW_ID: &str = "{k1}";
    const D1: &str = "11111111-1111-1111-1111-111111111111";
    const D2: &str = "22222222-2222-2222-2222-222222222222";

    fn invalid<T>(result: Result<T>) -> String {
        match result {
            Err(Error::Invalid(message)) => message,
            Err(other) => panic!("expected an argument error, got {other:?}"),
            Ok(_) => panic!("expected an argument error"),
        }
    }

    fn runtime<T>(result: Result<T>) -> String {
        match result {
            Err(Error::Runtime(message)) => message,
            Err(other) => panic!("expected a runtime error, got {other:?}"),
            Ok(_) => panic!("expected a runtime error"),
        }
    }

    fn execute(tool: &str, arguments: serde_json::Value) -> Result<ToolResult> {
        let call = parse_call(tool, arguments.as_object().unwrap()).unwrap();
        Engine::new(0).unwrap().execute(call, CloseConsent::NotRequired)
    }

    // -- Targets --

    fn element(name: &str, rect: Option<Rect>, unavailable: Option<&str>) -> UIElement {
        UIElement {
            r#ref: name.to_owned(),
            role: "push button".to_owned(),
            name: "OK".to_owned(),
            description: String::new(),
            states: Vec::new(),
            depth: 3,
            app: "kcalc".to_owned(),
            window_id: Some(WINDOW_ID.to_owned()),
            child_count: 0,
            rect,
            unavailable: unavailable.map(str::to_owned),
            actions: vec!["Press".to_owned()],
            text: String::new(),
            value: None,
            value_max: None,
        }
    }

    fn at_element(name: &str, dx: i64, dy: i64) -> Target {
        Target::Element(ElementPoint { r#ref: name.to_owned(), dx, dy })
    }

    #[test]
    fn a_point_passes_through() {
        let point = Point { x: 7, y: 9 };
        assert_eq!(aim(&Target::Point(point), &[]), Ok((point, None)));
    }

    #[test]
    fn an_element_is_aimed_at_its_centre_plus_offset() {
        let rect = Rect { x: 100, y: 200, width: 41, height: 21 };
        let elements = [
            element("e3.1", Some(Rect { x: 0, y: 0, width: 1, height: 1 }), None),
            element("e3.17", Some(rect), None),
        ];
        let (point, found) = aim(&at_element("e3.17", 5, -3), &elements).unwrap();
        assert_eq!(point, Point { x: 125, y: 207 });
        assert_eq!(found.unwrap().r#ref, "e3.17");
    }

    #[test]
    fn an_offset_beyond_the_integer_range_is_refused() {
        let elements =
            [element("e3.1", Some(Rect { x: -100, y: 200, width: 41, height: 21 }), None)];
        for (dx, dy, name) in [(i64::MIN, 0, "dx"), (0, i64::MAX, "dy")] {
            assert_eq!(
                invalid(aim(&at_element("e3.1", dx, dy), &elements)),
                format!("{name}={} puts the target out of the integer range.", dx + dy)
            );
        }
        assert!(aim(&at_element("e3.1", i64::MAX, i64::MIN), &elements).is_ok());
    }

    #[test]
    fn an_element_without_a_position_is_an_error_that_says_why() {
        for reason in ["offscreen", "not-showing", "not-visible", "desktop-unavailable"] {
            let elements = [element("e3.4", None, Some(reason))];
            assert_eq!(
                runtime(aim(&at_element("e3.4", 0, 0), &elements)),
                format!(
                    "Element e3.4 has no screen position (unavailable: {reason}).\n\
                     Use element_act(element={{ref}}, action) or pick another element."
                )
            );
        }
        let elements = [element("e3.4", None, Some("offscreen"))];
        assert_eq!(
            runtime(aim(&at_element("e3.9", 0, 0), &elements)),
            "Stale ref e3.9 (element no longer exists); re-run element_query."
        );
    }

    #[test]
    fn unusable_refs_are_refused_before_anything_is_read() {
        // Reading an element needs a session, and there is none.
        let mut engine = Engine::new(0).unwrap();
        let point = Point { x: 7, y: 9 };
        let resolved = engine.resolve_targets([&Target::Point(point)]);
        assert_eq!(resolved, Ok([(point, None)]));

        for reference in ["", "e3", "3.1", "e3.x", "E3.1", "e3.1.2", "x e3.1"] {
            assert_eq!(
                invalid(engine.resolve_targets([&at_element(reference, 0, 0)])),
                format!(
                    "Malformed ref '{reference}': refs look like e<generation>.<n>, as \
                     element_query returns them.\nRe-run element_query and copy a ref."
                )
            );
        }
        let targets = [&Target::Point(point), &at_element("e2.5", 0, 0)];
        assert_eq!(
            runtime(engine.resolve_targets(targets)),
            "Stale ref e2.5 (AT-SPI worker restarted); re-run element_query."
        );
    }

    #[test]
    fn action_lists_are_trimmed_and_deduplicated() {
        assert_eq!(action_names(" Press |press|Click").unwrap(), ["Press", "Click"]);
        assert_eq!(
            invalid(action_names("  ")),
            "element_act needs an action name, e.g. \"Press\"."
        );
        assert_eq!(
            invalid(action_names("Press||Click")),
            "element_act action names must be non-blank strings."
        );
    }

    // -- Session and app arguments --

    #[test]
    fn session_start_checks_its_arguments_first() {
        let valid = SessionStartParams {
            screen_width: 1920,
            screen_height: 1080,
            enable_clipboard: false,
            home: HomeMode::Host,
            retention: Retention::default(),
            output_count: 1,
        };
        assert_eq!(check_session_start(&valid), Ok(()));
        for (params, expected) in [
            (SessionStartParams { screen_width: 0, ..valid.clone() }, "screen_width"),
            (SessionStartParams { screen_height: -5, ..valid.clone() }, "screen_height"),
            (SessionStartParams { output_count: 0, ..valid.clone() }, "output_count"),
        ] {
            let message = invalid(Engine::new(0).unwrap().session_start(params));
            assert!(
                message.starts_with(&format!("{expected} must be a positive integer, got ")),
                "{message}"
            );
        }
        let retained = Retention { home: true, ..Retention::default() };
        assert_eq!(
            invalid(check_session_start(&SessionStartParams { retention: retained, ..valid })),
            "retention.home=true needs home='isolated'.\n\
             Pass home='isolated', or drop retention.home."
        );
    }

    #[test]
    fn commands_split_like_shlex() {
        for (command, expected) in [
            ("kcalc", vec!["kcalc"]),
            (" a  'b c'\t\"d e\"\n", vec!["a", "b c", "d e"]),
            ("a '' b", vec!["a", "", "b"]),
            ("a#b #c", vec!["a#b", "#c"]),
            (r#"a\ b "\$x \" \\" '\n'"#, vec!["a b", r#"\$x " \"#, r"\n"]),
            ("x'y'\"z\"", vec!["xyz"]),
        ] {
            assert_eq!(split_command(command, "command").unwrap(), expected, "{command}");
        }
    }

    #[test]
    fn app_launch_checks_its_arguments_before_the_session() {
        for (command, expected) in [
            ("", "command must contain a command to launch"),
            ("\t\n", "command must contain a command to launch"),
            ("'x", "Invalid command: No closing quotation"),
            ("kcalc 'unterminated", "Invalid command: No closing quotation"),
            ("kcalc \\", "Invalid command: No escaped character"),
            ("kcalc\0x", "Invalid command: it contains a NUL byte"),
        ] {
            assert_eq!(invalid(execute("app_launch", json!({"command": command}))), expected);
        }
        for (env, expected) in [
            (
                json!({"A=B": "1"}),
                "Invalid env name 'A=B': it must be non-empty, without '=' or a NUL byte",
            ),
            (
                json!({"": "1"}),
                "Invalid env name '': it must be non-empty, without '=' or a NUL byte",
            ),
            (
                json!({"A\0B": "1"}),
                "Invalid env name 'A\\x00B': it must be non-empty, without '=' or a NUL byte",
            ),
            (json!({"A": "x\0y"}), "Invalid env value for A: it contains a NUL byte"),
        ] {
            let result = execute("app_launch", json!({"command": "kcalc", "env": env}));
            assert_eq!(invalid(result), expected);
        }
        assert_eq!(runtime(execute("app_launch", json!({"command": "kcalc"}))), NO_SESSION_TEXT);
    }

    #[test]
    fn an_unknown_workspace_size_is_left_out() {
        let union = Some(ScreenSize { width: 1700, height: 1400 });
        for (reported, expected) in [(json!([-300, -200, 1700, 1400]), union), (json!(null), None)]
        {
            let kwin = FakeKWin::start(move |_| {
                Answer::Report(json!({"screens": [], "virtual": reported.clone()}))
            });
            let mut warnings = Vec::new();
            assert_eq!(workspace_screen_size(kwin.address(), &mut warnings), expected);
            assert!(warnings.is_empty(), "{warnings:?}");
        }

        let kwin = FakeKWin::start(|_| Answer::Fail("query unavailable"));
        let mut warnings = Vec::new();
        assert_eq!(workspace_screen_size(kwin.address(), &mut warnings), None);
        let [warning] = &warnings[..] else { panic!("one warning: {warnings:?}") };
        assert!(warning.starts_with("workspace size unavailable ("), "{warning}");
        assert!(warning.contains("query unavailable"), "{warning}");
    }

    #[test]
    fn without_a_session_stop_and_info_report_none() {
        let mut engine = Engine::new(0).unwrap();
        assert!(!engine.session_stop().stopped);
        assert_eq!(engine.session_info().session, None);
        assert_eq!(engine.gate(Gate::NoSession), Ok(()));
        assert_eq!(runtime(engine.gate(Gate::Input)), NO_SESSION_TEXT);
    }

    #[test]
    fn a_strict_act_names_its_element() {
        for (strict, named) in [
            (json!({}), false),
            (json!({"app": "kcalc", "query": "", "role": "", "states": []}), false),
            (json!({"query": "OK"}), true),
            (json!({"role": "button"}), true),
            (json!({"states": ["focused"]}), true),
        ] {
            let arguments = json!({"element": {"strict": strict}, "action": "Press"});
            let error = execute("element_act", arguments).unwrap_err().to_string();
            assert_eq!(error.starts_with("element_act needs a locator"), !named, "{error}");
        }
    }

    #[test]
    fn a_swipe_has_at_most_the_fingers_kwin_takes() {
        let swipe = |fingers: i64| {
            let point = json!({"x": 1, "y": 2});
            execute("touch_swipe", json!({"from": point, "to": point, "fingers": fingers}))
        };
        // Past the check of the arguments, which comes first.
        assert_eq!(runtime(swipe(16)), NO_SESSION_TEXT);
        for fingers in [17, 1_000_000_000] {
            let expected = format!("touch_swipe fingers must be at most 16, got {fingers}");
            assert_eq!(invalid(swipe(fingers)), expected);
        }
    }

    #[test]
    fn empty_modifiers_are_none() {
        let point = json!({"x": 1, "y": 2});
        for (tool, arguments) in [
            ("pointer_click", json!({"target": point, "modifiers": ""})),
            ("pointer_drag", json!({"from": point, "to": point, "modifiers": ""})),
        ] {
            // Past the check of the arguments, which comes first.
            assert_eq!(runtime(execute(tool, arguments)), NO_SESSION_TEXT, "{tool}");
        }
    }

    // -- window_place --

    fn window(frame: [i64; 4], desktops: &[&str]) -> Window {
        let [x, y, width, height] = frame;
        let frame = Rect { x, y, width, height };
        Window {
            id: WINDOW_ID.to_owned(),
            app_id: "org.kde.kcalc".to_owned(),
            caption: "KCalc".to_owned(),
            kind: WindowKind::Normal,
            active: true,
            frame,
            client: frame,
            moveable: true,
            resizeable: true,
            closeable: true,
            desktops: desktops.iter().map(|id| (*id).to_owned()).collect(),
            on_all_desktops: false,
        }
    }

    #[test]
    fn window_place_checks_its_arguments_before_the_session() {
        let selector = json!({"id": WINDOW_ID});
        for (arguments, expected) in [
            (
                json!({"window": selector}),
                "window_place needs at least one of frame/desktop.\n\
                 Pass frame={x, y, width, height} and/or desktop=<id from desktop_list>.",
            ),
            (
                json!({"window": selector, "frame": {"x": 2147483648i64}}),
                "window_place frame.x must be within the signed 32-bit range, got 2147483648.",
            ),
            (
                json!({"window": selector, "frame": {"y": -2147483649i64}}),
                "window_place frame.y must be within the signed 32-bit range, got -2147483649.",
            ),
            (
                json!({"window": selector, "frame": {"width": 2147483648i64}}),
                "window_place frame.width must be within the signed 32-bit range, \
                 got 2147483648.",
            ),
            (
                json!({"window": {}, "frame": {"x": 1}}),
                "window needs at least one non-empty field \
                 (id, app_id, caption, active or kind).\nUse window_list to find a window id.",
            ),
        ] {
            assert_eq!(invalid(execute("window_place", arguments)), expected);
        }
    }

    /// An engine in a live session on the bus of `kwin`.
    fn connected(kwin: &FakeKWin) -> Engine {
        let mut engine = Engine::new(0).unwrap();
        engine.session = Some(Session::connect_live(
            kwin.address().to_owned(),
            "wayland-unused".to_owned(),
            PathBuf::from("/nonexistent"),
            Retention::default(),
        ));
        engine
    }

    fn place(kwin: &FakeKWin, arguments: serde_json::Value) -> Result<WindowPlaceResult> {
        let call = parse_call("window_place", arguments.as_object().unwrap()).unwrap();
        match connected(kwin).execute(call, CloseConsent::NotRequired)? {
            ToolResult::WindowPlaceResult(result) => Ok(result),
            _ => panic!("not a placement"),
        }
    }

    fn kcalc(frame: [i64; 4], desktop: &str) -> serde_json::Value {
        record(
            WINDOW_ID,
            json!({"resourceClass": "org.kde.kcalc", "caption": "KCalc", "normal": true,
                   "frame": frame, "desktops": [desktop]}),
        )
    }

    /// Accepts every request on KCalc at (100, 100, 400x300) on the first desktop. The window
    /// queries after the first one, which resolves the selector, get `readback`.
    fn placing(readback: impl Fn() -> Answer + Send + 'static) -> FakeKWin {
        let mut resolved = false;
        FakeKWin::start(move |script| match script {
            "windows" if std::mem::replace(&mut resolved, true) => readback(),
            "windows" => Answer::Report(json!([kcalc([100, 100, 400, 300], D1)])),
            "set_geometry" => Answer::Report(json!({
                "found": true, "app": "org.kde.kcalc", "caption": "KCalc", "moveable": true,
                "resizeable": true, "before": [100, 100, 400, 300]
            })),
            "check_desktop" | "set_desktop" => Answer::Report(json!({
                "windowFound": true, "desktopFound": true, "current": D1, "before": [D1],
                "beforeOnAllDesktops": false
            })),
            "desktops" => Answer::Report(json!({
                "desktops": [{"id": D1, "name": "Desktop 1", "current": true},
                             {"id": D2, "name": "Desktop 2", "current": false}],
                "current": D1, "window": null
            })),
            other => panic!("unexpected script {other}"),
        })
    }

    #[test]
    fn a_placement_checks_the_desktop_then_sets_the_frame_then_the_desktop() {
        let kwin = placing(|| Answer::Report(json!([kcalc([10, 100, 400, 300], D2)])));
        let arguments = json!({"window": {"id": WINDOW_ID}, "frame": {"x": 10}, "desktop": D2});
        let result = place(&kwin, arguments).unwrap();
        assert_eq!(result.applied, PlaceApplied { frame: Some(true), desktop: Some(true) });
        assert!(result.pending.is_empty());
        assert_eq!(result.observation_error, None);
        let window = result.window.unwrap();
        assert_eq!((window.frame.x, window.desktops), (10, vec![D2.to_owned()]));
        assert_eq!(
            kwin.scripts(),
            ["windows", "check_desktop", "set_geometry", "set_desktop", "windows", "desktops"]
        );
    }

    #[test]
    fn a_placement_that_cannot_be_read_back_is_data() {
        let selector = json!({"id": WINDOW_ID});
        let kwin = placing(|| Answer::Fail("gone"));
        let arguments = json!({"window": selector, "frame": {"x": 10, "width": 500}});
        let result = place(&kwin, arguments).unwrap();
        assert_eq!(result.window, None);
        assert_eq!(result.applied, PlaceApplied { frame: Some(false), desktop: None });
        assert_eq!(result.pending, ["x", "width"]);
        assert_eq!(result.before.frame, Rect { x: 100, y: 100, width: 400, height: 300 });
        let error = result.observation_error.clone().unwrap();
        assert!(error.contains("gone"), "{error}");
        let text = ToolResult::WindowPlaceResult(result).render();
        let observed = format!("observation failed: {error} (the window may already have moved)");
        assert!(text.contains(&observed), "{text}");

        let kwin = placing(|| Answer::Fail("gone"));
        let arguments = json!({"window": selector, "frame": {"y": 20}, "desktop": D2});
        let result = place(&kwin, arguments).unwrap();
        assert_eq!(result.window, None);
        assert!(result.observation_error.is_some());
        assert_eq!(result.applied, PlaceApplied { frame: Some(false), desktop: Some(false) });
        assert_eq!(result.pending, ["y"]);
        assert_eq!(result.requested_desktop.as_deref(), Some(D2));
        assert_eq!(result.before.desktops, [D1]);

        // The window vanished: that is an observation, not a failure to observe.
        let kwin = placing(|| Answer::Report(json!([])));
        let result = place(&kwin, json!({"window": selector, "frame": {"x": 10}})).unwrap();
        assert_eq!((&result.window, &result.observation_error), (&None, &None));
        assert_eq!(result.applied.frame, Some(false));
        let text = ToolResult::WindowPlaceResult(result).render();
        assert!(text.contains("observed: window no longer exists"), "{text}");
    }

    #[test]
    fn a_refused_placement_assigns_nothing() {
        let related =
            json!([{"id": "{dlg}", "app": "a", "caption": "About KCalc", "desktops": [D1]}]);
        for (reply, expected) in [
            (json!({"refused": "unsupported"}), "Refused: a window with an unresolvable"),
            (json!({"refused": "related", "related": related}), "Refused: KWin would also move 1"),
            (json!({"desktopFound": false}), "No virtual desktop with id"),
        ] {
            let kwin = FakeKWin::start(move |script| match script {
                "windows" => Answer::Report(json!([kcalc([100, 100, 400, 300], D1)])),
                "desktops" => {
                    Answer::Report(json!({"desktops": [], "current": D1, "window": null}))
                }
                "check_desktop" => {
                    let mut checked = json!({
                        "windowFound": true, "desktopFound": true, "current": D1,
                        "before": [D1], "beforeOnAllDesktops": false
                    });
                    for (name, value) in reply.as_object().unwrap() {
                        checked[name] = value.clone();
                    }
                    Answer::Report(checked)
                }
                other => panic!("unexpected script {other}"),
            });
            let arguments = json!({"window": {"id": WINDOW_ID}, "frame": {"x": 0}, "desktop": D2});
            let error = runtime(place(&kwin, arguments));
            assert!(error.starts_with(expected), "{error}");
            let scripts = kwin.scripts();
            assert_eq!(scripts[..2], ["windows", "check_desktop"]);
            assert!(!scripts.iter().any(|script| script.starts_with("set_")), "{scripts:?}");
        }

        // An ambiguous selector does not even get that far.
        let twin = record("{k2}", json!({"resourceClass": "org.kde.kcalc", "normal": true}));
        let windows = json!([kcalc([100, 100, 400, 300], D1), twin]);
        let kwin = FakeKWin::start(move |_| Answer::Report(windows.clone()));
        let arguments = json!({"window": {"app_id": "kcalc"}, "frame": {"x": 0}});
        let error = invalid(place(&kwin, arguments));
        assert!(error.starts_with("2 windows match {app_id='kcalc'}: "), "{error}");
        assert_eq!(kwin.scripts(), ["windows"]);
    }

    #[test]
    fn a_failed_desktop_query_is_an_error() {
        let kwin = FakeKWin::start(|_| Answer::Report(json!({})));
        assert_eq!(
            runtime(connected(&kwin).desktop_list()),
            "Virtual desktops unavailable: KWin returned a malformed desktop list: {}"
        );
    }

    #[test]
    fn an_oversize_frame_names_the_workspace_limit() {
        let reply = GeometryReply {
            found: true,
            app: None,
            caption: None,
            moveable: None,
            resizeable: None,
            before: None,
            rejected: Some("width".to_owned()),
            limit: Some(1280.0),
        };
        let frame = PartialRect { width: Some(5000), ..PartialRect::default() };
        assert_eq!(
            invalid(check_geometry_reply(WINDOW_ID, &frame, &reply)),
            "window_place frame.width must be at most 1280 (the KWin workspace width; \
             start the session with a larger screen for bigger windows), got 5000."
        );
    }

    #[test]
    fn desktop_refusals_name_the_reason() {
        let accepted = SetDesktopReply {
            window_found: true,
            desktop_found: true,
            current: D1.to_owned(),
            before: Some(vec![D1.to_owned()]),
            before_on_all_desktops: Some(false),
            refused: None,
            related: None,
        };
        let known = || Some(vec![D1.to_owned(), D2.to_owned()]);
        assert_eq!(check_desktop_reply(WINDOW_ID, D2, &accepted, known), Ok(()));

        let unsupported =
            SetDesktopReply { refused: Some(DesktopRefusal::Unsupported), ..accepted.clone() };
        assert_eq!(
            runtime(check_desktop_reply(WINDOW_ID, D2, &unsupported, known)),
            "Refused: a window with an unresolvable transient relationship (X11 group \
             transient) exists, so KWin could move windows besides '{k1}'; nothing was changed."
        );
        let related = SetDesktopReply {
            refused: Some(DesktopRefusal::Related),
            related: Some(vec![RelatedWindow {
                id: "{dlg}".to_owned(),
                app: "org.kde.kcalc".to_owned(),
                caption: "About KCalc".to_owned(),
                desktops: vec![D1.to_owned()],
            }]),
            ..accepted.clone()
        };
        assert_eq!(
            runtime(check_desktop_reply(WINDOW_ID, D2, &related, known)),
            "Refused: KWin would also move 1 related window(s) of '{k1}' (transient or modal \
             relationships): {dlg} org.kde.kcalc \"About KCalc\"; nothing was changed."
        );
        let unknown = SetDesktopReply { desktop_found: false, ..accepted.clone() };
        assert_eq!(
            runtime(check_desktop_reply(WINDOW_ID, "nope", &unknown, known)),
            format!(
                "No virtual desktop with id 'nope' (unknown desktop id); nothing was changed.\n\
                 Use an id from desktop_list: '{D1}', '{D2}'."
            )
        );
        let gone = SetDesktopReply { window_found: false, ..accepted };
        assert_eq!(
            runtime(check_desktop_reply(WINDOW_ID, D2, &gone, known)),
            "No window with id '{k1}'."
        );
    }

    #[test]
    fn placement_is_judged_by_the_readback() {
        let requested = [("x", 10), ("width", 500)];
        let outcome = |frame, desktop| PlaceApplied { frame, desktop };

        let moved = window([10, 100, 500, 300], &[D2]);
        assert_eq!(
            placement_outcome(&requested, Some(D2), Some(&moved), false),
            (outcome(Some(true), Some(true)), vec![])
        );
        let partly = window([10, 100, 400, 300], &[D1, D2]);
        assert_eq!(
            placement_outcome(&requested, Some(D2), Some(&partly), false),
            (outcome(Some(false), Some(false)), vec!["width".to_owned()])
        );
        // The readback failed: everything may still be pending.
        assert_eq!(
            placement_outcome(&requested, None, None, true),
            (outcome(Some(false), None), vec!["x".to_owned(), "width".to_owned()])
        );
        // The window vanished: nothing is pending any more, and nothing was applied.
        assert_eq!(
            placement_outcome(&requested, None, None, false),
            (outcome(Some(false), None), vec![])
        );
        assert_eq!(
            placement_outcome(&[], Some(D2), Some(&moved), false),
            (outcome(None, Some(true)), vec![])
        );
    }

    #[test]
    fn a_live_session_closes_only_with_accepted_consent() {
        use CloseConsent::{Accepted, Declined, NotRequired, Unsupported};
        assert_eq!(effective_consent(true, NotRequired), Unsupported);
        assert_eq!(effective_consent(true, Accepted), Accepted);
        assert_eq!(effective_consent(true, Declined), Declined);
        assert_eq!(effective_consent(false, NotRequired), NotRequired);
    }
}
