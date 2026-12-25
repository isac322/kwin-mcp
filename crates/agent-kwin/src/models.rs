//! Shared input types and result models of the tools, with their text rendering.
//!
//! Every tool parameter that is an object is one of the input types below, and every tool returns
//! one of the result types. The server publishes a result as `structuredContent`; the
//! human-readable text that the MCP server, the REPL and the CLI print is `render()`, so all
//! surfaces are identical by construction.
//!
//! Input types forbid unknown keys. Result types carry every value their text needs, so a
//! deserialized result renders the same text. Field order is the published JSON key order.

use indexmap::IndexMap;
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::Value;

use crate::error::{Error, Result};
use crate::pyfmt::{
    bare_field, bare_list, fmt_g, is_space, prose_field, quoted_field, repr_float, repr_list,
    repr_str, write_json_string,
};
use crate::spoken_name::normalize_spoken_name;

// ── Enumerations ─────────────────────────────────────────────────────────

macro_rules! literal {
    (
        $(#[$meta:meta])*
        $name:ident { $($(#[$variant_meta:meta])* $variant:ident = $text:literal),+ $(,)? }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum $name {
            $($(#[$variant_meta])* #[serde(rename = $text)] $variant),+
        }

        impl $name {
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text),+
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

literal!(MouseButtonName { Left = "left", Right = "right", Middle = "middle" });
literal!(ScrollAxis { Vertical = "vertical", Horizontal = "horizontal" });
literal!(ScrollUnit { SmoothStep = "smooth_step", Detent = "detent" });
literal!(PointerHoldPhase { Press = "press", Move = "move", Release = "release" });
literal!(KeyboardHoldPhase { Press = "press", Release = "release" });
literal!(TypeMethod { Keys = "keys", Unicode = "unicode" });
literal!(HomeMode { Host = "host", Isolated = "isolated" });
literal!(
    #[derive(Default)]
    WaitUntil { #[default] Present = "present", Absent = "absent" }
);
literal!(
    #[derive(Default)]
    MatchMode { #[default] Substring = "substring", Exact = "exact", Spoken = "spoken" }
);
literal!(WindowKind {
    Normal = "normal",
    Dialog = "dialog",
    Utility = "utility",
    Popup = "popup",
    Shell = "shell",
    Other = "other",
});
literal!(SessionKind { Virtual = "virtual", Live = "live" });
literal!(AccessibilityState {
    On = "on",
    SwitchedOn = "switched_on",
    Off = "off",
    Unavailable = "unavailable",
});
literal!(CloseConsent {
    NotRequired = "not_required",
    Accepted = "accepted",
    NotConfirmed = "not_confirmed",
    Declined = "declined",
    Cancelled = "cancelled",
    Unsupported = "unsupported",
});
literal!(CloseRefusal {
    NoWindow = "no_window",
    NotCloseable = "not_closeable",
    NoConsent = "no_consent",
});
literal!(Dispatch { Confirmed = "confirmed", SentUnconfirmed = "sent_unconfirmed" });
literal!(Coverage { Full = "full", Partial = "partial" });
literal!(RouteKind { Wtype = "wtype", Paste = "paste" });
literal!(InputBackendKind { Eis = "eis" });

// ── Input types ──────────────────────────────────────────────────────────

/// Global logical px.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Point {
    pub x: i64,
    pub y: i64,
}

/// Centre of a ref's live rect + offset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ElementPoint {
    pub r#ref: String,
    #[serde(default)]
    pub dx: i64,
    #[serde(default)]
    pub dy: i64,
}

/// A point on screen: either arm forbids extra keys, so `{x, y, ref}` matches neither.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Target {
    Point(Point),
    Element(ElementPoint),
}

/// Global logical px.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rect {
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
}

/// Omitted fields keep their value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PartialRect {
    pub x: Option<i64>,
    pub y: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

impl PartialRect {
    pub fn validate(&self) -> Result<()> {
        if *self == Self::default() {
            return Err(Error::invalid("frame needs at least one of x, y, width or height"));
        }
        Ok(())
    }
}

/// Intermediate drag point; the pointer pauses dwell_ms there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Waypoint {
    pub x: i64,
    pub y: i64,
    #[serde(default)]
    pub dwell_ms: i64,
}

/// Frames taken delays_ms after the action ends; same options as screen_capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capture {
    pub delays_ms: Vec<i64>,
    pub region: Option<Rect>,
    pub max_edge: Option<i64>,
    #[serde(default)]
    pub include_cursor: bool,
}

/// Poll until true; timeout returns satisfied=false.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Wait {
    pub until: WaitUntil,
    pub timeout_ms: i64,
    pub poll_interval_ms: i64,
}

impl Default for Wait {
    fn default() -> Self {
        Self { until: WaitUntil::Present, timeout_ms: 5000, poll_interval_ms: 200 }
    }
}

/// Kept after session end. home needs home='isolated'.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Retention {
    pub artifacts: bool,
    pub home: bool,
}

/// AND-ed filters; app/query/role case-insensitive, states = exact AT-SPI state names; {} = all.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Locator {
    pub app: Option<String>,
    pub query: Option<String>,
    pub r#match: MatchMode,
    pub role: Option<String>,
    pub states: Option<Vec<String>>,
}

impl Locator {
    /// Non-substring modes need a meaningful accessible-name query.
    pub fn validate(&self) -> Result<()> {
        let query = match (self.r#match, self.query.as_deref()) {
            (MatchMode::Substring, _) => return Ok(()),
            (_, None) => return Err(Error::invalid("match requires query")),
            (_, Some(query)) => query,
        };
        if self.r#match == MatchMode::Exact && query.chars().all(is_space) {
            return Err(Error::invalid("exact matching requires a non-blank query"));
        }
        if self.r#match == MatchMode::Spoken && normalize_spoken_name(query).words.is_empty() {
            return Err(Error::invalid("spoken matching requires a query containing words"));
        }
        Ok(())
    }

    /// Whether the locator selects every element (`{}`; empty values count as unset).
    pub fn is_empty(&self) -> bool {
        non_empty(&self.app).is_none()
            && non_empty(&self.query).is_none()
            && non_empty(&self.role).is_none()
            && self.states.as_ref().is_none_or(Vec::is_empty)
    }

    /// The depth an element_query searches when none is given. A search for particular elements
    /// must not miss what element_act would find; a listing of everything there would be huge.
    pub fn default_max_depth(&self) -> i64 {
        if self.names_elements() { 64 } else { 15 }
    }

    /// Whether the locator says more than which application to look in.
    pub fn names_elements(&self) -> bool {
        !Self { app: None, ..self.clone() }.is_empty()
    }

    /// Describes the criteria, e.g. `query='7', states=['focused']`, or `(all)`.
    pub fn describe(&self) -> String {
        let mut criteria = Vec::new();
        if let Some(query) = non_empty(&self.query) {
            criteria.push(format!("query='{query}'"));
        }
        if self.r#match != MatchMode::Substring {
            criteria.push(format!("match='{}'", self.r#match));
        }
        if let Some(role) = non_empty(&self.role) {
            criteria.push(format!("role='{role}'"));
        }
        if let Some(states) = self.states.as_ref().filter(|states| !states.is_empty()) {
            criteria.push(format!("states={}", repr_list(states)));
        }
        if let Some(app) = non_empty(&self.app) {
            criteria.push(format!("app='{app}'"));
        }
        if criteria.is_empty() { "(all)".to_owned() } else { criteria.join(", ") }
    }
}

/// A ref minted by element_query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefAddr {
    pub r#ref: String,
}

/// Strict: depth 64, fail-closed, exactly one (element, action).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrictAddr {
    pub strict: Locator,
}

/// One element to act on: `{ref}` or `{strict: Locator}`; `{ref, strict}` matches neither arm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ElementAddress {
    Ref(RefAddr),
    Strict(StrictAddr),
}

/// AND-ed filters over all windows; mutators need exactly one match (errors list ids and kinds).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowSelector {
    pub id: Option<String>,
    pub app_id: Option<String>,
    pub caption: Option<String>,
    pub active: Option<bool>,
    pub kind: Option<Vec<WindowKind>>,
}

impl WindowSelector {
    /// Whether no field is set (`{}`), which no mutator accepts.
    ///
    /// A selector of only empty strings counts too: `caption=""` is a substring of every caption,
    /// so it would otherwise select whatever window happens to be alone.
    pub fn is_empty(&self) -> bool {
        self.active.is_none() && self.only_active_may_be_set()
    }

    /// Whether the filter is exactly `{active: true}` (the active-window query).
    fn is_active_only(&self) -> bool {
        self.active == Some(true) && self.only_active_may_be_set()
    }

    fn only_active_may_be_set(&self) -> bool {
        non_empty(&self.id).is_none()
            && non_empty(&self.app_id).is_none()
            && non_empty(&self.caption).is_none()
            && self.kind.is_none()
    }
}

/// Typed D-Bus argument.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TypedArg {
    pub r#type: String,
    pub value: Value,
    pub element_type: Option<String>,
    pub key_type: Option<String>,
    pub value_type: Option<String>,
}

/// One dbus_call argument: `type:value` text or a typed object.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum DbusArg {
    Text(String),
    Typed(TypedArg),
}

// Not derived: the buffer of an untagged enum refuses an integer beyond 64 bits.
impl<'de> Deserialize<'de> for DbusArg {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match Value::deserialize(deserializer)? {
            Value::String(text) => Ok(Self::Text(text)),
            typed => TypedArg::deserialize(typed).map(Self::Typed).map_err(de::Error::custom),
        }
    }
}

// ── Shared result parts ──────────────────────────────────────────────────

/// The value unless it is unset or empty, which Python's truth tests treat alike.
pub(crate) fn non_empty(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|value| !value.is_empty())
}

/// An optional text as Python prints it.
fn or_none(value: &Option<String>) -> &str {
    value.as_deref().unwrap_or("None")
}

fn int_or_none(value: Option<i64>) -> String {
    value.map_or_else(|| "None".to_owned(), |value| value.to_string())
}

fn py_bool(value: bool) -> &'static str {
    if value { "True" } else { "False" }
}

fn rect_text(rect: &Rect) -> String {
    format!("({}, {}, {}x{})", rect.x, rect.y, rect.width, rect.height)
}

fn point_text(point: Option<Point>) -> String {
    point.map_or_else(|| "(unknown)".to_owned(), |point| format!("({}, {})", point.x, point.y))
}

fn all_desktops_text(on_all_desktops: bool) -> &'static str {
    if on_all_desktops { " (all desktops)" } else { "" }
}

fn push_warnings(lines: &mut Vec<String>, warnings: &[String]) {
    lines.extend(warnings.iter().map(|warning| format!("Warning: {warning}")));
}

fn push_frames(lines: &mut Vec<String>, frames: &[Frame]) {
    if frames.is_empty() {
        return;
    }
    lines.push(format!("Captured {} frames:", frames.len()));
    for frame in frames {
        let delay = frame.delay_ms.unwrap_or(0);
        lines.push(format!("  {delay}ms: {} ({:.1} KB)", frame.path, frame.size_kb));
        lines.push(format!("    {}", frame.coordinate_space));
        lines.push(format!("    {}", frame.image_line()));
    }
}

/// Mouse buttons and keys agent-kwin holds pressed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HeldInput {
    pub buttons: Vec<String>,
    pub keys: Vec<String>,
}

impl HeldInput {
    pub fn is_empty(&self) -> bool {
        self.buttons.is_empty() && self.keys.is_empty()
    }

    /// `left, shift`: buttons first, then keys, each in press order.
    pub fn render(&self) -> String {
        let names: Vec<&str> = self.buttons.iter().chain(&self.keys).map(String::as_str).collect();
        names.join(", ")
    }
}

/// Image px to logical px: logical = origin + image_px / scale.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ImageMapping {
    pub scale: f64,
    pub origin: Point,
}

/// One saved PNG of the workspace (or of a region of it).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    pub delay_ms: Option<i64>,
    pub path: String,
    pub uri: String,
    pub width: i64,
    pub height: i64,
    pub size_kb: f64,
    pub mapping: Option<ImageMapping>,
    pub coverage: Coverage,
    pub coordinate_space: String,
}

impl Frame {
    fn image_line(&self) -> String {
        let scale = self
            .mapping
            .as_ref()
            .map_or_else(|| "unavailable".to_owned(), |mapping| fmt_g(mapping.scale));
        format!("Image: {}x{} px; scale {scale}; resource {}", self.width, self.height, self.uri)
    }

    /// The screen_capture text: path with size, coordinate space, image line.
    pub fn render(&self) -> String {
        format!(
            "Screenshot saved: {} ({:.1} KB)\n{}\n{}",
            self.path,
            self.size_kb,
            self.coordinate_space,
            self.image_line()
        )
    }
}

// ── Elements ─────────────────────────────────────────────────────────────

/// One AT-SPI element; rect is global logical px, or null with the reason.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UIElement {
    pub r#ref: String,
    pub role: String,
    pub name: String,
    pub description: String,
    pub states: Vec<String>,
    pub depth: i64,
    pub app: String,
    pub window_id: Option<String>,
    pub child_count: i64,
    pub rect: Option<Rect>,
    pub unavailable: Option<String>,
    pub actions: Vec<String>,
    pub text: String,
    pub value: Option<f64>,
    pub value_max: Option<f64>,
}

impl UIElement {
    fn display_name(&self) -> &str {
        match (self.name.as_str(), self.depth) {
            ("", ..=0) => "(unnamed)",
            ("", 1) => "(untitled)",
            (name, _) => name,
        }
    }

    fn push_body(&self, out: &mut String) {
        out.push_str(&format!(
            "- [{}] {}",
            bare_field(&self.role),
            quoted_field(self.display_name())
        ));
        if !self.states.is_empty() {
            out.push_str(&format!(" ({})", self.states.join(", ")));
        }
        // The reason a rect is unavailable, so callers never click a guess.
        match &self.rect {
            Some(rect) => out.push_str(&format!(" @ screen {}", rect_text(rect))),
            None => {
                out.push_str(&format!(" @ unavailable ({})", or_none(&self.unavailable)));
            }
        }
        if !self.text.is_empty() {
            out.push_str(&format!(" text={}", repr_str(&self.text)));
        }
        if let (Some(value), Some(max)) = (self.value, self.value_max) {
            out.push_str(&format!(" value={}/{}", fmt_g(value), fmt_g(max)));
        }
        if !self.actions.is_empty() {
            out.push_str(&format!(" [actions: {}]", bare_list(&self.actions)));
        }
    }

