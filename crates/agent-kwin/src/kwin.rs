//! Window geometry, window selection, virtual desktops and outputs via KWin scripting.
//!
//! AT-SPI2 reports surface-local coordinates because a Wayland client cannot know where the
//! compositor placed it. KWin does know, and its scripting engine can hand the numbers back
//! over D-Bus.
//!
//! [`select_windows`], [`select_one`] and [`describe_selector`] are pure: the engine converts
//! the window report with [`window_from_kwin`] and applies a `WindowSelector` to it with them.

use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use zbus::{Connection, MessageStream};

use crate::bus::{Bus, BusError};
use crate::error::{Error, Result};
use crate::models::{Desktop, Rect, Window, WindowKind, WindowSelector, non_empty};
use crate::process::usable_temp_dir;
use crate::pyfmt::{bare_field, quoted_field, repr_list, repr_str};

const SINK_NAME: &str = "io.github.agent_kwin.Geometry";
const SINK_PATH: &str = "/geometry";

/// Bound of one whole query.
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound of an output query. Shorter, because a screenshot makes several of them.
const OUTPUTS_TIMEOUT: Duration = Duration::from_secs(15);
/// Part of a query's bound kept back so that a script is unloaded even when KWin hangs.
const UNLOAD_RESERVE: Duration = Duration::from_secs(5);
/// How long a started script may take to report.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

const KWIN_SERVICE: &str = "org.kde.KWin";
const SCRIPTING_PATH: &str = "/Scripting";
const SCRIPTING_INTERFACE: &str = "org.kde.kwin.Scripting";

// KWin scripts run in a sandboxed QJSEngine with no file or socket access, so callDBus back
// into this process is the only way out. The payload is JSON so that both consumers (the
// window report and the accessibility coordinate mapper) can pick the fields they need
// without positional parsing. {sink} and {path} are substituted per call.
const WINDOWS_SCRIPT: &str = r#"
var out = [];
var current = workspace.currentDesktop;
var currentId = current ? String(current.id) : null;
var windows = workspace.windowList();
for (var i = 0; i < windows.length; i++) {
    var w = windows[i];
    var f = w.frameGeometry;
    var c = w.clientGeometry;
    var b = w.bufferGeometry;
    var desktopIds = [];
    for (var k = 0; k < w.desktops.length; k++) {
        desktopIds.push(String(w.desktops[k].id));
    }
    // The rule of KWin's Window::isOnCurrentActivity: no activity means all of them.
    var onCurrentActivity = w.activities.length === 0;
    for (var a = 0; a < w.activities.length; a++) {
        if (String(w.activities[a]) === String(workspace.currentActivity)) {
            onCurrentActivity = true;
        }
    }
    out.push({
        pid: w.pid, id: String(w.internalId),
        resourceClass: String(w.resourceClass), caption: w.caption,
        normal: w.normalWindow, dialog: w.dialog, utility: w.utility,
        popup: w.popupWindow,
        managed: w.managed, deleted: w.deleted,
        desktop: w.desktopWindow, dock: w.dock, notification: w.notification,
        active: w === workspace.activeWindow,
        closeable: w.closeable, moveable: w.moveable, resizeable: w.resizeable,
        desktops: desktopIds, onAllDesktops: w.onAllDesktops,
        currentDesktop: currentId, onCurrentActivity: onCurrentActivity,
        transient: w.transient,
        transientFor: w.transientFor ? String(w.transientFor.internalId) : null,
        modal: w.modal,
        frame: [f.x, f.y, f.width, f.height],
        client: [c.x, c.y, c.width, c.height],
        buffer: [b.x, b.y, b.width, b.height]
    });
}
callDBus("{sink}", "{path}", "{sink}", "Report", JSON.stringify(out));
"#;

// Activation must go through KWin too: AT-SPI's grab_focus does not raise or
// activate windows on Wayland. The window is addressed by exact id only (the
// engine resolves selectors first) and any kind can be activated: a dialog or
// a utility window is as focusable as a normal one.
const ACTIVATE_SCRIPT_TEMPLATE: &str = r#"
var target = {window_id};
var found = false;
var windows = workspace.windowList();
for (var i = 0; i < windows.length; i++) {
    var w = windows[i];
    if (String(w.internalId) === target) {
        workspace.activeWindow = w;
        found = true;
        break;
    }
}
callDBus("{sink}", "{path}", "{sink}", "Report", JSON.stringify({found: found}));
"#;

// Direct geometry change by exact KWin internalId.
//
// KWin's QRect wrapper is safest when copied to a plain JS object, modified,
// then assigned back as a whole. Mutating w.frameGeometry.x in place is not
// reliable across Plasma/KWin versions. The pre-request frame is copied too:
// keeping the wrapper itself would report the new frame after the assignment.
//
// A requested width/height larger than the workspace (the bounding rectangle
// of all outputs) is rejected without assigning anything; only supplied fields
// are compared, so moving an already oversized window keeps working. The check
// runs here so the live workspace is read in the same round trip.
const SET_GEOMETRY_SCRIPT_TEMPLATE: &str = r#"
var target = {window_id};
var requested = {requested};
var result = {found: false};
var windows = workspace.windowList();

for (var i = 0; i < windows.length; i++) {
    var w = windows[i];
    if (String(w.internalId) !== target) {
        continue;
    }

    var before = Object.assign({}, w.frameGeometry);
    var area = workspace.virtualScreenGeometry;
    result = {
        found: true,
        app: String(w.resourceClass),
        caption: w.caption,
        moveable: w.moveable,
        resizeable: w.resizeable,
        before: [before.x, before.y, before.width, before.height]
    };

    if (requested.width !== null && requested.width > area.width) {
        result.rejected = "width";
        result.limit = area.width;
        break;
    }
    if (requested.height !== null && requested.height > area.height) {
        result.rejected = "height";
        result.limit = area.height;
        break;
    }

    var geometry = Object.assign({}, before);
    if (requested.x !== null) geometry.x = requested.x;
    if (requested.y !== null) geometry.y = requested.y;
    if (requested.width !== null) geometry.width = requested.width;
    if (requested.height !== null) geometry.height = requested.height;

    w.frameGeometry = geometry;
    break;
}

callDBus("{sink}", "{path}", "{sink}", "Report", JSON.stringify(result));
"#;

// Caller-supplied values reach these scripts only as JSON string literals (see
// render_script), so a quote or any other character in an id or app name stays
// data and can never run as KWin script.
// closeWindow() asks the client to close, exactly like the titlebar button: the
// app may still keep the window open (for example behind a "save changes?"
// prompt), so the caller observes the result instead of trusting this reply.
const CLOSE_SCRIPT_TEMPLATE: &str = r#"
var target = {window_id};
var result = {found: false};
var windows = workspace.windowList();
for (var i = 0; i < windows.length; i++) {
    var w = windows[i];
    if (String(w.internalId) !== target) {
        continue;
    }
    result = {
        found: true, closeable: w.closeable,
        app: String(w.resourceClass), caption: w.caption
    };
    if (w.closeable) {
        w.closeWindow();
    }
    break;
}
callDBus("{sink}", "{path}", "{sink}", "Report", JSON.stringify(result));
"#;