    fn push_tags(&self, out: &mut String, show_app: bool, show_window: bool) {
        out.push_str(&format!(" [ref={}", self.r#ref));
        if self.depth <= 0 {
            out.push_str(&format!(", children={}", self.child_count));
        }
        if show_app {
            out.push_str(&format!(", app={}", repr_str(&self.app)));
        }
        if show_window {
            out.push_str(", window=");
            out.push_str(self.window_id.as_deref().unwrap_or("none"));
        }
        out.push(']');
    }

    /// One element on its own, with its app and window.
    pub fn render(&self) -> String {
        let mut out = String::new();
        self.push_body(&mut out);
        let show_app = self.depth > 0 || self.app != self.name;
        self.push_tags(&mut out, show_app, self.window_id.is_some());
        out
    }
}

/// Appends pre-order lines, each after a newline and indented two spaces per depth.
///
/// `app` and `window` are printed only where they change from the previous line; an application
/// line (depth 0) resets both, and its own name is its app.
fn push_elements(out: &mut String, elements: &[UIElement]) {
    let mut last_app = None;
    let mut last_window = None;
    for element in elements {
        let app = Some(element.app.as_str());
        let window = element.window_id.as_deref();
        let (show_app, show_window) = if element.depth <= 0 {
            (element.app != element.name, window.is_some())
        } else {
            (app != last_app, window != last_window)
        };
        (last_app, last_window) = (app, window);
        out.push('\n');
        for _ in 0..element.depth {
            out.push_str("  ");
        }
        element.push_body(out);
        element.push_tags(out, show_app, show_window);
    }
}

/// Outcome of an element_query wait.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElementWaitResult {
    pub until: WaitUntil,
    pub timeout_ms: i64,
    pub satisfied: bool,
    pub elapsed_ms: i64,
}

impl ElementWaitResult {
    pub fn render(&self) -> String {
        let Self { until, timeout_ms, elapsed_ms, .. } = self;
        if self.satisfied {
            format!("Wait satisfied (until={until}) after {elapsed_ms} ms")
        } else {
            format!(
                "NOT SATISFIED: Timeout after {timeout_ms} ms \
                 (until={until}, elapsed {elapsed_ms} ms)"
            )
        }
    }
}

/// Where the name of an application that did not answer comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NameSource {
    Current,
    LastKnown,
    Unknown,
}

/// An application that did not answer: its elements may be missing, not gone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnansweredApp {
    pub app: Option<String>,
    pub pid: Option<i64>,
    pub name_source: NameSource,
    /// False when locator.app excludes it.
    pub in_scope: bool,
}

impl UnansweredApp {
    fn render(&self) -> String {
        let name = match &self.app {
            Some(app) => bare_field(app),
            None => "an application of unknown name".into(),
        };
        let pid = self.pid.map(|pid| format!(" (pid {pid})")).unwrap_or_default();
        if self.in_scope {
            format!(
                "INCOMPLETE: {name}{pid} did not answer; its elements may be missing, not gone."
            )
        } else {
            format!("Note: {name}{pid} did not answer; locator.app excludes it.")
        }
    }
}

/// The walk stopped at max_depth above elements it did not search.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepthLimit {
    pub max_depth: i64,
    pub unsearched_subtrees: i64,
}

impl DepthLimit {
    fn render(&self) -> String {
        let Self { max_depth, unsearched_subtrees } = self;
        format!(
            "Note: elements below max_depth={max_depth} were not searched \
             ({unsearched_subtrees} subtrees); pass a larger max_depth to include them."
        )
    }
}

/// Elements matching the locator, in pre-order, and what the last poll could not read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElementList {
    #[serde(default)]
    pub locator: Locator,
    pub elements: Vec<UIElement>,
    pub wait: Option<ElementWaitResult>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub unanswered: Vec<UnansweredApp>,
    #[serde(default)]
    pub depth_limit: Option<DepthLimit>,
}

impl ElementList {
    /// What limits the result, before anything that could be read as an absence.
    fn push_notes(&self, out: &mut String) {
        let mut lines: Vec<String> = self.unanswered.iter().map(UnansweredApp::render).collect();
        push_warnings(&mut lines, &self.warnings);
        lines.extend(self.depth_limit.as_ref().map(DepthLimit::render));
        for line in lines {
            out.push_str(&line);
            out.push('\n');
        }
    }

    fn push_listing(&self, out: &mut String) {
        let count = self.elements.len();
        match (self.locator.is_empty(), count) {
            (true, 0) => out.push_str("(no accessible applications found)"),
            (true, _) => out.push_str(&format!("# Accessibility Tree ({count} elements)\n")),
            (false, 0) => {
                out.push_str(&format!("No elements found matching {}", self.locator.describe()))
            }
            (false, _) => out.push_str(&format!(
                "Found {count} elements matching {}:\n",
                self.locator.describe()
            )),
        }
        push_elements(out, &self.elements);
    }

    /// Tree header for an empty locator, `Found N` header otherwise.
    ///
    /// A wait that timed out puts its `NOT SATISFIED:` line first; a satisfied wait reports its
    /// elapsed time last. The notes come between that first line and the listing.
    pub fn render(&self) -> String {
        let mut out = String::new();
        if let Some(wait) = self.wait.as_ref().filter(|wait| !wait.satisfied) {
            out.push_str(&wait.render());
            out.push('\n');
        }
        self.push_notes(&mut out);
        self.push_listing(&mut out);
        if let Some(wait) = self.wait.as_ref().filter(|wait| wait.satisfied) {
            out.push('\n');
            out.push_str(&wait.render());
        }
        out
    }
}

// ── Windows and desktops ─────────────────────────────────────────────────

/// One KWin window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    pub id: String,
    pub app_id: String,
    pub caption: String,
    pub kind: WindowKind,
    pub active: bool,
    pub frame: Rect,
    pub client: Rect,
    pub moveable: bool,
    pub resizeable: bool,
    pub closeable: bool,
    pub desktops: Vec<String>,
    pub on_all_desktops: bool,
}

impl Window {
    pub fn render(&self) -> String {
        [
            format!(
                "- {} {}{}",
                bare_field(&self.app_id),
                quoted_field(&self.caption),
                if self.active { " [active]" } else { "" }
            ),
            format!("    id:     {}", self.id),
            format!("    frame:  {}", rect_text(&self.frame)),
            format!("    client: {}", rect_text(&self.client)),
            format!("    kind:   {}", self.kind),
            format!(
                "    moveable: {}, resizeable: {}, closeable: {}",
                py_bool(self.moveable),
                py_bool(self.resizeable),
                py_bool(self.closeable)
            ),
            format!(
                "    desktops: {}{}",
                repr_list(&self.desktops),
                all_desktops_text(self.on_all_desktops)
            ),
        ]
        .join("\n")
    }
}

/// Windows matching the filter, in KWin's window list order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowList {
    pub filter: Option<WindowSelector>,
    #[serde(default)]
    pub windows: Vec<Window>,
}

impl WindowList {
    pub fn render(&self) -> String {
        let filter = self.filter.as_ref();
        let only_active = filter.is_some_and(WindowSelector::is_active_only);
        match self.windows.as_slice() {
            [] => {
                if let Some(id) = filter.and_then(|filter| non_empty(&filter.id)) {
                    format!("No window with id {}.", repr_str(id))
                } else if let Some(app_id) = filter.and_then(|filter| non_empty(&filter.app_id)) {
                    format!("No windows found for '{app_id}'.")
                } else if only_active {
                    "No active window.".to_owned()
                } else {
                    "No windows found.".to_owned()
                }
            }
            [window] if only_active => format!("Active window:\n{}", window.render()),
            windows => {
                let mut lines = vec![format!("Windows ({}):", windows.len())];
                lines.extend(windows.iter().map(Window::render));
                lines.join("\n")
            }
        }
    }
}

/// One KWin virtual desktop; id is stable while the desktop exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Desktop {
    pub id: String,
    pub name: String,
    pub current: bool,
}

/// Virtual desktops in pager order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopList {
    #[serde(default)]
    pub desktops: Vec<Desktop>,
    pub current_desktop_id: Option<String>,
}

impl DesktopList {
    pub fn render(&self) -> String {
        if self.desktops.is_empty() {
            return "No virtual desktops found.".to_owned();
        }
        let mut lines = vec![format!("Virtual desktops ({}):", self.desktops.len())];
        for Desktop { id, name, current } in &self.desktops {
            let marker = if *current { " [current]" } else { "" };
            lines.push(format!("- {}{marker}\n    id: {id}", quoted_field(name)));
        }
        lines.join("\n")
    }
}

fn vanished_line(observation_error: Option<&str>) -> String {
    match observation_error {
        Some(error) => {
            format!(
                "observation failed: {} (the window may already have moved)",
                prose_field(error)
            )
        }
        None => "observed: window no longer exists (it closed or its client exited)".to_owned(),
    }
}

/// Result of window_focus; window is observed after the activation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowFocusResult {
    pub window_id: String,
    pub window: Option<Window>,
    pub observation_error: Option<String>,
    #[serde(default)]
    pub frames: Vec<Frame>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

impl WindowFocusResult {
    pub fn render(&self) -> String {
        let mut lines = match &self.window {
            Some(window) => {
                vec![
                    format!(
                        "Focused: {} {}",
                        bare_field(&window.app_id),
                        prose_field(&window.caption)
                    ),
                    window.render(),
                ]
            }
            None => vec![
                format!("Focused: {}", self.window_id),
                vanished_line(self.observation_error.as_deref()),
            ],
        };
        push_frames(&mut lines, &self.frames);
        push_warnings(&mut lines, &self.warnings);
        lines.join("\n")
    }
}

/// The window's state when window_place was requested.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaceBefore {
    pub app_id: String,
    pub caption: String,
    pub frame: Rect,
    pub desktops: Vec<String>,
    pub on_all_desktops: bool,
    pub moveable: bool,
    pub resizeable: bool,
}

/// Per requested part: true = observed applied; null = not requested.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaceApplied {
    pub frame: Option<bool>,
    pub desktop: Option<bool>,
}

/// Result of window_place, read back after KWin applied it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowPlaceResult {
    pub window_id: String,
    pub requested_frame: Option<PartialRect>,
    pub requested_desktop: Option<String>,
    pub window: Option<Window>,
    pub observation_error: Option<String>,
    pub before: PlaceBefore,
    pub applied: PlaceApplied,
    #[serde(default)]
    pub pending: Vec<String>,
    pub current_desktop_before: Option<String>,
    pub current_desktop_after: Option<String>,
    #[serde(default)]
    pub frames: Vec<Frame>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

impl WindowPlaceResult {
    fn push_desktop_lines(&self, lines: &mut Vec<String>, desktop_id: &str) {
        let status = if self.applied.desktop == Some(true) { "set" } else { "not confirmed" };
        lines.push(format!("Window desktop {status}: {} -> {desktop_id}", self.window_id));
        lines.push(format!(
            "before:   {}{}",
            repr_list(&self.before.desktops),
            all_desktops_text(self.before.on_all_desktops)
        ));
        if let Some(window) = &self.window {
            lines.push(format!("observed: {}", repr_list(&window.desktops)));
        }
        lines.push(format!(
            "current desktop: {} -> {}",
            or_none(&self.current_desktop_before),
            or_none(&self.current_desktop_after)
        ));
    }

    fn push_frame_lines(&self, lines: &mut Vec<String>, frame: &PartialRect) {
        let before = &self.before;
        lines.push(format!(
            "Geometry update requested: {} {} ({})",
            bare_field(&before.app_id),
            quoted_field(&before.caption),
            self.window_id
        ));
        lines.push(format!("before:    {}", rect_text(&before.frame)));
        lines.push(format!(
            "requested: x={}, y={}, width={}, height={}",
            int_or_none(frame.x),
            int_or_none(frame.y),
            int_or_none(frame.width),
            int_or_none(frame.height)
        ));
        if let Some(window) = &self.window {
            lines.push(format!("observed:  {}", rect_text(&window.frame)));
            if !self.pending.is_empty() {
                lines.push(format!(
                    "not yet applied: {} \
                     (the client may still be applying the change; verify with window_list)",
                    self.pending.join(", ")
                ));
            }
        }
    }

    /// Desktop part first, then the frame part (the order KWin applies them).
    pub fn render(&self) -> String {
        let mut lines = Vec::new();
        if let Some(desktop_id) = &self.requested_desktop {
            self.push_desktop_lines(&mut lines, desktop_id);
        }
        if let Some(frame) = &self.requested_frame {
            self.push_frame_lines(&mut lines, frame);
        }
        if self.window.is_none() {
            lines.push(vanished_line(self.observation_error.as_deref()));
        }
        lines.push(format!(
            "moveable: {}, resizeable: {}",
            py_bool(self.before.moveable),
            py_bool(self.before.resizeable)
        ));
        if let Some(window) = &self.window {
            lines.push(window.render());
        }
        push_frames(&mut lines, &self.frames);
        push_warnings(&mut lines, &self.warnings);
        lines.join("\n")
    }
}

/// Result of window_close; outcomes other than a request are refusals, not errors.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowCloseResult {
    pub window_id: String,
    pub app_id: Option<String>,
    pub caption: Option<String>,
    pub requested: bool,
    pub consent: Option<CloseConsent>,
    pub refusal: Option<CloseRefusal>,
    #[serde(default)]
    pub frames: Vec<Frame>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

impl WindowCloseResult {
    fn outcome(&self) -> String {
        let id = &self.window_id;
        let name = format!(
            "{} {}",
            bare_field(or_none(&self.app_id)),
            quoted_field(or_none(&self.caption))
        );
        if self.requested {
            return format!(
                "Close requested: {name} ({id}). The app may keep the window open, \
                 for example to ask about unsaved changes; check window_list."
            );
        }
        match (self.refusal, self.consent) {
            (Some(CloseRefusal::NoWindow), _) => format!("No window with id {}.", repr_str(id)),
            (Some(CloseRefusal::NotCloseable), _) => {
                format!("Window {name} ({id}) cannot be closed.")
            }
            (_, Some(CloseConsent::NotConfirmed)) => {
                format!("window_close not performed: the user did not confirm closing window {id}.")
            }
            (_, Some(CloseConsent::Declined)) => format!(
                "window_close not performed: the user declined closing window {id}. \
                 Do not retry unless the user asks."
            ),
            // A cancel is not a refusal: a headless client (claude -p, for example) cancels every
            // confirmation without showing it to anyone.
            (_, Some(CloseConsent::Cancelled)) => format!(
                "window_close not performed: the confirmation for window {id} \
                 was dismissed or never shown (a client with no one to answer cancels it \
                 automatically). If the user asked to close this window, close it through \
                 the app's own UI instead."
            ),
            _ => "window_close is disabled in live sessions: it could discard unsaved work \
                  on the real desktop. Close the window through the app's own UI instead."
                .to_owned(),
        }
    }

    pub fn render(&self) -> String {
        let mut lines = vec![self.outcome()];
        push_frames(&mut lines, &self.frames);
        push_warnings(&mut lines, &self.warnings);
        lines.join("\n")
    }
}

// ── Input actions ────────────────────────────────────────────────────────

/// How keyboard_type(method='unicode') delivered the text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeRoute {
    pub kind: RouteKind,
    pub chord: Option<String>,
}

impl TypeRoute {
    /// `wtype` or `paste:<chord>`, the value of `KeyboardTypeResult::route`.
    pub fn render(&self) -> String {
        match self.kind {
            RouteKind::Wtype => "wtype".to_owned(),
            RouteKind::Paste => format!("paste:{}", or_none(&self.chord)),
        }
    }
}

/// The fields every input action's result starts with (Python's `ActionResult`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActionBase {
    pub tool: String,
    pub at: Option<Point>,
    pub element: Option<UIElement>,
    #[serde(default)]
    pub frames: Vec<Frame>,
    #[serde(default)]
    pub held: HeldInput,
    #[serde(default)]
    pub warnings: Vec<String>,
}

impl ActionBase {
    /// Summary, element, frames, warnings, then `Still held:` last when anything is held.
    fn render(&self, summary: String) -> String {
        let mut lines = vec![summary];
        if let Some(element) = &self.element {
            lines.push(format!("Element: {}", element.render()));
        }
        push_frames(&mut lines, &self.frames);
        push_warnings(&mut lines, &self.warnings);
        if !self.held.is_empty() {
            lines.push(format!("Still held: {}", self.held.render()));
        }
        lines.join("\n")
    }
}

macro_rules! render_actions {
    ($($name:ident),+ $(,)?) => {
        $(impl $name {
            pub fn render(&self) -> String {
                self.action.render(self.summary())
            }
        })+
    };
}

render_actions!(
    PointerClickResult,
    PointerMoveResult,
    PointerScrollResult,
    PointerDragResult,
    PointerHoldResult,
    KeyboardPressResult,
    KeyboardTypeResult,
    KeyboardHoldResult,
    TouchTapResult,
    TouchSwipeResult,
    TouchPinchResult,
);

/// Result of pointer_click.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PointerClickResult {
    #[serde(flatten)]
    pub action: ActionBase,
    pub button: MouseButtonName,
    pub count: i64,
    pub modifiers: Option<String>,
    #[serde(default)]
    pub hold_ms: i64,
}

impl PointerClickResult {
    fn summary(&self) -> String {
        let mut text = format!("Clicked {} at {}", self.button, point_text(self.action.at));
        if self.count >= 3 {
            text.push_str(" (triple)");
        } else if self.count == 2 {
            text.push_str(" (double)");
        }
        if let Some(modifiers) = non_empty(&self.modifiers) {
            text.push_str(&format!(" with {modifiers}"));
        }
        if self.hold_ms > 0 {
            text.push_str(&format!(" held {}ms", self.hold_ms));
        }
        text
    }
}

/// Result of pointer_move.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PointerMoveResult {
    #[serde(flatten)]
    pub action: ActionBase,
}

impl PointerMoveResult {
    fn summary(&self) -> String {
        format!("Mouse moved to {}", point_text(self.action.at))
    }
}

/// Result of pointer_scroll.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PointerScrollResult {
    #[serde(flatten)]
    pub action: ActionBase,
    pub delta: i64,
    pub axis: ScrollAxis,
    pub unit: ScrollUnit,
    pub steps: i64,
}

impl PointerScrollResult {
    fn summary(&self) -> String {
        let mode = match self.unit {
            ScrollUnit::Detent => "discrete",
            ScrollUnit::SmoothStep => "smooth",
        };
        let at = point_text(self.action.at);
        let mut text = format!("Scrolled {} ({mode}) by {} at {at}", self.axis, self.delta);
        if self.steps > 1 {
            text.push_str(&format!(" in {} steps", self.steps));
        }
        text
    }
}

/// Result of pointer_drag; at is the drop point.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PointerDragResult {
    #[serde(flatten)]
    pub action: ActionBase,
    pub start: Point,
    pub button: MouseButtonName,
    pub modifiers: Option<String>,
    #[serde(default)]
    pub waypoints: i64,
    #[serde(default)]
    pub dwell_ms: i64,
}

impl PointerDragResult {
    fn summary(&self) -> String {
        let (start, at) = (point_text(Some(self.start)), point_text(self.action.at));
        let mut text = format!("Dragged from {start} to {at}");
        if self.button != MouseButtonName::Left {
            text.push_str(&format!(" with the {} button", self.button));
        }
        if let Some(modifiers) = non_empty(&self.modifiers) {
            text.push_str(&format!(" with {modifiers}"));
        }
        if self.waypoints != 0 {
            text.push_str(&format!(" via {} waypoints", self.waypoints));
        }
        if self.dwell_ms > 0 {
            text.push_str(&format!(", dwelling {}ms before the release", self.dwell_ms));
        }
        text
    }
}

/// Result of pointer_hold; changed = whether the held set changed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PointerHoldResult {
    #[serde(flatten)]
    pub action: ActionBase,
    pub phase: PointerHoldPhase,
    pub button: MouseButtonName,
    pub changed: bool,
}

impl PointerHoldResult {
    fn summary(&self) -> String {
        let button = self.button;
        let at = point_text(self.action.at);
        match (self.phase, self.changed) {
            (PointerHoldPhase::Press, true) => format!("Button {button} pressed at {at}"),
            (PointerHoldPhase::Press, false) => {
                format!("Button {button} already held; moved to {at} without a press")
            }
            (PointerHoldPhase::Move, _) => format!("Button {button} moved to {at} while held"),
            (PointerHoldPhase::Release, true) => format!("Button {button} released at {at}"),
            (PointerHoldPhase::Release, false) => {
                format!("Button {button} released at {at} (it was not held by agent-kwin)")
            }
        }
    }
}

/// Result of keyboard_press.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeyboardPressResult {
    #[serde(flatten)]
    pub action: ActionBase,
    pub keys: String,
}

impl KeyboardPressResult {
    fn summary(&self) -> String {
        format!("Pressed: {}", self.keys)
    }
}

/// Result of keyboard_type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeyboardTypeResult {
    #[serde(flatten)]
    pub action: ActionBase,
    pub method: TypeMethod,
    pub route: String,
    pub chars: i64,
    pub echo: String,
}

impl KeyboardTypeResult {
    fn summary(&self) -> String {
        let prefix = match self.method {
            TypeMethod::Unicode => "Typed unicode",
            TypeMethod::Keys => "Typed",
        };
        format!("{prefix}: {}\nRoute: {}; {} characters", self.echo, self.route, self.chars)
    }
}

/// Result of keyboard_hold; changed = whether the held set changed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeyboardHoldResult {
    #[serde(flatten)]
    pub action: ActionBase,
    pub phase: KeyboardHoldPhase,
    pub keys: String,
    pub changed: bool,
}

impl KeyboardHoldResult {
    fn summary(&self) -> String {
        let keys = &self.keys;
        match (self.phase, self.changed) {
            (KeyboardHoldPhase::Press, true) => format!("Key down: {keys}"),
            (KeyboardHoldPhase::Press, false) => {
                format!("Key down: {keys} (already held; no event sent)")
            }
            (KeyboardHoldPhase::Release, true) => format!("Key up: {keys}"),
            (KeyboardHoldPhase::Release, false) => {
                format!("Key up: {keys} (it was not held by agent-kwin)")
            }
        }
    }
}

/// Result of touch_tap.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TouchTapResult {
    #[serde(flatten)]
    pub action: ActionBase,
    #[serde(default)]
    pub hold_ms: i64,
}

impl TouchTapResult {
    fn summary(&self) -> String {
        let mut text = format!("Touch tap at {}", point_text(self.action.at));
        if self.hold_ms > 0 {
            text.push_str(&format!(" held {}ms", self.hold_ms));
        }
        text
    }
}

/// Result of touch_swipe; at is the end point.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TouchSwipeResult {
    #[serde(flatten)]
    pub action: ActionBase,
    pub start: Point,
    pub fingers: i64,
    pub duration_ms: i64,
}

impl TouchSwipeResult {
    fn summary(&self) -> String {
        let (start, at) = (point_text(Some(self.start)), point_text(self.action.at));
        let path = format!("from {start} to {at} in {}ms", self.duration_ms);
        if self.fingers == 1 {
            format!("Touch swipe {path}")
        } else {
            format!("{}-finger swipe {path}", self.fingers)
        }
    }
}

/// Result of touch_pinch; at is the centre.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TouchPinchResult {
    #[serde(flatten)]
    pub action: ActionBase,
    pub start_distance: i64,
    pub end_distance: i64,
    pub duration_ms: i64,
}

impl TouchPinchResult {
    fn summary(&self) -> String {
        let Self { action, start_distance, end_distance, duration_ms } = self;
        let direction = if end_distance < start_distance { "in" } else { "out" };
        let at = point_text(action.at);
        format!("Pinch {direction} at {at}: {start_distance}→{end_distance}px in {duration_ms}ms")
    }
}

/// Result of element_act.
///
/// The shared fields are `base` here, because `action` is the name of the AT-SPI action.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElementActResult {
    #[serde(flatten)]
    pub base: ActionBase,
    pub action: String,
    pub dispatch: Dispatch,
    pub dispatch_error: Option<String>,
}

impl ElementActResult {
    fn summary(&self) -> String {
        let (role, name, app) = match &self.base.element {
            Some(element) => (element.role.as_str(), element.name.as_str(), element.app.as_str()),
            None => ("", "", ""),
        };
        let (role, name, app) = (bare_field(role), quoted_field(name), bare_field(app));
        match self.dispatch {
            Dispatch::SentUnconfirmed => format!(
                "Sent AT-SPI action {} to [{role}] {name} in {app}, \
                 but the application did not confirm ({}); \
                 the action may have run — check the UI before retrying.",
                repr_str(&self.action),
                prose_field(or_none(&self.dispatch_error))
            ),
            Dispatch::Confirmed => {
                format!(
                    "Invoked AT-SPI action: {} on [{role}] {name} in {app}",
                    bare_field(&self.action)
                )
            }
        }
    }

    pub fn render(&self) -> String {
        self.base.render(self.summary())
    }
}

// ── Sessions and apps ────────────────────────────────────────────────────

/// Workspace size, logical px.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenSize {
    pub width: i64,
    pub height: i64,
}

fn accessibility_line(state: AccessibilityState) -> &'static str {
    match state {
        AccessibilityState::On => "Accessibility: on (org.a11y.Status.IsEnabled)",
        AccessibilityState::SwitchedOn => {
            "Accessibility: switched on for this connection \
             (org.a11y.Status.IsEnabled); session_stop switches it back off. \
             Firefox follows it at once; an app that reads it only at startup \
             must be restarted."
        }
        AccessibilityState::Off => {
            "Accessibility: off (org.a11y.Status.IsEnabled is false), so apps that check it, \
             such as Firefox, expose no accessibility tree. Reconnect with \
             enable_accessibility=true to switch it on until session_stop."
        }
        AccessibilityState::Unavailable => "Accessibility: org.a11y.Status unavailable",
    }
}

/// The running session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub kind: SessionKind,
    pub wayland_socket: String,
    pub dbus_address: String,
    pub screen: Option<ScreenSize>,
    pub home_dir: Option<String>,
    #[serde(default)]
    pub retention: Retention,
    pub artifacts_dir: String,
    pub input_backend: Option<InputBackendKind>,
    pub clipboard: bool,
    pub accessibility: AccessibilityState,
    #[serde(default)]
    pub warnings: Vec<String>,
}

impl SessionInfo {
    fn push_details(&self, lines: &mut Vec<String>) {
        if let Some(home_dir) = &self.home_dir {
            lines.push(format!("Isolated home: {home_dir}"));
        }
        lines.push(match self.screen {
            Some(ScreenSize { width, height }) => format!("Screen: {width}x{height}"),
            None => "Screen: unknown".to_owned(),
        });
        lines.push(format!("Artifacts: {}", self.artifacts_dir));
        let Retention { artifacts, home } = self.retention;
        lines.push(format!("Retention: artifacts={artifacts}, home={home}"));
        let clipboard = if self.clipboard { "enabled" } else { "disabled" };
        lines.push(format!("Clipboard: {clipboard}"));
        let backend = match self.input_backend {
            Some(InputBackendKind::Eis) => "KWin EIS",
            None => "none",
        };
        lines.push(format!("Input backend: {backend}"));
        lines.push(accessibility_line(self.accessibility).to_owned());
        push_warnings(lines, &self.warnings);
    }

    /// The session_start / session_connect text.
    pub fn render(&self) -> String {
        let mut lines = match self.kind {
            SessionKind::Live => vec![format!(
                "Connected to live KWin session. D-Bus: {}, Wayland: {}",
                self.dbus_address, self.wayland_socket
            )],
            SessionKind::Virtual => vec![
                format!("Session started. Wayland socket: {}", self.wayland_socket),
                format!("D-Bus: {}", self.dbus_address),
            ],
        };
        self.push_details(&mut lines);
        lines.join("\n")
    }

    /// The lines of the session part of the session_info text.
    fn status_lines(&self) -> Vec<String> {
        let mut lines = vec![
            format!("Session: {}. Wayland socket: {}", self.kind, self.wayland_socket),
            format!("D-Bus: {}", self.dbus_address),
        ];
        self.push_details(&mut lines);
        lines
    }
}

/// One app launched through agent-kwin in the current session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppEntry {
    pub pid: i64,
    pub command: String,
    pub running: bool,
    pub exit_code: Option<i64>,
    pub log_path: String,
}