// Virtual desktops in KWin's order, with the current one, addressed by their
// stable id (a UUID string), never by position. When {window_id} is not empty the
// report also carries that window's desktop ids, read in this separate script so
// window_place observes the state KWin committed after its own script ran.
// Every window kind is looked up. In KWin 6 a window on all desktops has an empty
// desktops list.
const DESKTOPS_SCRIPT_TEMPLATE: &str = r#"
var target = {window_id};
var current = workspace.currentDesktop;
var currentId = current ? String(current.id) : null;
var desktops = [];
var list = workspace.desktops;
for (var i = 0; i < list.length; i++) {
    var d = list[i];
    desktops.push({id: String(d.id), name: String(d.name), current: String(d.id) === currentId});
}
var found = null;
if (target) {
    var windows = workspace.windowList();
    for (var j = 0; j < windows.length; j++) {
        var w = windows[j];
        if (String(w.internalId) !== target) {
            continue;
        }
        var ids = [];
        for (var k = 0; k < w.desktops.length; k++) {
            ids.push(String(w.desktops[k].id));
        }
        found = {desktops: ids, onAllDesktops: w.onAllDesktops};
        break;
    }
}
callDBus("{sink}", "{path}", "{sink}", "Report", JSON.stringify({
    desktops: desktops, current: currentId, window: found
}));
"#;

// Assign exactly one window, by exact internalId, to exactly one virtual desktop,
// by exact id. Nothing is assigned unless both are found. currentDesktop is only
// read, never written, and the window is not activated or raised.
//
// KWin's Window::setDesktops (checked at v6.3.6 and unchanged through 6.7) also
// sets the desktops of every transient of the window, recursively, and, when the
// window is modal, of its main windows. To move only the requested window, the
// script follows those relationships first and refuses, without assigning
// anything, when a related window is not already on exactly the requested
// desktop. Scripts see transientFor and modal but not transients() or
// mainWindows(); an X11 group transient (transient, no transientFor) belongs to
// main windows a script cannot see, so while one exists the outcome cannot be
// known and the request is refused too. Nothing is ever moved back afterwards.
const SET_DESKTOP_SCRIPT_TEMPLATE: &str = r#"
var target = {window_id};
var wanted = {desktop_id};
var checkOnly = {check_only};
var current = workspace.currentDesktop;
var result = {
    windowFound: false, desktopFound: false,
    current: current ? String(current.id) : null
};

function desktopIds(w) {
    var ids = [];
    for (var k = 0; k < w.desktops.length; k++) {
        ids.push(String(w.desktops[k].id));
    }
    return ids;
}

function refusal(start, desktopId, windows) {
    var closure = [start];
    var seen = {};
    seen[String(start.internalId)] = true;
    for (var c = 0; c < closure.length; c++) {
        var w = closure[c];
        // Native equality stops transient/modal propagation through this window.
        var memberships = desktopIds(w);
        if (c > 0 && memberships.length === 1 && memberships[0] === desktopId) {
            continue;
        }
        var id = String(w.internalId);
        for (var t = 0; t < windows.length; t++) {
            var other = windows[t];
            var otherId = String(other.internalId);
            if (other.transientFor && String(other.transientFor.internalId) === id
                    && !seen[otherId]) {
                seen[otherId] = true;
                closure.push(other);
            }
        }
        if (w.modal && w.transientFor && !seen[String(w.transientFor.internalId)]) {
            seen[String(w.transientFor.internalId)] = true;
            closure.push(w.transientFor);
        }
    }
    var related = [];
    for (var r = 1; r < closure.length; r++) {
        var ids = desktopIds(closure[r]);
        if (ids.length !== 1 || ids[0] !== desktopId) {
            related.push({
                id: String(closure[r].internalId),
                app: String(closure[r].resourceClass),
                caption: String(closure[r].caption),
                desktops: ids
            });
        }
    }
    return related.length ? {refused: "related", related: related} : null;
}

var desktop = null;
var list = workspace.desktops;
for (var i = 0; i < list.length; i++) {
    if (String(list[i].id) === wanted) {
        desktop = list[i];
        break;
    }
}
result.desktopFound = desktop !== null;
var windows = workspace.windowList();
for (var j = 0; j < windows.length; j++) {
    var w = windows[j];
    if (String(w.internalId) !== target) {
        continue;
    }
    result.windowFound = true;
    result.before = desktopIds(w);
    result.beforeOnAllDesktops = w.onAllDesktops;
    if (desktop !== null) {
        // Group-transient uncertainty applies even to a selected no-op.
        var unsupported = false;
        for (var u = 0; u < windows.length; u++) {
            if (windows[u].transient && !windows[u].transientFor) {
                unsupported = true;
                break;
            }
        }
        if (unsupported) {
            result.refused = "unsupported";
        } else if (result.before.length !== 1 || result.before[0] !== String(desktop.id)) {
            var refused = refusal(w, String(desktop.id), windows);
            if (refused !== null) {
                result.refused = refused.refused;
                if (refused.related) {
                    result.related = refused.related;
                }
            } else if (!checkOnly) {
                w.desktops = [desktop];
            }
        }
    }
    break;
}
callDBus("{sink}", "{path}", "{sink}", "Report", JSON.stringify(result));
"#;

// The active window's resource class (the Wayland app_id, or the X11 WM_CLASS
// class for Xwayland clients). keyboard_type(method="unicode") picks its paste chord from
// it before pressing anything. An empty string means no window is active.
const ACTIVE_CLASS_SCRIPT: &str = r#"
var w = workspace.activeWindow;
callDBus("{sink}", "{path}", "{sink}", "Report", w ? String(w.resourceClass) : "");
"#;

// Output topology for screenshot coordinate mapping. Geometry is logical (the
// space EIS input and window geometry use); devicePixelRatio is the output
// scale. virtualScreenGeometry is the exact rectangle ScreenShot2
// CaptureWorkspace renders, so it is reported separately from the union.
const OUTPUTS_SCRIPT: &str = r#"
var screens = [];
var list = workspace.screens;
for (var i = 0; i < list.length; i++) {
    var s = list[i];
    var g = s.geometry;
    screens.push({
        name: String(s.name), scale: s.devicePixelRatio,
        geometry: [g.x, g.y, g.width, g.height]
    });
}
var v = workspace.virtualScreenGeometry;
callDBus("{sink}", "{path}", "{sink}", "Report", JSON.stringify({
    screens: screens,
    virtual: v ? [v.x, v.y, v.width, v.height] : null
}));
"#;