impl AppEntry {
    pub fn render(&self) -> String {
        let state = match (self.running, self.exit_code) {
            (true, _) => "running".to_owned(),
            (false, None) => "exited".to_owned(),
            (false, Some(code)) => format!("exited {code}"),
        };
        format!("- PID {}: {} ({state}); log: {}", self.pid, self.command, self.log_path)
    }
}

/// Result of session_info.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfoResult {
    pub session: Option<SessionInfo>,
    #[serde(default)]
    pub apps: Vec<AppEntry>,
    #[serde(default)]
    pub held: HeldInput,
    #[serde(default)]
    pub warnings: Vec<String>,
}

impl SessionInfoResult {
    pub fn render(&self) -> String {
        let mut lines = match &self.session {
            None => vec!["No session running.".to_owned()],
            Some(session) => {
                let mut lines = session.status_lines();
                if self.apps.is_empty() {
                    lines.push("Apps: none".to_owned());
                } else {
                    lines.push(format!("Apps ({}):", self.apps.len()));
                    lines.extend(self.apps.iter().map(AppEntry::render));
                }
                lines
            }
        };
        push_warnings(&mut lines, &self.warnings);
        if !self.held.is_empty() {
            lines.push(format!("Still held: {}", self.held.render()));
        }
        lines.join("\n")
    }
}

/// Directories that survive the session end.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptPaths {
    pub artifacts_dir: Option<String>,
    pub home_dir: Option<String>,
}

/// Result of session_stop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStopResult {
    pub stopped: bool,
    pub kind: Option<SessionKind>,
    #[serde(default)]
    pub kept: KeptPaths,
    #[serde(default)]
    pub released: HeldInput,
    #[serde(default)]
    pub warnings: Vec<String>,
}

impl SessionStopResult {
    pub fn render(&self) -> String {
        let outcome = match (self.stopped, self.kind) {
            (false, _) => "No session running.",
            (true, Some(SessionKind::Live)) => "Disconnected from live session.",
            (true, _) => "Session stopped.",
        };
        let mut lines = vec![outcome.to_owned()];
        if let Some(artifacts_dir) = &self.kept.artifacts_dir {
            lines.push(format!("Artifacts kept: {artifacts_dir}"));
        }
        if let Some(home_dir) = &self.kept.home_dir {
            lines.push(format!("Isolated home kept: {home_dir}"));
        }
        if !self.released.is_empty() {
            lines.push(format!("Released held input: {}", self.released.render()));
        }
        push_warnings(&mut lines, &self.warnings);
        lines.join("\n")
    }
}

/// Result of app_launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppLaunchResult {
    pub pid: i64,
    pub command: String,
    pub log_path: String,
    pub log_uri: String,
}

impl AppLaunchResult {
    pub fn render(&self) -> String {
        format!(
            "App launched: {} (PID={})\nApp log: {}\nLog resource: {}",
            self.command, self.pid, self.log_path, self.log_uri
        )
    }
}

/// Result of app_log: the tail of an app's captured stdout/stderr.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppLogResult {
    pub pid: i64,
    pub log_path: String,
    pub lines: Vec<String>,
    pub truncated: bool,
    /// Bytes left out before `lines` because the whole log is too large; only the text says it.
    #[serde(skip)]
    pub omitted_bytes: u64,
}

impl AppLogResult {
    pub fn render(&self) -> String {
        let mut text = format!("App log of PID {}: {}", self.pid, self.log_path);
        if self.truncated {
            text.push_str(&format!(" (last {} lines", self.lines.len()));
            if self.omitted_bytes > 0 {
                text.push_str(&format!("; the first {} bytes are left out", self.omitted_bytes));
            }
            text.push(')');
        }
        text.push('\n');
        if self.lines.is_empty() {
            text.push_str("(no log output yet)");
        } else {
            text.push_str(&self.lines.join("\n"));
        }
        text
    }
}

// ── Clipboard and escape hatches ─────────────────────────────────────────

/// Result of clipboard_read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardText {
    pub text: String,
}

impl ClipboardText {
    pub fn render(&self) -> String {
        self.text.clone()
    }
}

/// Result of clipboard_write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardWriteResult {
    pub length: i64,
    pub echo: String,
}

impl ClipboardWriteResult {
    pub fn render(&self) -> String {
        format!("Clipboard set: {}", self.echo)
    }
}

/// A decoded D-Bus reply. In JSON, which has no such numbers, an infinite or NaN `Double` is
/// null; the text shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DbusValue {
    Void,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Double(f64),
    Text(String),
    List(Vec<DbusValue>),
    Dict(IndexMap<String, DbusValue>),
}

impl DbusValue {
    /// `json.dumps(value)`: ", " and ": " separators, ASCII only.
    fn write_json(&self, out: &mut String) {
        match self {
            Self::Void => out.push_str("null"),
            Self::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
            Self::Int(number) => out.push_str(&number.to_string()),
            Self::Uint(number) => out.push_str(&number.to_string()),
            Self::Double(number) if number.is_nan() => out.push_str("NaN"),
            Self::Double(f64::INFINITY) => out.push_str("Infinity"),
            Self::Double(f64::NEG_INFINITY) => out.push_str("-Infinity"),
            Self::Double(number) => out.push_str(&repr_float(*number)),
            Self::Text(text) => write_json_string(out, text),
            Self::List(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    item.write_json(out);
                }
                out.push(']');
            }
            Self::Dict(entries) => {
                out.push('{');
                for (index, (key, item)) in entries.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    write_json_string(out, key);
                    out.push_str(": ");
                    item.write_json(out);
                }
                out.push('}');
            }
        }
    }
}

/// Result of dbus_call; signature is the reply's D-Bus signature ('' when void).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DbusReply {
    pub reply: DbusValue,
    pub signature: String,
}

impl DbusReply {
    /// A single primitive bare, containers and multi-value replies as JSON.
    ///
    /// The signature comes first: after a string reply, the service could have written that line.
    pub fn render(&self) -> String {
        let body = match &self.reply {
            DbusValue::Void => "(no reply)".to_owned(),
            DbusValue::Double(number) => repr_float(*number),
            DbusValue::Text(text) => text.clone(),
            other => {
                let mut out = String::new();
                other.write_json(&mut out);
                out
            }
        };
        if self.signature.is_empty() {
            body
        } else {
            format!("(reply signature '{}')\n{body}", self.signature)
        }
    }
}

/// One global the compositor advertises.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaylandGlobal {
    pub interface: String,
    pub version: i64,
    pub name: i64,
}

/// Result of wayland_list: raw wayland-info lines and the parsed globals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaylandGlobals {
    #[serde(default)]
    pub filter: String,
    pub lines: Vec<String>,
    #[serde(default)]
    pub globals: Vec<WaylandGlobal>,
}

impl WaylandGlobals {
    pub fn render(&self) -> String {
        if !self.filter.is_empty() && self.lines.is_empty() {
            return format!("No protocols matching '{}' found.", self.filter);
        }
        self.lines.join("\n")
    }
}

// ── Any tool's result ────────────────────────────────────────────────────

macro_rules! tool_results {
    ($($name:ident),+ $(,)?) => {
        /// What a tool call returned.
        #[derive(Debug, Clone, PartialEq)]
        pub enum ToolResult {
            $($name($name)),+
        }

        impl ToolResult {
            /// The human-readable text.
            pub fn render(&self) -> String {
                match self {
                    $(Self::$name(result) => result.render()),+
                }
            }

            /// The `structuredContent` object.
            pub fn structured(&self) -> Value {
                match self {
                    $(Self::$name(result) => serde_json::to_value(result)),+
                }
                .expect("results have string keys only, so they always convert to JSON")
            }
        }
    };
}

tool_results!(
    SessionInfo,
    SessionStopResult,
    SessionInfoResult,
    AppLaunchResult,
    AppLogResult,
    Frame,
    ElementList,
    ElementActResult,
    WindowList,
    DesktopList,
    WindowFocusResult,
    WindowPlaceResult,
    WindowCloseResult,
    PointerClickResult,
    PointerMoveResult,
    PointerScrollResult,
    PointerDragResult,
    PointerHoldResult,
    KeyboardPressResult,
    KeyboardTypeResult,
    KeyboardHoldResult,
    TouchTapResult,
    TouchSwipeResult,
    TouchPinchResult,
    ClipboardText,
    ClipboardWriteResult,
    DbusReply,
    WaylandGlobals,
);

impl ToolResult {
    /// The screenshots the call took.
    pub fn frames(&self) -> &[Frame] {
        match self {
            Self::Frame(frame) => std::slice::from_ref(frame),
            Self::WindowFocusResult(result) => &result.frames,
            Self::WindowPlaceResult(result) => &result.frames,
            Self::WindowCloseResult(result) => &result.frames,
            Self::ElementActResult(result) => &result.base.frames,
            Self::PointerClickResult(result) => &result.action.frames,
            Self::PointerMoveResult(result) => &result.action.frames,
            Self::PointerScrollResult(result) => &result.action.frames,
            Self::PointerDragResult(result) => &result.action.frames,
            Self::PointerHoldResult(result) => &result.action.frames,
            Self::KeyboardPressResult(result) => &result.action.frames,
            Self::KeyboardTypeResult(result) => &result.action.frames,
            Self::KeyboardHoldResult(result) => &result.action.frames,
            Self::TouchTapResult(result) => &result.action.frames,
            Self::TouchSwipeResult(result) => &result.action.frames,
            Self::TouchPinchResult(result) => &result.action.frames,
            Self::SessionInfo(_)
            | Self::SessionStopResult(_)
            | Self::SessionInfoResult(_)
            | Self::AppLaunchResult(_)
            | Self::AppLogResult(_)
            | Self::ElementList(_)
            | Self::WindowList(_)
            | Self::DesktopList(_)
            | Self::ClipboardText(_)
            | Self::ClipboardWriteResult(_)
            | Self::DbusReply(_)
            | Self::WaylandGlobals(_) => &[],
        }
    }
}

#[cfg(test)]
mod tests {
    use serde::de::DeserializeOwned;
    use serde_json::{from_value, json};

    use super::*;
    use crate::schema::parse_call;

    /// `structured` is the published content of a result and `text` its rendering.
    #[track_caller]
    fn golden<T: DeserializeOwned>(wrap: fn(T) -> ToolResult, structured: &str, text: &str) {
        let expected: Value = serde_json::from_str(structured).unwrap();
        let result = wrap(from_value(expected.clone()).unwrap());
        // Compared as text because `Value` equality ignores the key order.
        assert_eq!(result.structured().to_string(), expected.to_string());
        assert_eq!(result.render(), text);
    }