/// One KWin window as reported by the geometry script.
///
/// `id` is KWin's `internalId`: stable for the lifetime of the window and never reused, so it
/// can address one window among several of the same app. `frame`/`client`/`buffer` are
/// `[x, y, width, height]` in global logical coordinates, rounded once from KWin's qreal
/// values. `buffer` is the client's whole surface, including the shadow a client-side
/// decorated window (Chromium, for example) draws around itself. `desktops` holds the virtual
/// desktop ids (empty in KWin 6 when `on_all_desktops`). `current_desktop` is the current
/// desktop id from the same KWin snapshot, or None when KWin reports no current desktop. An
/// empty `desktops` list means all desktops only when `on_all_desktops` is true.
/// `on_current_activity` is KWin's own answer for Plasma's activities.
/// `transient_for` is the id of the window this one is transient for, or None; `transient`
/// without `transient_for` is an X11 group transient, whose main windows a script cannot see.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KWinWindow {
    pub pid: i64,
    pub id: String,
    #[serde(rename = "resourceClass")]
    pub app: String,
    pub caption: String,
    pub normal: bool,
    pub dialog: bool,
    pub utility: bool,
    pub popup: bool,
    pub managed: bool,
    pub deleted: bool,
    pub desktop: bool,
    pub dock: bool,
    pub notification: bool,
    pub active: bool,
    pub closeable: bool,
    pub moveable: bool,
    pub resizeable: bool,
    pub desktops: Vec<String>,
    pub on_all_desktops: bool,
    #[serde(default, deserialize_with = "usable_id")]
    pub current_desktop: Option<String>,
    pub on_current_activity: bool,
    pub transient: bool,
    // `deserialize_with` makes a nullable field required: its absence is a malformed record.
    #[serde(deserialize_with = "Option::deserialize")]
    pub transient_for: Option<String>,
    pub modal: bool,
    #[serde(deserialize_with = "rounded_box")]
    pub frame: [i64; 4],
    #[serde(deserialize_with = "rounded_box")]
    pub client: [i64; 4],
    #[serde(deserialize_with = "rounded_box")]
    pub buffer: [i64; 4],
}

/// Anything but a non-empty string counts as no current desktop.
fn usable_id<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Ok(match Value::deserialize(deserializer)? {
        Value::String(id) if !id.is_empty() => Some(id),
        _ => None,
    })
}

/// KWin geometry is qreal (e.g. 325.5 for a centred dialog); round once here, half to even,
/// so every consumer sees integers.
fn rounded_box<'de, D: Deserializer<'de>>(deserializer: D) -> Result<[i64; 4], D::Error> {
    Ok(<[f64; 4]>::deserialize(deserializer)?.map(|value| value.round_ties_even() as i64))
}

/// Whether [`KWin::activate`] found the window.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ActivateReply {
    pub found: bool,
}

/// Result of [`KWin::set_geometry`]; every other field is set only when the window was found.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct GeometryReply {
    pub found: bool,
    pub app: Option<String>,
    pub caption: Option<String>,
    pub moveable: Option<bool>,
    pub resizeable: Option<bool>,
    /// The frame before the request, as KWin reports it (not rounded).
    pub before: Option<[f64; 4]>,
    /// `width` or `height` when that size exceeds the workspace; nothing was assigned then.
    pub rejected: Option<String>,
    /// The workspace size `rejected` exceeds.
    pub limit: Option<f64>,
}

/// Result of [`KWin::close`]; every other field is set only when the window was found.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct CloseReply {
    pub found: bool,
    pub closeable: Option<bool>,
    pub app: Option<String>,
    pub caption: Option<String>,
}

/// The virtual desktops one window is on.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowDesktops {
    pub desktops: Vec<String>,
    pub on_all_desktops: bool,
}

/// KWin's virtual desktops, in pager order.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct DesktopsReply {
    pub desktops: Vec<Desktop>,
    /// Id of the current desktop.
    pub current: String,
    /// None when no window was asked for or no window has exactly that id.
    #[serde(deserialize_with = "Option::deserialize")]
    pub window: Option<WindowDesktops>,
}

/// Why KWin was not asked to assign a desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DesktopRefusal {
    /// KWin would move the `related` windows too.
    Related,
    /// An X11 group transient exists, so the outcome cannot be known.
    Unsupported,
}

/// A window KWin would move along with the requested one.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct RelatedWindow {
    pub id: String,
    pub app: String,
    pub caption: String,
    pub desktops: Vec<String>,
}

/// Result of [`KWin::set_desktop`]. `before` and `before_on_all_desktops` are always set when
/// `window_found`; `related` is non-empty exactly when `refused` is `Related`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetDesktopReply {
    pub window_found: bool,
    pub desktop_found: bool,
    /// Id of the current desktop.
    pub current: String,
    pub before: Option<Vec<String>>,
    pub before_on_all_desktops: Option<bool>,
    pub refused: Option<DesktopRefusal>,
    pub related: Option<Vec<RelatedWindow>>,
}

impl SetDesktopReply {
    fn is_consistent(&self) -> bool {
        if !self.window_found {
            return true;
        }
        if self.before.is_none() || self.before_on_all_desktops.is_none() {
            return false;
        }
        // The guard runs only after both the window and the desktop were found.
        match self.refused {
            None => self.related.is_none(),
            Some(DesktopRefusal::Unsupported) => self.desktop_found && self.related.is_none(),
            Some(DesktopRefusal::Related) => {
                self.desktop_found && self.related.as_ref().is_some_and(|list| !list.is_empty())
            }
        }
    }
}

/// One output: `geometry` is `[x, y, width, height]` in global logical coordinates.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct OutputRaw {
    pub name: String,
    pub scale: f64,
    pub geometry: [f64; 4],
}

/// Every output, with geometry exactly as KWin reports it (qreal, not rounded).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Outputs {
    pub screens: Vec<OutputRaw>,
    /// The rectangle ScreenShot2 `CaptureWorkspace` renders.
    #[serde(rename = "virtual")]
    pub virtual_rect: Option<[f64; 4]>,
}

/// KWin on one session bus. Stateless: every query opens its own connection.
#[derive(Debug, Clone)]
pub struct KWin {
    dbus_address: String,
}

impl KWin {
    /// `dbus_address` may be empty for the session bus of the environment.
    pub fn new(dbus_address: &str) -> Self {
        Self { dbus_address: dbus_address.to_owned() }
    }

    /// Every window KWin knows, of every kind and in KWin's order.
    ///
    /// Keeps deleted windows: the accessibility mapper needs the full list to prove that an
    /// AT-SPI top-level matches exactly one compositor window.
    pub fn collect_windows(&self) -> Result<Vec<KWinWindow>> {
        Ok(parse_windows(&self.run_script(WINDOWS_SCRIPT)?))
    }

    /// Every window KWin lists, without the deleted ones (closed, still animating out): they
    /// can no longer be focused, placed or closed.
    pub fn windows(&self) -> Result<Vec<KWinWindow>> {
        let mut windows = self.collect_windows()?;
        windows.retain(|window| !window.deleted);
        Ok(windows)
    }

    /// Activate the window with exactly this id, of any kind.
    pub fn activate(&self, window_id: &str) -> Result<ActivateReply> {
        let script = render_script(ACTIVATE_SCRIPT_TEMPLATE, &[("window_id", json!(window_id))]);
        decode(&self.run_script(&script)?, "a malformed activation result", |_| true)
    }

    /// Set the given frame-geometry fields on exactly one window.
    pub fn set_geometry(
        &self,
        window_id: &str,
        x: Option<i64>,
        y: Option<i64>,
        width: Option<i64>,
        height: Option<i64>,
    ) -> Result<GeometryReply> {
        let requested = json!({"x": x, "y": y, "width": width, "height": height});
        let script = render_script(
            SET_GEOMETRY_SCRIPT_TEMPLATE,
            &[("window_id", json!(window_id)), ("requested", requested)],
        );
        decode(&self.run_script(&script)?, "malformed geometry result", |_| true)
    }