    #[test]
    fn input_objects_reject_mixed_and_unknown_keys() {
        assert_eq!(
            from_value::<Target>(json!({"ref": "e1.5", "dy": -4})).unwrap(),
            Target::Element(ElementPoint { r#ref: "e1.5".to_owned(), dx: 0, dy: -4 })
        );
        assert!(from_value::<Target>(json!({"x": 1, "y": 2, "ref": "e1.5"})).is_err());
        assert!(from_value::<Target>(json!({"x": true, "y": 2})).is_err());
        assert!(from_value::<ElementAddress>(json!({"ref": "e1.5", "strict": {}})).is_err());
        assert!(from_value::<Locator>(json!({"name": "OK"})).is_err());
        assert_eq!(from_value::<Wait>(json!({})).unwrap(), Wait::default());
    }

    #[test]
    fn locator_match_modes_need_a_meaningful_query() {
        for (locator, error) in [
            (json!({}), None),
            (json!({"query": ""}), None),
            (json!({"match": "exact", "query": "..."}), None),
            (json!({"match": "spoken", "query": "Save"}), None),
            (json!({"match": "exact"}), Some("match requires query")),
            (json!({"match": "spoken", "query": null}), Some("match requires query")),
            (
                json!({"match": "exact", "query": ""}),
                Some("exact matching requires a non-blank query"),
            ),
            (
                json!({"match": "spoken", "query": " \t\n"}),
                Some("spoken matching requires a query containing words"),
            ),
            (
                json!({"match": "spoken", "query": "?! \u{2026}"}),
                Some("spoken matching requires a query containing words"),
            ),
            (
                json!({"match": "exact", "query": " \u{1f}"}),
                Some("exact matching requires a non-blank query"),
            ),
            (
                json!({"match": "spoken", "query": "..."}),
                Some("spoken matching requires a query containing words"),
            ),
        ] {
            let result = from_value::<Locator>(locator.clone()).unwrap().validate();
            assert_eq!(result.err().map(|error| error.to_string()).as_deref(), error, "{locator}");
        }
        assert!(from_value::<Locator>(json!({"match": "unknown", "query": "Seven"})).is_err());
    }

    /// Lax validation would turn true/false into 1/0 and act on that position or delay.
    #[test]
    fn integer_fields_refuse_booleans_and_sizes_are_positive() {
        let point = json!({"x": 1, "y": 2});
        let window = json!({"id": "w"});
        let boolean = "Value error, must be an integer, got";
        for (tool, arguments, expected) in [
            (
                "pointer_move",
                json!({"target": {"x": true, "y": 0}}),
                format!("target.Point.x\n  {boolean} True"),
            ),
            (
                "pointer_move",
                json!({"target": {"ref": "e1.1", "dx": false}}),
                format!("target.ElementPoint.dx\n  {boolean} False"),
            ),
            (
                "screen_capture",
                json!({"region": {"x": 0, "y": 0, "width": true, "height": 1}}),
                format!("region.width\n  {boolean} True"),
            ),
            (
                "pointer_drag",
                json!({"from": point, "to": point,
                       "waypoints": [{"x": 0, "y": 0, "dwell_ms": true}]}),
                format!("waypoints.0.dwell_ms\n  {boolean} True"),
            ),
            (
                "pointer_move",
                json!({"target": point, "capture": {"delays_ms": [0, true]}}),
                format!("capture.delays_ms.1\n  {boolean} True"),
            ),
            (
                "pointer_move",
                json!({"target": point, "capture": {"delays_ms": [0], "max_edge": true}}),
                format!("capture.max_edge\n  {boolean} True"),
            ),
            (
                "element_query",
                json!({"wait": {"timeout_ms": false}}),
                format!("wait.timeout_ms\n  {boolean} False"),
            ),
            (
                "window_place",
                json!({"window": window, "frame": {"width": 0}}),
                "frame.width\n  Input should be greater than 0".to_owned(),
            ),
            (
                "window_place",
                json!({"window": window, "frame": {"height": -5}}),
                "frame.height\n  Input should be greater than 0".to_owned(),
            ),
        ] {
            let error = parse_call(tool, arguments.as_object().unwrap()).unwrap_err().to_string();
            assert!(error.contains(&expected), "{error}");
        }
    }

    #[test]
    fn element_headers_name_the_set_locator_fields() {
        let element = json!({
            "ref": "e2.1", "role": "push button", "name": "7", "description": "", "states": [],
            "depth": 1, "app": "kcalc", "window_id": null, "child_count": 0, "rect": null,
            "unavailable": "unmapped", "actions": [], "text": "", "value": null, "value_max": null
        });
        for (locator, fields) in [
            (json!({"query": "7"}), "query='7'"),
            (json!({"states": ["focused"]}), "states=['focused']"),
            (json!({"query": "x", "states": []}), "query='x'"),
            (json!({"query": "it's", "states": ["a", "b"]}), "query='it's', states=['a', 'b']"),
            (json!({"app": "kcalc", "role": "push button"}), "role='push button', app='kcalc'"),
            (
                json!({"app": "kcalc", "query": "7", "role": "push button"}),
                "query='7', role='push button', app='kcalc'",
            ),
        ] {
            let list = |elements: Value| -> String {
                let locator: Locator = from_value(locator.clone()).unwrap();
                from_value::<ElementList>(json!({"locator": locator, "elements": elements}))
                    .map(ToolResult::ElementList)
                    .unwrap()
                    .render()
            };
            assert_eq!(list(json!([])), format!("No elements found matching {fields}"));
            assert_eq!(
                list(json!([element, element])),
                format!(
                    "Found 2 elements matching {fields}:\n\n\
                     {line} [ref=e2.1, app='kcalc']\n{line} [ref=e2.1]",
                    line = "  - [push button] \"7\" @ unavailable (unmapped)"
                )
            );
        }
        // Empty values select everything, so they keep the tree header.
        let locator = json!({"query": "", "states": []});
        let tree = from_value::<ElementList>(json!({"locator": locator, "elements": [element]}))
            .unwrap()
            .render();
        assert!(tree.starts_with("# Accessibility Tree (1 elements)\n\n"), "{tree}");
    }

    #[test]
    fn a_selector_of_empty_strings_is_empty() {
        for (selector, empty) in [
            (json!({}), true),
            (json!({"id": "", "app_id": "", "caption": ""}), true),
            (json!({"active": false}), false),
            (json!({"kind": ["normal"]}), false),
            (json!({"caption": "x"}), false),
        ] {
            let parsed: WindowSelector = from_value(selector.clone()).unwrap();
            assert_eq!(parsed.is_empty(), empty, "{selector}");
        }
    }

    #[test]
    fn a_partial_rect_needs_a_field() {
        assert!(PartialRect::default().validate().is_err());
        assert!(PartialRect { x: Some(0), ..PartialRect::default() }.validate().is_ok());
    }

    #[test]
    fn type_route_values() {
        let paste = TypeRoute { kind: RouteKind::Paste, chord: Some("ctrl+shift+v".to_owned()) };
        assert_eq!(paste.render(), "paste:ctrl+shift+v");
        assert_eq!(TypeRoute { kind: RouteKind::Wtype, chord: None }.render(), "wtype");
    }

    #[test]
    fn sessions_render_and_serialize_like_pydantic() {
        golden(
            ToolResult::SessionInfo,
            r#"{"kind": "virtual", "wayland_socket": "wayland-agent-kwin-1", "dbus_address": "unix:path=/tmp/dbus-1",
"screen": {"width": 1920, "height": 1080}, "home_dir": null, "retention": {"artifacts": false,
"home": false}, "artifacts_dir": "/tmp/agent-kwin-screenshots-1", "input_backend": "eis",
"clipboard": false, "accessibility": "on", "warnings": []}"#,
            "Session started. Wayland socket: wayland-agent-kwin-1
D-Bus: unix:path=/tmp/dbus-1
Screen: 1920x1080
Artifacts: /tmp/agent-kwin-screenshots-1
Retention: artifacts=false, home=false
Clipboard: disabled
Input backend: KWin EIS
Accessibility: on (org.a11y.Status.IsEnabled)",
        );
        golden(
            ToolResult::SessionInfo,
            r#"{"kind": "virtual", "wayland_socket": "wayland-agent-kwin-1", "dbus_address": "unix:path=/tmp/dbus-1",
"screen": {"width": 1280, "height": 800}, "home_dir": "/tmp/agent-kwin-home-1",
"retention": {"artifacts": true, "home": true}, "artifacts_dir": "/tmp/agent-kwin-screenshots-1",
"input_backend": null, "clipboard": true, "accessibility": "on",
"warnings": ["AT-SPI bus activation failed", "No input backend available (EIS refused)"]}"#,
            "Session started. Wayland socket: wayland-agent-kwin-1
D-Bus: unix:path=/tmp/dbus-1
Isolated home: /tmp/agent-kwin-home-1
Screen: 1280x800
Artifacts: /tmp/agent-kwin-screenshots-1
Retention: artifacts=true, home=true
Clipboard: enabled
Input backend: none
Accessibility: on (org.a11y.Status.IsEnabled)
Warning: AT-SPI bus activation failed
Warning: No input backend available (EIS refused)",
        );
        golden(
            ToolResult::SessionInfo,
            r#"{"kind": "live", "wayland_socket": "wayland-0", "dbus_address": "unix:path=/run/user/1000/bus",
"screen": {"width": 2560, "height": 1440}, "home_dir": null, "retention": {"artifacts": false,
"home": false}, "artifacts_dir": "/tmp/agent-kwin-screenshots-1", "input_backend": "eis",
"clipboard": true, "accessibility": "on", "warnings": []}"#,
            "Connected to live KWin session. D-Bus: unix:path=/run/user/1000/bus, Wayland: wayland-0
Screen: 2560x1440
Artifacts: /tmp/agent-kwin-screenshots-1
Retention: artifacts=false, home=false
Clipboard: enabled
Input backend: KWin EIS
Accessibility: on (org.a11y.Status.IsEnabled)",
        );
        golden(
            ToolResult::SessionInfo,
            r#"{"kind": "live", "wayland_socket": "wayland-0", "dbus_address": "unix:path=/run/user/1000/bus",
"screen": {"width": 2560, "height": 1440}, "home_dir": null, "retention": {"artifacts": false,
"home": false}, "artifacts_dir": "/tmp/agent-kwin-screenshots-1", "input_backend": "eis",
"clipboard": true, "accessibility": "switched_on",
"warnings": ["switched on for this connection; an app that reads it only at startup must be restarted"]}"#,
            "Connected to live KWin session. D-Bus: unix:path=/run/user/1000/bus, Wayland: wayland-0
Screen: 2560x1440
Artifacts: /tmp/agent-kwin-screenshots-1
Retention: artifacts=false, home=false
Clipboard: enabled
Input backend: KWin EIS
Accessibility: switched on for this connection (org.a11y.Status.IsEnabled); session_stop switches it back off. Firefox follows it at once; an app that reads it only at startup must be restarted.
Warning: switched on for this connection; an app that reads it only at startup must be restarted",
        );
        golden(
            ToolResult::SessionInfo,
            r#"{"kind": "live", "wayland_socket": "wayland-0", "dbus_address": "unix:path=/run/user/1000/bus",
"screen": {"width": 2560, "height": 1440}, "home_dir": null, "retention": {"artifacts": false,
"home": false}, "artifacts_dir": "/tmp/agent-kwin-screenshots-1", "input_backend": "eis",
"clipboard": true, "accessibility": "off",
"warnings": ["Reconnect with enable_accessibility=true"]}"#,
            "Connected to live KWin session. D-Bus: unix:path=/run/user/1000/bus, Wayland: wayland-0
Screen: 2560x1440
Artifacts: /tmp/agent-kwin-screenshots-1
Retention: artifacts=false, home=false
Clipboard: enabled
Input backend: KWin EIS
Accessibility: off (org.a11y.Status.IsEnabled is false), so apps that check it, such as Firefox, expose no accessibility tree. Reconnect with enable_accessibility=true to switch it on until session_stop.
Warning: Reconnect with enable_accessibility=true",
        );
        golden(
            ToolResult::SessionInfo,
            r#"{"kind": "live", "wayland_socket": "wayland-0", "dbus_address": "unix:path=/run/user/1000/bus",
"screen": {"width": 2560, "height": 1440}, "home_dir": null, "retention": {"artifacts": false,
"home": false}, "artifacts_dir": "/tmp/agent-kwin-screenshots-1", "input_backend": "eis",
"clipboard": true, "accessibility": "unavailable",
"warnings": ["org.a11y.Status unavailable (bus gone)"]}"#,
            "Connected to live KWin session. D-Bus: unix:path=/run/user/1000/bus, Wayland: wayland-0
Screen: 2560x1440
Artifacts: /tmp/agent-kwin-screenshots-1
Retention: artifacts=false, home=false
Clipboard: enabled
Input backend: KWin EIS
Accessibility: org.a11y.Status unavailable
Warning: org.a11y.Status unavailable (bus gone)",
        );
        golden(
            ToolResult::SessionStopResult,
            r#"{"stopped": false, "kind": null, "kept": {"artifacts_dir": null, "home_dir": null},
"released": {"buttons": [], "keys": []}, "warnings": []}"#,
            "No session running.",
        );
        golden(
            ToolResult::SessionStopResult,
            r#"{"stopped": true, "kind": "virtual", "kept": {"artifacts_dir": "/tmp/agent-kwin-screenshots-1",
"home_dir": "/tmp/agent-kwin-home-1"}, "released": {"buttons": ["left"], "keys": ["shift"]},
"warnings": []}"#,
            "Session stopped.
Artifacts kept: /tmp/agent-kwin-screenshots-1
Isolated home kept: /tmp/agent-kwin-home-1
Released held input: left, shift",
        );
        golden(
            ToolResult::SessionStopResult,
            r#"{"stopped": true, "kind": "live", "kept": {"artifacts_dir": null, "home_dir": null},
"released": {"buttons": [], "keys": []},
"warnings": ["EIS disconnected: held input is no longer tracked; KWin may keep it pressed"]}"#,
            "Disconnected from live session.
Warning: EIS disconnected: held input is no longer tracked; KWin may keep it pressed",
        );
        golden(
            ToolResult::SessionInfoResult,
            r#"{"session": null, "apps": [], "held": {"buttons": [], "keys": []}, "warnings": []}"#,
            "No session running.",
        );
        golden(
            ToolResult::SessionInfoResult,
            r#"{"session": {"kind": "virtual", "wayland_socket": "wayland-agent-kwin-1",
"dbus_address": "unix:path=/tmp/dbus-1", "screen": {"width": 1920, "height": 1080},
"home_dir": null, "retention": {"artifacts": false, "home": false},
"artifacts_dir": "/tmp/agent-kwin-screenshots-1", "input_backend": "eis", "clipboard": false,
"accessibility": "on", "warnings": []}, "apps": [{"pid": 4242, "command": "kate --new",
"running": true, "exit_code": null, "log_path": "/tmp/agent-kwin-screenshots-1/app_kate_1.log"},
{"pid": 4243, "command": "kcalc", "running": false, "exit_code": 0,
"log_path": "/tmp/agent-kwin-screenshots-1/app_kcalc_2.log"}], "held": {"buttons": ["left"],
"keys": []},
"warnings": ["KWin replaced the EIS keyboard device: held shift stays pressed until released, but new keys no longer see it as a modifier"]}"#,
            "Session: virtual. Wayland socket: wayland-agent-kwin-1
D-Bus: unix:path=/tmp/dbus-1
Screen: 1920x1080
Artifacts: /tmp/agent-kwin-screenshots-1
Retention: artifacts=false, home=false
Clipboard: disabled
Input backend: KWin EIS
Accessibility: on (org.a11y.Status.IsEnabled)
Apps (2):
- PID 4242: kate --new (running); log: /tmp/agent-kwin-screenshots-1/app_kate_1.log
- PID 4243: kcalc (exited 0); log: /tmp/agent-kwin-screenshots-1/app_kcalc_2.log
Warning: KWin replaced the EIS keyboard device: held shift stays pressed until released, but new keys no longer see it as a modifier
Still held: left",
        );
        golden(
            ToolResult::AppLaunchResult,
            r#"{"pid": 4242, "command": "kate --new", "log_path": "/tmp/agent-kwin-screenshots-1/app_kate_1.log",
"log_uri": "kwin://apps/4242/log"}"#,
            "App launched: kate --new (PID=4242)
App log: /tmp/agent-kwin-screenshots-1/app_kate_1.log
Log resource: kwin://apps/4242/log",
        );
        golden(
            ToolResult::AppLogResult,
            r#"{"pid": 4242, "log_path": "/tmp/a/app_kate_1.log", "lines": [], "truncated": false}"#,
            "App log of PID 4242: /tmp/a/app_kate_1.log
(no log output yet)",
        );
        golden(
            ToolResult::AppLogResult,
            r#"{"pid": 4242, "log_path": "/tmp/a/app_kate_1.log", "lines": ["b", "c"], "truncated": true}"#,
            "App log of PID 4242: /tmp/a/app_kate_1.log (last 2 lines)
b
c",
        );
    }

    #[test]
    fn elements_render_and_serialize_like_pydantic() {
        golden(
            ToolResult::ElementList,
            r#"{"locator": {"app": null, "query": null, "match": "substring", "role": null, "states": null},
"elements": [{"ref": "e1.1", "role": "application", "name": "kcalc", "description": "",
"states": [], "depth": 0, "app": "kcalc", "window_id": null, "child_count": 1, "rect": null,
"unavailable": "not-a-window", "actions": [], "text": "", "value": null, "value_max": null},
{"ref": "e1.2", "role": "frame", "name": "KCalc — \"x\"", "description": "",
"states": ["active", "enabled"], "depth": 1, "app": "kcalc", "window_id": "{w1}",
"child_count": 0, "rect": {"x": 100, "y": 50, "width": 400, "height": 500}, "unavailable": null,
"actions": [], "text": "", "value": null, "value_max": null}, {"ref": "e1.3",
"role": "push button", "name": "quote \"q\" \\ é", "description": "", "states": [], "depth": 2,
"app": "kcalc", "window_id": null, "child_count": 0, "rect": null, "unavailable": "ambiguous",
"actions": [], "text": "", "value": null, "value_max": null}, {"ref": "e1.4",
"role": "scroll bar", "name": "7", "description": "", "states": ["enabled", "visible"],
"depth": 2, "app": "kcalc", "window_id": "{w1}", "child_count": 0, "rect": {"x": -5, "y": 0,
"width": 30, "height": 40}, "unavailable": null, "actions": [], "text": "", "value": 12.5,
"value_max": 100.0}, {"ref": "e1.5", "role": "text", "name": "7", "description": "",
"states": ["enabled", "visible"], "depth": 3, "app": "kcalc", "window_id": "{w1}",
"child_count": 0, "rect": null, "unavailable": "no-extents", "actions": ["SetFocus"],
"text": "line1\nline2 'x' aaaaa…", "value": null, "value_max": null}, {"ref": "e1.6",
"role": "push button", "name": "7", "description": "", "states": ["enabled", "visible"],
"depth": 3, "app": "kcalc", "window_id": "{w1}", "child_count": 0, "rect": {"x": 10, "y": 20,
"width": 30, "height": 40}, "unavailable": null, "actions": ["Press"], "text": "", "value": 3.0,
"value_max": null}, {"ref": "e1.7", "role": "push button", "name": "7", "description": "",
"states": ["enabled", "visible"], "depth": 4, "app": "kcalc", "window_id": null,
"child_count": 0, "rect": null, "unavailable": "windows-changed", "actions": ["Press",
"SetFocus"], "text": "", "value": null, "value_max": null}], "wait": null, "warnings": [], "unanswered": [],
"depth_limit": null}"#,
            r#"# Accessibility Tree (7 elements)

- [application] "kcalc" @ unavailable (not-a-window) [ref=e1.1, children=1]
  - [frame] "KCalc — \"x\"" (active, enabled) @ screen (100, 50, 400x500) [ref=e1.2, window={w1}]
    - [push button] "quote \"q\" \\ é" @ unavailable (ambiguous) [ref=e1.3, window=none]
    - [scroll bar] "7" (enabled, visible) @ screen (-5, 0, 30x40) value=12.5/100 [ref=e1.4, window={w1}]
      - [text] "7" (enabled, visible) @ unavailable (no-extents) text="line1\nline2 'x' aaaaa…" [actions: SetFocus] [ref=e1.5]
      - [push button] "7" (enabled, visible) @ screen (10, 20, 30x40) [actions: Press] [ref=e1.6]
        - [push button] "7" (enabled, visible) @ unavailable (windows-changed) [actions: Press, SetFocus] [ref=e1.7, window=none]"#,
        );
        golden(
            ToolResult::ElementList,
            r#"{"locator": {"app": null, "query": "OK", "match": "substring", "role": null, "states": null},
"elements": [], "wait": {"until": "present", "timeout_ms": 200, "satisfied": false,
"elapsed_ms": 230}, "warnings": [], "unanswered": [],
"depth_limit": null}"#,
            "NOT SATISFIED: Timeout after 200 ms (until=present, elapsed 230 ms)
No elements found matching query='OK'",
        );
        // Whatever limits the result precedes the lines that read as an absence.
        golden(
            ToolResult::ElementList,
            r#"{"locator": {"app": "a", "query": null, "match": "substring", "role": "x",
"states": null}, "elements": [], "wait": {"until": "absent", "timeout_ms": 0, "satisfied": true,
"elapsed_ms": 9}, "warnings": ["w"], "unanswered": [{"app": "b\n", "pid": 7,
"name_source": "last_known", "in_scope": false}, {"app": null, "pid": null,
"name_source": "unknown", "in_scope": true}], "depth_limit": {"max_depth": 15,
"unsearched_subtrees": 2}}"#,
            r#"Note: "b\n" (pid 7) did not answer; locator.app excludes it.
INCOMPLETE: an application of unknown name did not answer; its elements may be missing, not gone.
Warning: w
Note: elements below max_depth=15 were not searched (2 subtrees); pass a larger max_depth to include them.
No elements found matching role='x', app='a'
Wait satisfied (until=absent) after 9 ms"#,
        );
        golden(
            ToolResult::ElementList,
            r#"{"locator": {"app": null, "query": "7", "match": "substring", "role": null,
"states": ["focused"]}, "elements": [{"ref": "e1.6", "role": "push button", "name": "7",
"description": "", "states": ["focused"], "depth": 3, "app": "kcalc", "window_id": "{w1}",
"child_count": 0, "rect": {"x": 10, "y": 20, "width": 30, "height": 40}, "unavailable": null,
"actions": ["Press"], "text": "", "value": null, "value_max": null}],
"wait": {"until": "absent", "timeout_ms": 0, "satisfied": false, "elapsed_ms": 40}, "warnings": [], "unanswered": [],
"depth_limit": null}"#,
            r#"NOT SATISFIED: Timeout after 0 ms (until=absent, elapsed 40 ms)
Found 1 elements matching query='7', states=['focused']:

      - [push button] "7" (focused) @ screen (10, 20, 30x40) [actions: Press] [ref=e1.6, app='kcalc', window={w1}]"#,
        );
        golden(
            ToolResult::ElementList,
            r#"{"locator": {"app": null, "query": "7", "match": "substring", "role": null, "states": null},
"elements": [{"ref": "e1.6", "role": "frame", "name": "7", "description": "",
"states": ["enabled", "visible"], "depth": 1, "app": "kcalc", "window_id": "{w1}",
"child_count": 0, "rect": {"x": 10, "y": 20, "width": 30, "height": 40}, "unavailable": null,
"actions": [], "text": "", "value": null, "value_max": null}], "wait": {"until": "present",
"timeout_ms": 5000, "satisfied": true, "elapsed_ms": 120}, "warnings": [], "unanswered": [],
"depth_limit": null}"#,
            r#"Found 1 elements matching query='7':

  - [frame] "7" (enabled, visible) @ screen (10, 20, 30x40) [ref=e1.6, app='kcalc', window={w1}]
Wait satisfied (until=present) after 120 ms"#,
        );
        golden(
            ToolResult::ElementList,
            r#"{"locator": {"app": null, "query": null, "match": "substring", "role": null, "states": null},
"elements": [], "wait": null, "warnings": [], "unanswered": [],
"depth_limit": null}"#,
            "(no accessible applications found)",
        );
        golden(
            ToolResult::ElementList,
            r#"{"locator": {"app": null, "query": "", "match": "substring", "role": null, "states": []},
"elements": [], "wait": null, "warnings": [], "unanswered": [],
"depth_limit": null}"#,
            "(no accessible applications found)",
        );
        golden(
            ToolResult::ElementList,
            r#"{"locator": {"app": "kcalc", "query": "it's", "match": "spoken", "role": "push button",
"states": ["a", "b's"]}, "elements": [], "wait": null, "warnings": [], "unanswered": [],
"depth_limit": null}"#,
            r#"No elements found matching query='it's', match='spoken', role='push button', states=['a', "b's"], app='kcalc'"#,
        );
        golden(
            ToolResult::ElementList,
            r#"{"locator": {"app": null, "query": "x", "match": "substring", "role": null, "states": []},
"elements": [{"ref": "e1.3", "role": "push button", "name": "quote \"q\" \\ é",
"description": "", "states": [], "depth": 2, "app": "kcalc", "window_id": null,
"child_count": 0, "rect": null, "unavailable": "ambiguous", "actions": [], "text": "",
"value": null, "value_max": null}], "wait": null, "warnings": [], "unanswered": [],
"depth_limit": null}"#,
            r#"Found 1 elements matching query='x':

    - [push button] "quote \"q\" \\ é" @ unavailable (ambiguous) [ref=e1.3, app='kcalc']"#,
        );
        golden(
            ToolResult::ElementList,
            r#"{"locator": {"app": null, "query": null, "match": "substring", "role": null, "states": null},
"elements": [{"ref": "e3.1", "role": "application", "name": "kcalc", "description": "",
"states": [], "depth": 0, "app": "kcalc", "window_id": null, "child_count": 2, "rect": null,
"unavailable": "not-a-window", "actions": [], "text": "", "value": null, "value_max": null},
{"ref": "e3.2", "role": "frame", "name": "KCalc", "description": "", "states": ["active",
"focused"], "depth": 1, "app": "kcalc", "window_id": "{a}", "child_count": 0, "rect": {"x": 0,
"y": 0, "width": 400, "height": 500}, "unavailable": null, "actions": [], "text": "",
"value": null, "value_max": null}, {"ref": "e3.3", "role": "application", "name": "",
"description": "", "states": [], "depth": 0, "app": "", "window_id": null, "child_count": 1,
"rect": null, "unavailable": "not-a-window", "actions": [], "text": "", "value": null,
"value_max": null}, {"ref": "e3.4", "role": "frame", "name": "", "description": "",
"states": [], "depth": 1, "app": "", "window_id": null, "child_count": 0, "rect": null,
"unavailable": "no-extents", "actions": [], "text": "", "value": null, "value_max": null},
{"ref": "e3.5", "role": "push button", "name": "", "description": "d", "states": ["enabled",
"visible"], "depth": 2, "app": "kwrite", "window_id": "{w1}", "child_count": 0,
"rect": {"x": 10, "y": 20, "width": 30, "height": 40}, "unavailable": null,
"actions": ["Press"], "text": "", "value": null, "value_max": null}], "wait": null, "warnings": [], "unanswered": [],
"depth_limit": null}"#,
            r#"# Accessibility Tree (5 elements)

- [application] "kcalc" @ unavailable (not-a-window) [ref=e3.1, children=2]
  - [frame] "KCalc" (active, focused) @ screen (0, 0, 400x500) [ref=e3.2, window={a}]
- [application] "(unnamed)" @ unavailable (not-a-window) [ref=e3.3, children=1]
  - [frame] "(untitled)" @ unavailable (no-extents) [ref=e3.4]
    - [push button] "" (enabled, visible) @ screen (10, 20, 30x40) [actions: Press] [ref=e3.5, app='kwrite', window={w1}]"#,
        );
    }

    #[test]
    fn actions_render_and_serialize_like_pydantic() {
        golden(
            ToolResult::PointerClickResult,
            r#"{"tool": "pointer_click", "at": {"x": 10, "y": 20}, "element": null, "frames": [],
"held": {"buttons": [], "keys": []}, "warnings": [], "button": "left", "count": 2,
"modifiers": "ctrl+shift", "hold_ms": 500}"#,
            "Clicked left at (10, 20) (double) with ctrl+shift held 500ms",
        );
        golden(
            ToolResult::PointerClickResult,
            r#"{"tool": "pointer_click", "at": {"x": 1, "y": 2}, "element": null, "frames": [],
"held": {"buttons": ["left"], "keys": ["shift"]}, "warnings": [], "button": "middle",
"count": 3, "modifiers": null, "hold_ms": 0}"#,
            "Clicked middle at (1, 2) (triple)
Still held: left, shift",
        );
        golden(
            ToolResult::PointerMoveResult,
            r#"{"tool": "pointer_move", "at": {"x": 3, "y": 4}, "element": null, "frames": [],
"held": {"buttons": [], "keys": []}, "warnings": []}"#,
            "Mouse moved to (3, 4)",
        );
        golden(
            ToolResult::PointerScrollResult,
            r#"{"tool": "pointer_scroll", "at": {"x": 5, "y": 6}, "element": null, "frames": [],
"held": {"buttons": [], "keys": []}, "warnings": [], "delta": 3, "axis": "vertical",
"unit": "smooth_step", "steps": 3}"#,
            "Scrolled vertical (smooth) by 3 at (5, 6) in 3 steps",
        );
        golden(
            ToolResult::PointerScrollResult,
            r#"{"tool": "pointer_scroll", "at": {"x": 5, "y": 6}, "element": null, "frames": [],
"held": {"buttons": [], "keys": []}, "warnings": [], "delta": -2, "axis": "horizontal",
"unit": "detent", "steps": 1}"#,
            "Scrolled horizontal (discrete) by -2 at (5, 6)",
        );
        golden(
            ToolResult::PointerDragResult,
            r#"{"tool": "pointer_drag", "at": {"x": 30, "y": 40}, "element": null, "frames": [],
"held": {"buttons": [], "keys": []}, "warnings": [], "start": {"x": 1, "y": 2},
"button": "left", "modifiers": "ctrl", "waypoints": 2, "dwell_ms": 0}"#,
            "Dragged from (1, 2) to (30, 40) with ctrl via 2 waypoints",
        );
        golden(
            ToolResult::PointerDragResult,
            r#"{"tool": "pointer_drag", "at": {"x": 30, "y": 40}, "element": null, "frames": [],
"held": {"buttons": [], "keys": []}, "warnings": [], "start": {"x": 1, "y": 2},
"button": "right", "modifiers": null, "waypoints": 0, "dwell_ms": 300}"#,
            "Dragged from (1, 2) to (30, 40) with the right button, dwelling 300ms before the release",
        );
        golden(
            ToolResult::PointerHoldResult,
            r#"{"tool": "pointer_hold", "at": {"x": 5, "y": 5}, "element": null, "frames": [],
"held": {"buttons": ["left"], "keys": []}, "warnings": [], "phase": "press", "button": "left",
"changed": true}"#,
            "Button left pressed at (5, 5)
Still held: left",
        );
        golden(
            ToolResult::PointerHoldResult,
            r#"{"tool": "pointer_hold", "at": {"x": 6, "y": 6}, "element": null, "frames": [],
"held": {"buttons": ["left"], "keys": []}, "warnings": [], "phase": "press", "button": "left",
"changed": false}"#,
            "Button left already held; moved to (6, 6) without a press
Still held: left",
        );
        golden(
            ToolResult::PointerHoldResult,
            r#"{"tool": "pointer_hold", "at": {"x": 7, "y": 7}, "element": null, "frames": [],
"held": {"buttons": ["left"], "keys": []}, "warnings": [], "phase": "move", "button": "left",
"changed": false}"#,
            "Button left moved to (7, 7) while held