    /// Ask KWin to close the window with exactly this id.
    pub fn close(&self, window_id: &str) -> Result<CloseReply> {
        let script = render_script(CLOSE_SCRIPT_TEMPLATE, &[("window_id", json!(window_id))]);
        decode(&self.run_script(&script)?, "a malformed close result", |_| true)
    }

    /// The virtual desktops and, optionally, the desktops of one window.
    pub fn desktops(&self, window_id: Option<&str>) -> Result<DesktopsReply> {
        let script = render_script(
            DESKTOPS_SCRIPT_TEMPLATE,
            &[("window_id", json!(window_id.unwrap_or_default()))],
        );
        decode(&self.run_script(&script)?, "a malformed desktop list", |_| true)
    }

    /// Assign the window with exactly this id to exactly the desktop with this id.
    ///
    /// The assignment happens only when both were found and KWin would move no other window;
    /// otherwise `refused` says why and nothing is assigned. Read an assignment back with
    /// [`KWin::desktops`]. `check_only` runs every check and reports the same fields without
    /// assigning, so a caller can refuse before changing anything else about the window.
    pub fn set_desktop(
        &self,
        window_id: &str,
        desktop_id: &str,
        check_only: bool,
    ) -> Result<SetDesktopReply> {
        let script = render_script(
            SET_DESKTOP_SCRIPT_TEMPLATE,
            &[
                ("window_id", json!(window_id)),
                ("desktop_id", json!(desktop_id)),
                ("check_only", json!(check_only)),
            ],
        );
        decode(
            &self.run_script(&script)?,
            "a malformed desktop assignment result",
            SetDesktopReply::is_consistent,
        )
    }

    /// The active window's resource class, or "" when none is active.
    pub fn active_class(&self) -> Result<String> {
        self.run_script(ACTIVE_CLASS_SCRIPT)
    }

    /// Every output's logical geometry and scale.
    pub fn outputs(&self) -> Result<Outputs> {
        let reply = self.run_script_within(OUTPUTS_SCRIPT, OUTPUTS_TIMEOUT)?;
        decode(&reply, "a malformed output list", |_| true)
    }

    /// Run a KWin script and return the payload it reports back over D-Bus.
    ///
    /// `{sink}` and `{path}` in the source are replaced with the reply endpoint.
    fn run_script(&self, source: &str) -> Result<String> {
        self.run_script_within(source, QUERY_TIMEOUT)
    }

    fn run_script_within(&self, source: &str, limit: Duration) -> Result<String> {
        let query_error = |error| query_error(error, limit);
        let deadline = Instant::now() + limit;
        let bus = Bus::connect(&self.dbus_address, limit - UNLOAD_RESERVE).map_err(query_error)?;
        let unique_name = bus
            .connection()
            .unique_name()
            .ok_or_else(|| Error::runtime("the D-Bus peer is not a message bus"))?;
        // The bus never reuses a unique name, so concurrent and consecutive queries cannot
        // collide on the sink name.
        let sink =
            format!("{SINK_NAME}.c{}", unique_name.as_str().replace(':', "").replace('.', "_"));

        // Removed with its content when dropped, on every path out of here.
        let directory = tempfile::Builder::new()
            .prefix("agent-kwin-script-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(usable_temp_dir()?)?;
        let script_path = directory.path().join("script.js");
        std::fs::write(&script_path, source.replace("{sink}", &sink).replace("{path}", SINK_PATH))?;
        let script_path = script_path
            .to_str()
            .ok_or_else(|| Error::runtime("the temporary directory path is not valid UTF-8"))?;

        let remaining = || deadline.saturating_duration_since(Instant::now());
        let reported = bus.block_on(
            remaining().saturating_sub(UNLOAD_RESERVE),
            load_and_wait(bus.connection(), &sink, script_path),
        );
        // KWin names a script loaded without a plugin name after its path.
        let unloaded = bus.call(
            KWIN_SERVICE,
            SCRIPTING_PATH,
            SCRIPTING_INTERFACE,
            "unloadScript",
            &script_path,
            remaining(),
        );
        let payload = reported.map_err(query_error)?;
        // Only a hanging KWin matters here: an error reply means there is nothing to unload.
        if let Err(error @ BusError::Timeout(_)) = unloaded {
            return Err(query_error(error));
        }
        Ok(payload)
    }
}

/// Load and start the script, then serve its `Report` call.
async fn load_and_wait(
    connection: &Connection,
    sink: &str,
    script_path: &str,
) -> Result<String, BusError> {
    // Subscribed before the script exists, so its call cannot be missed.
    let mut messages = MessageStream::from(connection);
    connection.request_name(sink).await?;
    let scripting = (Some(KWIN_SERVICE), SCRIPTING_PATH, Some(SCRIPTING_INTERFACE));
    connection
        .call_method(scripting.0, scripting.1, scripting.2, "loadScript", &script_path)
        .await?;
    connection.call_method(scripting.0, scripting.1, scripting.2, "start", &()).await?;

    tokio::time::timeout(REPLY_TIMEOUT, receive_report(connection, &mut messages, sink))
        .await
        .unwrap_or_else(|_| {
            Err(BusError::Local(format!(
                "KWin did not answer the script within {}s",
                REPLY_TIMEOUT.as_secs()
            )))
        })
}

async fn receive_report(
    connection: &Connection,
    messages: &mut MessageStream,
    sink: &str,
) -> Result<String, BusError> {
    while let Some(message) = messages.next().await {
        let message = message?;
        let header = message.header();
        if header.message_type() != zbus::message::Type::MethodCall
            || header.path().is_none_or(|path| path.as_str() != SINK_PATH)
            || header.interface().is_none_or(|interface| interface.as_str() != sink)
            || header.member().is_none_or(|member| member.as_str() != "Report")
        {
            continue;
        }
        let payload = message.body().deserialize::<String>()?;
        connection.reply(&header, &()).await?;
        return Ok(payload);
    }
    Err(BusError::Local("the D-Bus connection closed before KWin answered the script".to_owned()))
}

fn query_error(error: BusError, limit: Duration) -> Error {
    match error {
        BusError::Timeout(_) => {
            Error::Runtime(format!("KWin query timed out after {}s", limit.as_secs()))
        }
        other => Error::Runtime(other.to_string()),
    }
}

/// Replace each `{name}` placeholder in `template` with its value as a JavaScript literal.
///
/// All placeholders are substituted in one pass, so text inserted for one value is never
/// re-scanned: a value that itself contains `{other_name}` stays a literal inside its string
/// instead of being expanded into script source.
fn render_script(template: &str, values: &[(&str, Value)]) -> String {
    let placeholders: Vec<(String, String)> =
        values.iter().map(|(name, value)| (format!("{{{name}}}"), js_literal(value))).collect();
    let mut script = String::with_capacity(template.len());
    let mut rest = template;
    while let Some((at, placeholder, literal)) = placeholders
        .iter()
        .filter_map(|(placeholder, literal)| Some((rest.find(placeholder)?, placeholder, literal)))
        .min_by_key(|(at, ..)| *at)
    {
        script.push_str(&rest[..at]);
        script.push_str(literal);
        rest = &rest[at + placeholder.len()..];
    }
    script.push_str(rest);
    script
}

/// `value` as ASCII-only JSON, so the script does not depend on how KWin decodes the file.
fn js_literal(value: &Value) -> String {
    let mut literal = String::new();
    for character in value.to_string().chars() {
        if character.is_ascii() {
            literal.push(character);
        } else {
            for unit in character.encode_utf16(&mut [0; 2]) {
                literal.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    literal
}

/// Decode the window report, skipping records without every field.
fn parse_windows(payload: &str) -> Vec<KWinWindow> {
    let records: Vec<Value> = serde_json::from_str(payload).unwrap_or_default();
    records.into_iter().filter_map(|record| serde_json::from_value(record).ok()).collect()
}

/// Decode a reply object; `what` names it in the error for one that is not as expected.
fn decode<T: DeserializeOwned>(
    payload: &str,
    what: &str,
    valid: impl FnOnce(&T) -> bool,
) -> Result<T> {
    let value: Value =
        serde_json::from_str(payload).map_err(|error| Error::Runtime(error.to_string()))?;
    // serde would also accept an array in place of an object.
    if value.is_object()
        && let Ok(reply) = T::deserialize(&value)
        && valid(&reply)
    {
        return Ok(reply);
    }
    Err(Error::Runtime(format!("KWin returned {what}: {}", repr_value(&value))))
}

/// Python's `repr` of a decoded JSON value.
fn repr_value(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(flag) => repr_bool(*flag).to_owned(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => repr_str(text),
        Value::Array(items) => {
            format!("[{}]", items.iter().map(repr_value).collect::<Vec<_>>().join(", "))
        }
        Value::Object(fields) => {
            let fields: Vec<String> = fields
                .iter()
                .map(|(name, value)| format!("{}: {}", repr_str(name), repr_value(value)))
                .collect();
            format!("{{{}}}", fields.join(", "))
        }
    }
}

fn repr_bool(flag: bool) -> &'static str {
    if flag { "True" } else { "False" }
}

/// The kind of a KWin window, from the first matching KWin window type.
///
/// normal, dialog, utility (tool palettes, toolbars, menus torn off), popup (menus, tooltips,
/// combo lists), shell (desktop background, panels/docks, notifications) and other (anything
/// else, e.g. splash screens).
pub fn window_kind(window: &KWinWindow) -> WindowKind {
    if window.normal {
        WindowKind::Normal
    } else if window.dialog {
        WindowKind::Dialog
    } else if window.utility {
        WindowKind::Utility
    } else if window.popup {
        WindowKind::Popup
    } else if window.desktop || window.dock || window.notification {
        WindowKind::Shell
    } else {
        WindowKind::Other
    }
}

/// Rect requires a positive size, but KWin can report a zero-sized frame or client (e.g. a
/// window that is still mapping). Clamp to 1 so such a window stays listable and addressable.
fn clamped_rect([x, y, width, height]: [i64; 4]) -> Rect {
    Rect { x, y, width: width.max(1), height: height.max(1) }
}

/// The public `Window` of one KWin window.
pub fn window_from_kwin(window: &KWinWindow) -> Window {
    Window {
        id: window.id.clone(),
        app_id: window.app.clone(),
        caption: window.caption.clone(),
        kind: window_kind(window),
        active: window.active,
        frame: clamped_rect(window.frame),
        client: clamped_rect(window.client),
        moveable: window.moveable,
        resizeable: window.resizeable,
        closeable: window.closeable,
        desktops: window.desktops.clone(),
        on_all_desktops: window.on_all_desktops,
    }
}

const EMPTY_KIND: &str = "kind must name at least one window kind \
     (normal, dialog, utility, popup, shell, other).\nOmit kind to match every kind.";
const EMPTY_SELECTOR: &str = "window needs at least one non-empty field \
     (id, app_id, caption, active or kind).\nUse window_list to find a window id.";

/// The set fields of a selector, e.g. `{app_id='kate', kind=['normal']}`.
pub fn describe_selector(selector: &WindowSelector) -> String {
    let mut fields = Vec::new();
    for (name, value) in
        [("id", &selector.id), ("app_id", &selector.app_id), ("caption", &selector.caption)]
    {
        if let Some(value) = value {
            fields.push(format!("{name}={}", repr_str(value)));
        }
    }
    if let Some(active) = selector.active {
        fields.push(format!("active={}", repr_bool(active)));
    }
    if let Some(kinds) = &selector.kind {
        let kinds: Vec<String> = kinds.iter().map(|kind| kind.as_str().to_owned()).collect();
        fields.push(format!("kind={}", repr_list(&kinds)));
    }
    format!("{{{}}}", fields.join(", "))
}

/// The windows matching every set field of `selector`, in their original order.
///
/// `id` is exact; `app_id` (the resource class) and `caption` are case-insensitive substrings;
/// `active` is equality; `kind` is membership. An unset or empty field, or no selector, matches
/// every window of every kind. An empty `kind` list is an error.
pub fn select_windows(
    mut windows: Vec<Window>,
    selector: Option<&WindowSelector>,
) -> Result<Vec<Window>> {
    let Some(selector) = selector else { return Ok(windows) };
    if selector.kind.as_ref().is_some_and(Vec::is_empty) {
        return Err(Error::invalid(EMPTY_KIND));
    }
    let app_id = selector.app_id.as_ref().map(|text| text.to_lowercase());
    let caption = selector.caption.as_ref().map(|text| text.to_lowercase());
    windows.retain(|window| {
        non_empty(&selector.id).is_none_or(|id| window.id == id)
            && app_id.as_ref().is_none_or(|text| window.app_id.to_lowercase().contains(text))
            && caption.as_ref().is_none_or(|text| window.caption.to_lowercase().contains(text))
            && selector.active.is_none_or(|active| window.active == active)
            && selector.kind.as_ref().is_none_or(|kinds| kinds.contains(&window.kind))
    });
    Ok(windows)
}

/// The single window a mutator's selector names.
///
/// The errors teach the next step: an empty selector, no match (an id-only selector names the
/// id), or the ambiguous candidates with their ids and kinds and how to narrow the selector.
pub fn select_one(windows: Vec<Window>, selector: &WindowSelector) -> Result<Window> {
    if selector.is_empty() {
        return Err(Error::invalid(EMPTY_SELECTOR));
    }
    let mut matches = select_windows(windows, Some(selector))?;
    if matches.len() > 1 {
        let candidates: Vec<String> = matches
            .iter()
            .map(|window| {
                let Window { id, app_id, caption, kind, .. } = window;
                format!("{id} {} {} ({})", bare_field(app_id), quoted_field(caption), kind.as_str())
            })
            .collect();
        return Err(Error::Invalid(format!(
            "{} windows match {}: {}\nNarrow the selector: add kind:[\"normal\"] or use id.",
            matches.len(),
            describe_selector(selector),
            candidates.join("; ")
        )));
    }
    matches.pop().ok_or_else(|| {
        let problem = match &selector.id {
            Some(id) if (WindowSelector { id: None, ..selector.clone() }).is_empty() => {
                format!("No window with id {}.", repr_str(id))
            }
            _ => format!("No window matches {}.", describe_selector(selector)),
        };
        Error::Invalid(format!("{problem}\nList windows with window_list."))
    })
}

#[cfg(test)]
pub(crate) mod fake {
    use std::sync::{Arc, Mutex, mpsc};

    use zbus::message::{Message, Type};

    use super::*;
    use crate::bus::test_bus::PrivateBus;

    const TIMEOUT: Duration = Duration::from_secs(10);

    /// What KWin does with one script.
    pub(crate) enum Answer {
        Report(Value),
        /// Refuse to load it.
        Fail(&'static str),
        /// Run it without ever reporting back.
        Silent,
    }

    /// A KWin whose scripting engine gives canned answers, on a bus of its own.
    pub(crate) struct FakeKWin {
        bus: PrivateBus,
        scripts: Arc<Mutex<Vec<&'static str>>>,
    }

    impl FakeKWin {
        /// `answer` gets the name of each script: see [`script_name`].
        pub(crate) fn start(answer: impl FnMut(&'static str) -> Answer + Send + 'static) -> Self {
            let bus = PrivateBus::start();
            let scripts = Arc::new(Mutex::new(Vec::new()));
            let (sender, ready) = mpsc::channel();
            let (address, log) = (bus.address.clone(), scripts.clone());
            std::thread::spawn(move || serve(&address, &log, &sender, answer));
            ready.recv_timeout(TIMEOUT).expect("the fake KWin starts");
            Self { bus, scripts }
        }

        pub(crate) fn address(&self) -> &str {
            &self.bus.address
        }

        /// The names of the scripts loaded so far, in order.
        pub(crate) fn scripts(&self) -> Vec<&'static str> {
            self.scripts.lock().expect("no panic").clone()
        }
    }

    fn script_name(source: &str) -> &'static str {
        [
            ("var out = [];", "windows"),
            ("workspace.activeWindow = w;", "activate"),
            ("w.frameGeometry = geometry;", "set_geometry"),
            ("w.closeWindow();", "close"),
            ("var desktops = [];", "desktops"),
            ("var screens = [];", "outputs"),
            ("var checkOnly = true;", "check_desktop"),
            ("var checkOnly = false;", "set_desktop"),
        ]
        .into_iter()
        .find_map(|(mark, name)| source.contains(mark).then_some(name))
        .expect("a known script")
    }

    fn serve(
        address: &str,
        scripts: &Mutex<Vec<&'static str>>,
        ready: &mpsc::Sender<()>,
        mut answer: impl FnMut(&'static str) -> Answer,
    ) {
        let bus = Bus::connect(address, TIMEOUT).expect("connect the fake KWin");
        let connection = bus.connection();
        let mut calls = MessageStream::from(connection);
        let dbus = "org.freedesktop.DBus";
        let name = (KWIN_SERVICE, 4_u32);
        bus.call(dbus, "/org/freedesktop/DBus", dbus, "RequestName", &name, TIMEOUT)
            .expect("own the name");
        ready.send(()).expect("the test waits");
        // Ends with an error when the test stops the bus.
        let _ = bus.block_on(Duration::from_secs(600), async {
            let mut report = None;
            while let Some(message) = calls.next().await {
                let message = message?;
                if message.message_type() != Type::MethodCall {
                    continue;
                }
                let header = message.header();
                match header.member().expect("calls have a member").as_str() {
                    "loadScript" => {
                        let path: String = message.body().deserialize()?;
                        let source = std::fs::read_to_string(path).expect("a readable script");
                        let name = script_name(&source);
                        scripts.lock().expect("no panic").push(name);
                        report = match answer(name) {
                            Answer::Report(payload) => Some((source, payload.to_string())),
                            Answer::Silent => None,
                            Answer::Fail(text) => {
                                let error = "org.freedesktop.DBus.Error.Failed";
                                let error = Message::error(&header, error).build(&text)?;
                                connection.send(&error).await?;
                                continue;
                            }
                        };
                        connection.reply(&header, &0_i32).await?;
                    }
                    "start" => {
                        connection.reply(&header, &()).await?;
                        if let Some((source, payload)) = report.take() {
                            let (_, call) = source.split_once("callDBus(\"").expect("a report");
                            let (sink, _) = call.split_once('"').expect("a quoted name");
                            connection
                                .call_method(Some(sink), SINK_PATH, Some(sink), "Report", &payload)
                                .await?;
                        }
                    }
                    _ => connection.reply(&header, &true).await?,
                }
            }
            Ok(())
        });
    }

    /// One `windowList()` entry as the script reports it, with `overrides` applied.
    pub(crate) fn record(id: &str, overrides: Value) -> Value {
        let mut record = json!({
            "pid": 100, "id": id, "resourceClass": "x11-app", "caption": id,
            "normal": false, "dialog": false, "utility": false, "popup": false,
            "managed": true, "deleted": false, "desktop": false, "dock": false,
            "notification": false, "active": false, "closeable": true, "moveable": true,
            "resizeable": true, "desktops": ["d1"], "onAllDesktops": false,
            "currentDesktop": "d1", "onCurrentActivity": true,
            "transient": false, "transientFor": null, "modal": false,
            "frame": [10.5, 20, 400, 300], "client": [11.5, 50, 400, 270],
            "buffer": [114.6, -2.4, 1050, 780]
        });
        for (name, value) in overrides.as_object().unwrap() {
            record[name] = value.clone();
        }
        record
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{Answer, FakeKWin, record};
    use super::*;

    #[test]
    fn listed_windows_leave_out_deleted_ones() {
        let kwin = FakeKWin::start(|_| {
            Answer::Report(json!([
                record("{main}", json!({"normal": true, "active": true})),
                record("{closing}", json!({"normal": true, "deleted": true})),
                record(
                    "{wallpaper}",
                    json!({
                        "desktop": true, "moveable": false, "onAllDesktops": true, "desktops": []
                    })
                ),
                record("{menu}", json!({"popup": true, "closeable": false, "resizeable": false})),
            ]))
        });
        let client = KWin::new(kwin.address());
        assert_eq!(client.collect_windows().unwrap().len(), 4);

        let windows: Vec<Window> = client.windows().unwrap().iter().map(window_from_kwin).collect();
        let main = Window {
            id: "{main}".to_owned(),
            app_id: "x11-app".to_owned(),
            caption: "{main}".to_owned(),
            kind: WindowKind::Normal,
            active: true,
            frame: Rect { x: 10, y: 20, width: 400, height: 300 },
            client: Rect { x: 12, y: 50, width: 400, height: 270 },
            moveable: true,
            resizeable: true,
            closeable: true,
            desktops: vec!["d1".to_owned()],
            on_all_desktops: false,
        };
        let wallpaper = Window {
            id: "{wallpaper}".to_owned(),
            caption: "{wallpaper}".to_owned(),
            kind: WindowKind::Shell,
            active: false,
            moveable: false,
            desktops: Vec::new(),
            on_all_desktops: true,
            ..main.clone()
        };
        let menu = Window {
            id: "{menu}".to_owned(),
            caption: "{menu}".to_owned(),
            kind: WindowKind::Popup,
            active: false,
            closeable: false,
            resizeable: false,
            ..main.clone()
        };
        assert_eq!(windows, [main, wallpaper, menu]);
        // Reading is read-only.
        assert_eq!(kwin.scripts(), ["windows", "windows"]);
    }

    #[test]
    fn a_script_that_never_reports_is_an_error_after_its_own_timeout() {
        let kwin = FakeKWin::start(|_| Answer::Silent);
        let started = Instant::now();
        let error = KWin::new(kwin.address()).windows().unwrap_err();
        assert_eq!(error, Error::runtime("KWin did not answer the script within 5s"));
        assert!((REPLY_TIMEOUT..QUERY_TIMEOUT).contains(&started.elapsed()));
    }

    /// No E2E session has an X11 group transient, so the guard is checked in the script itself.
    #[test]
    fn the_desktop_script_checks_group_transients_before_everything_else() {
        let script = render_script(
            SET_DESKTOP_SCRIPT_TEMPLATE,
            &[
                ("window_id", json!("{parent}")),
                ("desktop_id", json!("d2")),
                ("check_only", json!(false)),
            ],
        );
        let position = |text: &str| {
            assert_eq!(script.matches(text).count(), 1, "{text}");
            script.find(text).unwrap()
        };
        let steps = [
            // Every window counts, not only the ones related to the target.
            "for (var u = 0; u < windows.length; u++)",
            "if (windows[u].transient && !windows[u].transientFor) {",
            "result.refused = \"unsupported\";",
            "} else if (result.before.length !== 1 || result.before[0] !== String(desktop.id)) {",
            "var refused = refusal(w, String(desktop.id), windows);",
            "} else if (!checkOnly) {",
            "w.desktops = [desktop];",
        ];
        assert!(steps.map(position).is_sorted(), "{script}");
        // Windows of every kind can be moved.
        assert!(!script.contains("normalWindow"));
    }

    fn parse_one(record: Value) -> KWinWindow {
        let mut windows = parse_windows(&json!([record]).to_string());
        assert_eq!(windows.len(), 1);
        windows.remove(0)
    }

    #[test]
    fn every_window_type_maps_to_its_kind() {
        for (flags, kind) in [
            (json!({"normal": true}), WindowKind::Normal),
            (json!({"dialog": true, "transient": true}), WindowKind::Dialog),
            (json!({"utility": true}), WindowKind::Utility),
            (json!({"popup": true, "managed": false}), WindowKind::Popup),
            (json!({"desktop": true}), WindowKind::Shell),
            (json!({"dock": true}), WindowKind::Shell),
            (json!({"notification": true}), WindowKind::Shell),
            (json!({}), WindowKind::Other),
        ] {
            assert_eq!(window_kind(&parse_one(record("w", flags.clone()))), kind, "{flags}");
        }
    }

    #[test]
    fn geometry_is_rounded_half_to_even_and_sizes_are_clamped() {
        let window = parse_one(record("w", json!({})));
        assert_eq!(window.frame, [10, 20, 400, 300]);
        assert_eq!(window.client, [12, 50, 400, 270]);
        assert_eq!(window.buffer, [115, -2, 1050, 780]);

        let mapping = window_from_kwin(&parse_one(record("w", json!({"frame": [5, 5, 0, -3]}))));
        assert_eq!(mapping.frame, Rect { x: 5, y: 5, width: 1, height: 1 });
    }

    #[test]
    fn transient_relations_survive() {
        let dialog =
            parse_one(record("w", json!({"transient": true, "transientFor": "m", "modal": true})));
        assert_eq!((dialog.transient_for.as_deref(), dialog.modal), (Some("m"), true));
        let group = parse_one(record("w", json!({"transient": true})));
        assert_eq!((group.transient, group.transient_for), (true, None));
    }

    #[test]
    fn records_missing_a_field_are_skipped() {
        for field in ["utility", "transientFor", "buffer"] {
            let mut old = record("old", json!({}));
            old.as_object_mut().unwrap().remove(field);
            let windows = parse_windows(&json!([old, record("ok", json!({}))]).to_string());
            let ids: Vec<&str> = windows.iter().map(|window| window.id.as_str()).collect();
            assert_eq!(ids, ["ok"], "{field}");
        }
        assert!(parse_windows("not json").is_empty());
    }

    #[test]
    fn unusable_current_desktop_is_none() {
        for (current, expected) in [
            (json!("d2"), Some("d2")),
            (json!(null), None),
            (json!(""), None),
            (json!(12), None),
            (json!(false), None),
        ] {
            let window = parse_one(record("w", json!({"currentDesktop": current})));
            assert_eq!(window.current_desktop.as_deref(), expected);
        }
        let mut without = record("w", json!({}));
        without.as_object_mut().unwrap().remove("currentDesktop");
        assert_eq!(parse_one(without).current_desktop, None);
    }

    #[test]
    fn values_stay_literals_in_the_script() {
        let script = render_script(
            "a = {window_id}; b = {desktop_id}; c = {other};",
            &[("window_id", json!("{desktop_id}\"; evil()")), ("desktop_id", json!("é😀"))],
        );
        assert_eq!(
            script,
            r#"a = "{desktop_id}\"; evil()"; b = "\u00e9\ud83d\ude00"; c = {other};"#
        );
    }

    #[test]
    fn malformed_replies_are_refused() {
        let desktops = |payload: Value| {
            decode::<DesktopsReply>(&payload.to_string(), "a malformed desktop list", |_| true)
        };
        assert!(desktops(json!({"desktops": [], "current": "d1", "window": null})).is_ok());
        // An absent window is not the same as a window that was not found.
        assert_eq!(
            desktops(json!({"desktops": [], "current": "d1"})).unwrap_err(),
            Error::runtime(
                "KWin returned a malformed desktop list: {'desktops': [], 'current': 'd1'}"
            )
        );
        assert_eq!(
            desktops(json!([true, null])).unwrap_err(),
            Error::runtime("KWin returned a malformed desktop list: [True, None]")
        );
    }

    #[test]
    fn desktop_assignment_replies_must_be_consistent() {
        let related = json!([{"id": "r", "app": "a", "caption": "c", "desktops": ["d1"]}]);
        for (fields, valid) in [
            (json!({"windowFound": false}), true),
            (json!({}), true),
            (json!({"before": null}), false),
            (json!({"related": related}), false),
            (json!({"refused": "unsupported"}), true),
            (json!({"refused": "unsupported", "desktopFound": false}), false),
            (json!({"refused": "related", "related": related}), true),
            (json!({"refused": "related", "related": []}), false),
            (json!({"refused": "related"}), false),
            (json!({"refused": "else"}), false),
            (json!({"current": null}), false),
        ] {
            let mut payload = json!({
                "windowFound": true, "desktopFound": true, "current": "d1",
                "before": ["d1"], "beforeOnAllDesktops": false
            });
            for (name, value) in fields.as_object().unwrap() {
                payload[name] = value.clone();
            }
            let reply = decode(&payload.to_string(), "it", SetDesktopReply::is_consistent);
            assert_eq!(reply.is_ok(), valid, "{fields}");
        }
    }

    fn window(id: &str, app_id: &str, caption: &str, kind: WindowKind) -> Window {
        Window {
            id: id.to_owned(),
            app_id: app_id.to_owned(),
            caption: caption.to_owned(),
            kind,
            active: id == "{zoo-main}",
            frame: clamped_rect([0, 0, 400, 300]),
            client: clamped_rect([0, 30, 400, 270]),
            moveable: true,
            resizeable: true,
            closeable: true,
            desktops: vec!["d1".to_owned()],
            on_all_desktops: false,
        }
    }

    fn pool() -> Vec<Window> {
        vec![
            window("{zoo-main}", "window-zoo", "Zoo", WindowKind::Normal),
            window("{zoo-menu}", "window-zoo", "", WindowKind::Popup),
            window("{zoo-tools}", "window-zoo", "Tools", WindowKind::Utility),
            window("{kcalc}", "org.kde.kcalc", "KCalc", WindowKind::Normal),
            window("{kcalc-about}", "org.kde.kcalc", "About KCalc", WindowKind::Dialog),
            window("{twin-a}", "twin", "Same Caption", WindowKind::Normal),
            window("{twin-b}", "twin", "Same Caption", WindowKind::Normal),
            window("{panel}", "plasmashell", "Panel", WindowKind::Shell),
            window("{splash}", "splash", "Loading", WindowKind::Other),
        ]
    }

    fn selector(fields: Value) -> WindowSelector {
        serde_json::from_value(fields).unwrap()
    }

    #[test]
    fn selector_matching_rules() {
        let all: Vec<String> = pool().into_iter().map(|window| window.id).collect();
        let all: Vec<&str> = all.iter().map(String::as_str).collect();
        let cases: [(Value, &[&str]); 19] = [
            (json!({}), &all),
            (json!({"id": "", "app_id": "", "caption": ""}), &all),
            (json!({"id": "", "caption": "about"}), &["{kcalc-about}"]),
            (json!({"id": "{kcalc-about}"}), &["{kcalc-about}"]),
            (json!({"id": "{KCALC}"}), &[]),
            (json!({"id": "kcalc"}), &[]),
            (json!({"app_id": "KCALC"}), &["{kcalc}", "{kcalc-about}"]),
            (json!({"caption": "same"}), &["{twin-a}", "{twin-b}"]),
            (json!({"active": true}), &["{zoo-main}"]),
            (json!({"active": false}), &all[1..]),
            (json!({"kind": ["normal"]}), &["{zoo-main}", "{kcalc}", "{twin-a}", "{twin-b}"]),
            (json!({"kind": ["shell"]}), &["{panel}"]),
            (json!({"kind": ["other"]}), &["{splash}"]),
            (json!({"app_id": "window-zoo", "active": false}), &["{zoo-menu}", "{zoo-tools}"]),
            (json!({"app_id": "zz-none"}), &[]),
            (json!({"kind": ["dialog", "utility"]}), &["{zoo-tools}", "{kcalc-about}"]),
            (json!({"app_id": "window-zoo", "kind": ["normal"]}), &["{zoo-main}"]),
            (json!({"app_id": "kcalc", "caption": "about"}), &["{kcalc-about}"]),
            (json!({"id": "{kcalc}", "kind": ["dialog"]}), &[]),
        ];
        for (fields, expected) in cases {
            let selected = select_windows(pool(), Some(&selector(fields.clone()))).unwrap();
            let ids: Vec<&str> = selected.iter().map(|window| window.id.as_str()).collect();
            assert_eq!(ids, expected, "{fields}");
        }
        assert_eq!(select_windows(pool(), None).unwrap(), pool());
    }

    #[test]
    fn select_one_returns_the_only_match_or_teaches() {
        for (fields, expected) in [
            (json!({"id": "{kcalc-about}"}), "{kcalc-about}"),
            (json!({"app_id": "window-zoo", "kind": ["normal"]}), "{zoo-main}"),
            (json!({"active": true}), "{zoo-main}"),
            (json!({"kind": ["utility"]}), "{zoo-tools}"),
        ] {
            let found = select_one(pool(), &selector(fields.clone())).unwrap();
            assert_eq!(found.id, expected, "{fields}");
        }

        for (fields, expected) in [
            (
                json!({"app_id": "window-zoo"}),
                "3 windows match {app_id='window-zoo'}: \
                 {zoo-main} window-zoo \"Zoo\" (normal); {zoo-menu} window-zoo \"\" (popup); \
                 {zoo-tools} window-zoo \"Tools\" (utility)\n\
                 Narrow the selector: add kind:[\"normal\"] or use id.",
            ),
            (
                json!({"app_id": "twin", "caption": "Same Caption", "kind": ["normal"]}),
                "2 windows match {app_id='twin', caption='Same Caption', kind=['normal']}: \
                 {twin-a} twin \"Same Caption\" (normal); {twin-b} twin \"Same Caption\" (normal)\n\
                 Narrow the selector: add kind:[\"normal\"] or use id.",
            ),
            (
                json!({"id": "{nope}"}),
                "No window with id '{nope}'.\nList windows with window_list.",
            ),
            (
                json!({"id": "{kcalc}", "kind": ["dialog"]}),
                "No window matches {id='{kcalc}', kind=['dialog']}.\n\
                 List windows with window_list.",
            ),
            (
                json!({"app_id": "zz", "caption": "x", "active": false}),
                "No window matches {app_id='zz', caption='x', active=False}.\n\
                 List windows with window_list.",
            ),
        ] {
            let error = select_one(pool(), &selector(fields)).unwrap_err();
            assert_eq!(error, Error::invalid(expected));
        }
    }

    #[test]
    fn a_selector_is_described_by_its_set_fields_in_order() {
        let every =
            json!({"kind": ["normal"], "active": true, "caption": "c", "app_id": "a", "id": "i"});
        assert_eq!(
            describe_selector(&selector(every)),
            "{id='i', app_id='a', caption='c', active=True, kind=['normal']}"
        );
        assert_eq!(describe_selector(&WindowSelector::default()), "{}");
    }

    #[test]
    fn empty_selectors_are_refused() {
        // An empty string is a substring of every caption and app_id: it must not select the
        // window that happens to be alone.
        for fields in [
            json!({}),
            json!({"caption": ""}),
            json!({"app_id": ""}),
            json!({"id": ""}),
            json!({"app_id": "", "id": ""}),
        ] {
            let alone = pool().drain(..1).collect();
            let error = select_one(alone, &selector(fields)).unwrap_err();
            assert_eq!(
                error,
                Error::invalid(
                    "window needs at least one non-empty field \
                     (id, app_id, caption, active or kind).\n\
                     Use window_list to find a window id."
                )
            );
        }

        let no_kind = WindowSelector { kind: Some(Vec::new()), ..WindowSelector::default() };
        let expected = Error::invalid(
            "kind must name at least one window kind \
             (normal, dialog, utility, popup, shell, other).\nOmit kind to match every kind.",
        );
        assert_eq!(select_windows(pool(), Some(&no_kind)).unwrap_err(), expected);
        assert_eq!(select_one(pool(), &no_kind).unwrap_err(), expected);
    }
}