Still held: left",
        );
        golden(
            ToolResult::PointerHoldResult,
            r#"{"tool": "pointer_hold", "at": {"x": 8, "y": 8}, "element": null, "frames": [],
"held": {"buttons": [], "keys": []}, "warnings": [], "phase": "release", "button": "middle",
"changed": false}"#,
            "Button middle released at (8, 8) (it was not held by agent-kwin)",
        );
        golden(
            ToolResult::KeyboardPressResult,
            r#"{"tool": "keyboard_press", "at": null, "element": null, "frames": [], "held": {"buttons": [],
"keys": []}, "warnings": [], "keys": "ctrl+shift+t"}"#,
            "Pressed: ctrl+shift+t",
        );
        golden(
            ToolResult::KeyboardTypeResult,
            r#"{"tool": "keyboard_type", "at": null, "element": null, "frames": [], "held": {"buttons": [],
"keys": []}, "warnings": [], "method": "keys", "route": "keys", "chars": 5,
"echo": "'Ab\\tc\\n'"}"#,
            r#"Typed: 'Ab\tc\n'
Route: keys; 5 characters"#,
        );
        golden(
            ToolResult::KeyboardTypeResult,
            r#"{"tool": "keyboard_type", "at": null, "element": null, "frames": [], "held": {"buttons": [],
"keys": []}, "warnings": [], "method": "unicode", "route": "paste:ctrl+shift+v", "chars": 201,
"echo": "<201 characters>"}"#,
            "Typed unicode: <201 characters>
Route: paste:ctrl+shift+v; 201 characters",
        );
        golden(
            ToolResult::KeyboardHoldResult,
            r#"{"tool": "keyboard_hold", "at": null, "element": null, "frames": [], "held": {"buttons": [],
"keys": ["ctrl", "shift"]}, "warnings": [], "phase": "press", "keys": "ctrl+shift",
"changed": true}"#,
            "Key down: ctrl+shift
Still held: ctrl, shift",
        );
        golden(
            ToolResult::KeyboardHoldResult,
            r#"{"tool": "keyboard_hold", "at": null, "element": null, "frames": [], "held": {"buttons": [],
"keys": ["shift"]}, "warnings": [], "phase": "press", "keys": "shift", "changed": false}"#,
            "Key down: shift (already held; no event sent)
Still held: shift",
        );
        golden(
            ToolResult::KeyboardHoldResult,
            r#"{"tool": "keyboard_hold", "at": null, "element": null, "frames": [], "held": {"buttons": [],
"keys": []}, "warnings": [], "phase": "release", "keys": "alt", "changed": false}"#,
            "Key up: alt (it was not held by agent-kwin)",
        );
        golden(
            ToolResult::TouchTapResult,
            r#"{"tool": "touch_tap", "at": {"x": 1, "y": 2}, "element": null, "frames": [],
"held": {"buttons": [], "keys": []}, "warnings": [], "hold_ms": 600}"#,
            "Touch tap at (1, 2) held 600ms",
        );
        golden(
            ToolResult::TouchSwipeResult,
            r#"{"tool": "touch_swipe", "at": {"x": 100, "y": 0}, "element": null, "frames": [],
"held": {"buttons": [], "keys": []}, "warnings": [], "start": {"x": 0, "y": 0}, "fingers": 1,
"duration_ms": 300}"#,
            "Touch swipe from (0, 0) to (100, 0) in 300ms",
        );
        golden(
            ToolResult::TouchSwipeResult,
            r#"{"tool": "touch_swipe", "at": {"x": 100, "y": 0}, "element": null, "frames": [],
"held": {"buttons": [], "keys": []}, "warnings": [], "start": {"x": 0, "y": 0}, "fingers": 3,
"duration_ms": 300}"#,
            "3-finger swipe from (0, 0) to (100, 0) in 300ms",
        );
        golden(
            ToolResult::TouchPinchResult,
            r#"{"tool": "touch_pinch", "at": {"x": 50, "y": 50}, "element": null, "frames": [],
"held": {"buttons": [], "keys": []}, "warnings": [], "start_distance": 200, "end_distance": 100,
"duration_ms": 500}"#,
            "Pinch in at (50, 50): 200→100px in 500ms",
        );
        golden(
            ToolResult::ElementActResult,
            r#"{"tool": "element_act", "at": null, "element": {"ref": "e1.6", "role": "push button",
"name": "7", "description": "", "states": ["enabled", "visible"], "depth": 3, "app": "kcalc",
"window_id": "{w1}", "child_count": 0, "rect": {"x": 10, "y": 20, "width": 30, "height": 40},
"unavailable": null, "actions": ["Press"], "text": "", "value": null, "value_max": null},
"frames": [], "held": {"buttons": [], "keys": []}, "warnings": [], "action": "Press",
"dispatch": "confirmed", "dispatch_error": null}"#,
            r#"Invoked AT-SPI action: Press on [push button] "7" in kcalc
Element: - [push button] "7" (enabled, visible) @ screen (10, 20, 30x40) [actions: Press] [ref=e1.6, app='kcalc', window={w1}]"#,
        );
        golden(
            ToolResult::ElementActResult,
            r#"{"tool": "element_act", "at": null, "element": {"ref": "e1.6", "role": "push button",
"name": "7", "description": "", "states": ["enabled", "visible"], "depth": 3, "app": "kcalc",
"window_id": "{w1}", "child_count": 0, "rect": {"x": 10, "y": 20, "width": 30, "height": 40},
"unavailable": null, "actions": ["Press"], "text": "", "value": null, "value_max": null},
"frames": [], "held": {"buttons": [], "keys": []}, "warnings": [], "action": "Press",
"dispatch": "sent_unconfirmed", "dispatch_error": "Timeout was reached"}"#,
            r#"Sent AT-SPI action 'Press' to [push button] "7" in kcalc, but the application did not confirm (Timeout was reached); the action may have run — check the UI before retrying.
Element: - [push button] "7" (enabled, visible) @ screen (10, 20, 30x40) [actions: Press] [ref=e1.6, app='kcalc', window={w1}]"#,
        );
        golden(
            ToolResult::PointerClickResult,
            r#"{"tool": "pointer_click", "at": {"x": 10, "y": 20}, "element": null, "frames": [{"delay_ms": 0,
"path": "/tmp/s/frame_0.png", "uri": "kwin://screenshots/frame_0.png", "width": 1280,
"height": 800, "size_kb": 12.3, "mapping": {"scale": 1.0, "origin": {"x": 0, "y": 0}},
"coverage": "full",
"coordinate_space": "Coordinate space: logical; origin (0, 0); size 1280x800; backend ScreenShot2; coverage full; topology observed stable before/after capture"},
{"delay_ms": 50, "path": "/tmp/s/frame_50.png", "uri": "kwin://screenshots/frame_50.png",
"width": 1280, "height": 800, "size_kb": 9.8, "mapping": {"scale": 1.0, "origin": {"x": 0,
"y": 0}}, "coverage": "full",
"coordinate_space": "Coordinate space: logical; origin (0, 0); size 1280x800; backend ScreenShot2; coverage full; topology observed stable before/after capture"}],
"held": {"buttons": ["left"], "keys": ["shift"]}, "warnings": ["moved while left was held"],
"button": "right", "count": 1, "modifiers": null, "hold_ms": 0}"#,
            "Clicked right at (10, 20)
Captured 2 frames:
  0ms: /tmp/s/frame_0.png (12.3 KB)
    Coordinate space: logical; origin (0, 0); size 1280x800; backend ScreenShot2; coverage full; topology observed stable before/after capture
    Image: 1280x800 px; scale 1; resource kwin://screenshots/frame_0.png
  50ms: /tmp/s/frame_50.png (9.8 KB)
    Coordinate space: logical; origin (0, 0); size 1280x800; backend ScreenShot2; coverage full; topology observed stable before/after capture
    Image: 1280x800 px; scale 1; resource kwin://screenshots/frame_50.png
Warning: moved while left was held
Still held: left, shift",
        );
        golden(
            ToolResult::PointerHoldResult,
            r#"{"tool": "pointer_hold", "at": {"x": 8, "y": 8}, "element": null, "frames": [],
"held": {"buttons": [], "keys": []}, "warnings": [], "phase": "release", "button": "left",
"changed": true}"#,
            "Button left released at (8, 8)",
        );
        golden(
            ToolResult::PointerMoveResult,
            r#"{"tool": "pointer_move", "at": null, "element": null, "frames": [], "held": {"buttons": [],
"keys": []}, "warnings": []}"#,
            "Mouse moved to (unknown)",
        );
        golden(
            ToolResult::KeyboardHoldResult,
            r#"{"tool": "keyboard_hold", "at": null, "element": null, "frames": [], "held": {"buttons": [],
"keys": []}, "warnings": [], "phase": "release", "keys": "alt", "changed": true}"#,
            "Key up: alt",
        );
    }

    #[test]
    fn windows_render_and_serialize_like_pydantic() {
        golden(
            ToolResult::WindowList,
            r#"{"filter": null, "windows": [{"id": "{3f2c-a1}", "app_id": "org.kde.kcalc",
"caption": "KCalc — \"x\"", "kind": "normal", "active": true, "frame": {"x": -5, "y": 0,
"width": 400, "height": 500}, "client": {"x": 0, "y": 30, "width": 390, "height": 465},
"moveable": true, "resizeable": true, "closeable": true, "desktops": ["d1"],
"on_all_desktops": false}, {"id": "{b}", "app_id": "org.kde.kwrite",
"caption": "Untitled — KWrite", "kind": "dialog", "active": false, "frame": {"x": 10, "y": 20,
"width": 800, "height": 600}, "client": {"x": 10, "y": 50, "width": 800, "height": 570},
"moveable": false, "resizeable": false, "closeable": true, "desktops": [],
"on_all_desktops": true}]}"#,
            r#"Windows (2):
- org.kde.kcalc "KCalc — \"x\"" [active]
    id:     {3f2c-a1}
    frame:  (-5, 0, 400x500)
    client: (0, 30, 390x465)
    kind:   normal
    moveable: True, resizeable: True, closeable: True
    desktops: ['d1']
- org.kde.kwrite "Untitled — KWrite"
    id:     {b}
    frame:  (10, 20, 800x600)
    client: (10, 50, 800x570)
    kind:   dialog
    moveable: False, resizeable: False, closeable: True
    desktops: [] (all desktops)"#,
        );
        golden(
            ToolResult::DesktopList,
            r#"{"desktops": [{"id": "d-1", "name": "Desktop 1", "current": true}], "current_desktop_id": "d-1"}"#,
            r#"Virtual desktops (1):
- "Desktop 1" [current]
    id: d-1"#,
        );
        golden(
            ToolResult::WindowFocusResult,
            r#"{"window_id": "{3f2c-a1}", "window": {"id": "{3f2c-a1}", "app_id": "org.kde.kcalc",
"caption": "KCalc — \"x\"", "kind": "normal", "active": true, "frame": {"x": -5, "y": 0,
"width": 400, "height": 500}, "client": {"x": 0, "y": 30, "width": 390, "height": 465},
"moveable": true, "resizeable": true, "closeable": true, "desktops": ["d1"],
"on_all_desktops": false}, "observation_error": null, "frames": [], "warnings": []}"#,
            r#"Focused: org.kde.kcalc "KCalc — \"x\""
- org.kde.kcalc "KCalc — \"x\"" [active]
    id:     {3f2c-a1}
    frame:  (-5, 0, 400x500)
    client: (0, 30, 390x465)
    kind:   normal
    moveable: True, resizeable: True, closeable: True
    desktops: ['d1']"#,
        );
        golden(
            ToolResult::WindowFocusResult,
            r#"{"window_id": "{gone}", "window": null, "observation_error": null, "frames": [], "warnings": []}"#,
            "Focused: {gone}
observed: window no longer exists (it closed or its client exited)",
        );
        golden(
            ToolResult::WindowFocusResult,
            r#"{"window_id": "{3f2c-a1}", "window": null,
"observation_error": "KWin query timed out after 30s", "frames": [], "warnings": []}"#,
            "Focused: {3f2c-a1}
observation failed: KWin query timed out after 30s (the window may already have moved)",
        );
        golden(
            ToolResult::WindowPlaceResult,
            r#"{"window_id": "{3f2c-a1}", "requested_frame": {"x": -5, "y": null, "width": 300,
"height": null}, "requested_desktop": null, "window": {"id": "{3f2c-a1}",
"app_id": "org.kde.kcalc", "caption": "KCalc — \"x\"", "kind": "normal", "active": true,
"frame": {"x": -5, "y": 0, "width": 400, "height": 500}, "client": {"x": 0, "y": 30,
"width": 390, "height": 465}, "moveable": true, "resizeable": true, "closeable": true,
"desktops": ["d1"], "on_all_desktops": false}, "observation_error": null,
"before": {"app_id": "org.kde.kcalc", "caption": "KCalc — \"x\"", "frame": {"x": 0, "y": 0,
"width": 400, "height": 500}, "desktops": ["d1"], "on_all_desktops": false, "moveable": true,
"resizeable": true}, "applied": {"frame": false, "desktop": null}, "pending": ["width"],
"current_desktop_before": null, "current_desktop_after": null, "frames": [], "warnings": []}"#,
            r#"Geometry update requested: org.kde.kcalc "KCalc — \"x\"" ({3f2c-a1})
before:    (0, 0, 400x500)
requested: x=-5, y=None, width=300, height=None
observed:  (-5, 0, 400x500)
not yet applied: width (the client may still be applying the change; verify with window_list)
moveable: True, resizeable: True
- org.kde.kcalc "KCalc — \"x\"" [active]
    id:     {3f2c-a1}
    frame:  (-5, 0, 400x500)
    client: (0, 30, 390x465)
    kind:   normal
    moveable: True, resizeable: True, closeable: True
    desktops: ['d1']"#,
        );
        golden(
            ToolResult::WindowPlaceResult,
            r#"{"window_id": "{3f2c-a1}", "requested_frame": null, "requested_desktop": "d1",
"window": {"id": "{3f2c-a1}", "app_id": "org.kde.kcalc", "caption": "KCalc — \"x\"",
"kind": "normal", "active": true, "frame": {"x": -5, "y": 0, "width": 400, "height": 500},
"client": {"x": 0, "y": 30, "width": 390, "height": 465}, "moveable": true, "resizeable": true,
"closeable": true, "desktops": ["d1"], "on_all_desktops": false}, "observation_error": null,
"before": {"app_id": "org.kde.kcalc", "caption": "KCalc — \"x\"", "frame": {"x": 0, "y": 0,
"width": 400, "height": 500}, "desktops": [], "on_all_desktops": true, "moveable": true,
"resizeable": true}, "applied": {"frame": null, "desktop": true}, "pending": [],
"current_desktop_before": "d1", "current_desktop_after": "d1", "frames": [], "warnings": []}"#,
            r#"Window desktop set: {3f2c-a1} -> d1
before:   [] (all desktops)
observed: ['d1']
current desktop: d1 -> d1
moveable: True, resizeable: True
- org.kde.kcalc "KCalc — \"x\"" [active]
    id:     {3f2c-a1}
    frame:  (-5, 0, 400x500)
    client: (0, 30, 390x465)
    kind:   normal
    moveable: True, resizeable: True, closeable: True
    desktops: ['d1']"#,
        );
        golden(
            ToolResult::WindowPlaceResult,
            r#"{"window_id": "{3f2c-a1}", "requested_frame": {"x": 5, "y": null, "width": null,
"height": null}, "requested_desktop": null, "window": null, "observation_error": null,
"before": {"app_id": "org.kde.kcalc", "caption": "KCalc — \"x\"", "frame": {"x": 0, "y": 0,
"width": 400, "height": 500}, "desktops": ["d1"], "on_all_desktops": false, "moveable": true,
"resizeable": true}, "applied": {"frame": false, "desktop": null}, "pending": [],
"current_desktop_before": null, "current_desktop_after": null, "frames": [], "warnings": []}"#,
            r#"Geometry update requested: org.kde.kcalc "KCalc — \"x\"" ({3f2c-a1})
before:    (0, 0, 400x500)
requested: x=5, y=None, width=None, height=None
observed: window no longer exists (it closed or its client exited)
moveable: True, resizeable: True"#,
        );
        golden(
            ToolResult::WindowPlaceResult,
            r#"{"window_id": "{3f2c-a1}", "requested_frame": {"x": null, "y": 7, "width": null,
"height": null}, "requested_desktop": "d2", "window": null,
"observation_error": "KWin query timed out after 30s", "before": {"app_id": "org.kde.kcalc",
"caption": "KCalc — \"x\"", "frame": {"x": 0, "y": 0, "width": 400, "height": 500},
"desktops": ["d1"], "on_all_desktops": false, "moveable": true, "resizeable": true},
"applied": {"frame": false, "desktop": false}, "pending": [], "current_desktop_before": "d1",
"current_desktop_after": null, "frames": [],
"warnings": ["frame capture failed after the action: no ScreenShot2"]}"#,
            r#"Window desktop not confirmed: {3f2c-a1} -> d2
before:   ['d1']
current desktop: d1 -> None
Geometry update requested: org.kde.kcalc "KCalc — \"x\"" ({3f2c-a1})
before:    (0, 0, 400x500)
requested: x=None, y=7, width=None, height=None
observation failed: KWin query timed out after 30s (the window may already have moved)
moveable: True, resizeable: True
Warning: frame capture failed after the action: no ScreenShot2"#,
        );
        golden(
            ToolResult::WindowCloseResult,
            r#"{"window_id": "{3f2c-a1}", "app_id": "org.kde.kcalc", "caption": "KCalc", "requested": true,
"consent": "not_required", "refusal": null, "frames": [], "warnings": []}"#,
            r#"Close requested: org.kde.kcalc "KCalc" ({3f2c-a1}). The app may keep the window open, for example to ask about unsaved changes; check window_list."#,
        );
        golden(
            ToolResult::WindowCloseResult,
            r#"{"window_id": "{nope}", "app_id": null, "caption": null, "requested": false, "consent": null,
"refusal": "no_window", "frames": [], "warnings": []}"#,
            "No window with id '{nope}'.",
        );
        golden(
            ToolResult::WindowCloseResult,
            r#"{"window_id": "{panel}", "app_id": "plasmashell", "caption": "Panel", "requested": false,
"consent": "not_required", "refusal": "not_closeable", "frames": [], "warnings": []}"#,
            r#"Window plasmashell "Panel" ({panel}) cannot be closed."#,
        );
        golden(
            ToolResult::WindowCloseResult,
            r#"{"window_id": "{k}", "app_id": null, "caption": null, "requested": false,
"consent": "not_confirmed", "refusal": "no_consent", "frames": [], "warnings": []}"#,
            "window_close not performed: the user did not confirm closing window {k}.",
        );
        golden(
            ToolResult::WindowCloseResult,
            r#"{"window_id": "{k}", "app_id": null, "caption": null, "requested": false, "consent": "declined",
"refusal": "no_consent", "frames": [], "warnings": []}"#,
            "window_close not performed: the user declined closing window {k}. Do not retry unless the user asks.",
        );
        golden(
            ToolResult::WindowCloseResult,
            r#"{"window_id": "{k}", "app_id": null, "caption": null, "requested": false,
"consent": "cancelled", "refusal": "no_consent", "frames": [], "warnings": []}"#,
            "window_close not performed: the confirmation for window {k} was dismissed or never shown (a client with no one to answer cancels it automatically). If the user asked to close this window, close it through the app's own UI instead.",
        );
        golden(
            ToolResult::WindowCloseResult,
            r#"{"window_id": "{k}", "app_id": null, "caption": null, "requested": false,
"consent": "unsupported", "refusal": "no_consent", "frames": [], "warnings": []}"#,
            "window_close is disabled in live sessions: it could discard unsaved work on the real desktop. Close the window through the app's own UI instead.",
        );
        golden(ToolResult::WindowList, r#"{"filter": null, "windows": []}"#, "No windows found.");
        golden(
            ToolResult::WindowList,
            r#"{"filter": {"id": null, "app_id": "kcalc", "caption": null, "active": null, "kind": null},
"windows": []}"#,
            "No windows found for 'kcalc'.",
        );
        golden(
            ToolResult::WindowList,
            r#"{"filter": {"id": "{nope'}", "app_id": null, "caption": null, "active": null, "kind": null},
"windows": []}"#,
            r#"No window with id "{nope'}"."#,
        );
        golden(
            ToolResult::WindowList,
            r#"{"filter": {"id": "{x}", "app_id": "kcalc", "caption": null, "active": null, "kind": null},
"windows": []}"#,
            "No window with id '{x}'.",
        );
        golden(
            ToolResult::WindowList,
            r#"{"filter": {"id": null, "app_id": null, "caption": null, "active": true, "kind": null},
"windows": []}"#,
            "No active window.",
        );
        golden(
            ToolResult::WindowList,
            r#"{"filter": {"id": null, "app_id": null, "caption": "Untitled", "active": null, "kind": null},
"windows": []}"#,
            "No windows found.",
        );
        golden(
            ToolResult::WindowList,
            r#"{"filter": {"id": null, "app_id": null, "caption": null, "active": true, "kind": null},
"windows": [{"id": "{3f2c-a1}", "app_id": "org.kde.kcalc", "caption": "KCalc — \"x\"",
"kind": "normal", "active": true, "frame": {"x": -5, "y": 0, "width": 400, "height": 500},
"client": {"x": 0, "y": 30, "width": 390, "height": 465}, "moveable": true, "resizeable": true,
"closeable": true, "desktops": ["d1"], "on_all_desktops": false}]}"#,
            r#"Active window:
- org.kde.kcalc "KCalc — \"x\"" [active]
    id:     {3f2c-a1}
    frame:  (-5, 0, 400x500)
    client: (0, 30, 390x465)
    kind:   normal
    moveable: True, resizeable: True, closeable: True
    desktops: ['d1']"#,
        );
        golden(
            ToolResult::WindowList,
            r#"{"filter": {"id": null, "app_id": null, "caption": null, "active": true, "kind": ["normal"]},
"windows": [{"id": "{b}", "app_id": "org.kde.kwrite", "caption": "Untitled — KWrite",
"kind": "dialog", "active": false, "frame": {"x": 10, "y": 20, "width": 800, "height": 600},
"client": {"x": 10, "y": 50, "width": 800, "height": 570}, "moveable": false,
"resizeable": false, "closeable": true, "desktops": [], "on_all_desktops": true}]}"#,
            r#"Windows (1):
- org.kde.kwrite "Untitled — KWrite"
    id:     {b}
    frame:  (10, 20, 800x600)
    client: (10, 50, 800x570)
    kind:   dialog
    moveable: False, resizeable: False, closeable: True
    desktops: [] (all desktops)"#,
        );
        golden(
            ToolResult::DesktopList,
            r#"{"desktops": [], "current_desktop_id": null}"#,
            "No virtual desktops found.",
        );
        golden(
            ToolResult::DesktopList,
            r#"{"desktops": [{"id": "d-1", "name": "Desktop 1", "current": true}, {"id": "d-2",
"name": "Work \"2\"", "current": false}], "current_desktop_id": "d-1"}"#,
            r#"Virtual desktops (2):
- "Desktop 1" [current]
    id: d-1
- "Work \"2\""
    id: d-2"#,
        );
    }

    #[test]
    fn frames_and_escape_hatches_render_and_serialize_like_pydantic() {
        golden(
            ToolResult::Frame,
            r#"{"delay_ms": null, "path": "/tmp/agent-kwin-screenshots-1/screenshot_20261012_120000.png",
"uri": "kwin://screenshots/screenshot_20261012_120000.png", "width": 1280, "height": 800,
"size_kb": 12.3, "mapping": {"scale": 1.0, "origin": {"x": 0, "y": 0}}, "coverage": "full",
"coordinate_space": "Coordinate space: logical; origin (0, 0); size 1280x800; backend ScreenShot2; coverage full; topology observed stable before/after capture"}"#,
            "Screenshot saved: /tmp/agent-kwin-screenshots-1/screenshot_20261012_120000.png (12.3 KB)
Coordinate space: logical; origin (0, 0); size 1280x800; backend ScreenShot2; coverage full; topology observed stable before/after capture
Image: 1280x800 px; scale 1; resource kwin://screenshots/screenshot_20261012_120000.png",
        );
        golden(
            ToolResult::ClipboardText,
            r#"{"text": "héllo\n"}"#,
            "héllo
",
        );
        golden(
            ToolResult::ClipboardWriteResult,
            r#"{"length": 5, "echo": "'hello'"}"#,
            "Clipboard set: 'hello'",
        );
        golden(
            ToolResult::ClipboardWriteResult,
            r#"{"length": 201, "echo": "<201 characters>"}"#,
            "Clipboard set: <201 characters>",
        );
        golden(
            ToolResult::DbusReply,
            r#"{"reply": "{a1b2}", "signature": "s"}"#,
            "(reply signature 's')
{a1b2}",
        );
        golden(ToolResult::DbusReply, r#"{"reply": null, "signature": ""}"#, "(no reply)");
        golden(
            ToolResult::DbusReply,
            r#"{"reply": true, "signature": "b"}"#,
            "(reply signature 'b')
true",
        );
        golden(
            ToolResult::DbusReply,
            r#"{"reply": 1.5, "signature": "d"}"#,
            "(reply signature 'd')
1.5",
        );
        golden(
            ToolResult::DbusReply,
            r#"{"reply": [1, "x"], "signature": "is"}"#,
            r#"(reply signature 'is')
[1, "x"]"#,
        );
        golden(
            ToolResult::DbusReply,
            r#"{"reply": {"a": [1, 2]}, "signature": "a{sv}"}"#,
            r#"(reply signature 'a{sv}')
{"a": [1, 2]}"#,
        );
        golden(
            ToolResult::WaylandGlobals,
            r#"{"filter": "", "lines": ["interface: 'wl_seat', version: 9, name: 3"],
"globals": [{"interface": "wl_seat", "version": 9, "name": 3}]}"#,
            "interface: 'wl_seat', version: 9, name: 3",
        );
        golden(
            ToolResult::WaylandGlobals,
            r#"{"filter": "WL_SEAT", "lines": [], "globals": []}"#,
            "No protocols matching 'WL_SEAT' found.",
        );
        golden(
            ToolResult::Frame,
            r#"{"delay_ms": null, "path": "/tmp/agent-kwin-screenshots-1/screenshot_20261012_120000.png",
"uri": "kwin://screenshots/screenshot_20261012_120000.png", "width": 1280, "height": 800,
"size_kb": 7.0, "mapping": null, "coverage": "partial",
"coordinate_space": "Coordinate space: unavailable (topology changed); backend spectacle"}"#,
            "Screenshot saved: /tmp/agent-kwin-screenshots-1/screenshot_20261012_120000.png (7.0 KB)
Coordinate space: unavailable (topology changed); backend spectacle
Image: 1280x800 px; scale unavailable; resource kwin://screenshots/screenshot_20261012_120000.png",
        );
        golden(
            ToolResult::Frame,
            r#"{"delay_ms": null, "path": "/tmp/agent-kwin-screenshots-1/screenshot_20261012_120000.png",
"uri": "kwin://screenshots/screenshot_20261012_120000.png", "width": 640, "height": 400,
"size_kb": 0.25, "mapping": {"scale": 0.3333333333333333, "origin": {"x": -5, "y": 0}},
"coverage": "full",
"coordinate_space": "Coordinate space: logical; origin (0, 0); size 1280x800; backend ScreenShot2; coverage full; topology observed stable before/after capture"}"#,
            "Screenshot saved: /tmp/agent-kwin-screenshots-1/screenshot_20261012_120000.png (0.2 KB)
Coordinate space: logical; origin (0, 0); size 1280x800; backend ScreenShot2; coverage full; topology observed stable before/after capture
Image: 640x400 px; scale 0.333333; resource kwin://screenshots/screenshot_20261012_120000.png",
        );
        golden(
            ToolResult::DbusReply,
            r#"{"reply": 1e16, "signature": "d"}"#,
            "(reply signature 'd')
1e+16",
        );
        golden(
            ToolResult::DbusReply,
            r#"{"reply": -7, "signature": "i"}"#,
            "(reply signature 'i')
-7",
        );
        golden(
            ToolResult::DbusReply,
            r#"{"reply": ["é\"\n😀", 1e-7, null, true, {}, {"k": [], "l": 2.0}], "signature": "av"}"#,
            r#"(reply signature 'av')
["\u00e9\"\u007f\n\ud83d\ude00", 1e-07, null, true, {}, {"k": [], "l": 2.0}]"#,
        );
    }
}
