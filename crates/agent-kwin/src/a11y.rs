//! AT-SPI2 client: element queries, waits, live re-reads of refs and actions.
//!
//! Speaks `org.a11y.atspi.*` directly on the accessibility bus and follows libatspi in what it
//! reads, in its role names and state nicks, and in how long it waits for an application. Every
//! element returned carries a ref `e<generation>.<n>` that names it in an LRU ref table; a new
//! connection to the accessibility bus starts a new generation.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fmt;
use std::ops::Range;
use std::path::Path;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::Duration;

use futures_util::future::join_all;
use futures_util::stream::{self, FuturesUnordered, StreamExt};
use tokio::sync::{OnceCell, Semaphore, mpsc, oneshot};
use tokio::time::{Instant, sleep, sleep_until, timeout, timeout_at};
use zbus::message::Type;
use zbus::{
    DBusError as _, DynamicType, Message, MessageStream, OwnedObjectPath, OwnedVariant, Structure,
    Variant,
};

use crate::bus::{Bus, BusError};
use crate::error::{Error, Result};
use crate::input::aborted;
use crate::kwin::{KWin, KWinWindow};
use crate::models::{
    DepthLimit, ElementAddress, Locator, MatchMode, NameSource, Rect, UIElement, UnansweredApp,
    WaitUntil,
};
use crate::process::check_sleep;
use crate::progress;
use crate::pyfmt::{bare_field, bare_list, fmt_g, prose_field, quoted_field, repr_list, repr_str};
use crate::schema::close_match;
use crate::session::SessionEnv;
use crate::spoken_name::{
    SpokenNameKey, casefold, collapse_whitespace, normalize_spoken_name, spoken_name_matches,
};

const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT_PATH: &str = "/org/a11y/atspi/accessible/root";
/// The path of a reference to no object.
const NULL_PATH: &str = "/org/a11y/atspi/null";

const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const APPLICATION: &str = "org.a11y.atspi.Application";
const ACTION: &str = "org.a11y.atspi.Action";
const COMPONENT: &str = "org.a11y.atspi.Component";
const TEXT: &str = "org.a11y.atspi.Text";
const VALUE: &str = "org.a11y.atspi.Value";

/// The signals that announce destroyed objects and applications that left the bus.
///
/// `ChildrenChanged` is left out: a removed child may only have moved to another parent, and
/// libatspi keeps such an object alive too.
const REMOVAL_SIGNALS: [&str; 3] = [
    "type='signal',interface='org.a11y.atspi.Cache',member='RemoveAccessible'",
    "type='signal',interface='org.a11y.atspi.Event.Object',member='StateChanged',arg0='defunct'",
    "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',\
     member='NameOwnerChanged'",
];

/// `ATSPI_COORD_TYPE_WINDOW`.
///
/// WINDOW extents are window-local and reliable for both Qt and GTK; SCREEN extents are (0,0) on
/// GTK4 and already include the output origin for Qt on a second output, so they cannot be used.
const COORD_WINDOW: u32 = 1;

/// `ATSPI_ROLE_EXTENDED`: the application names the role itself.
const ROLE_EXTENDED: usize = 70;

/// `atspi_role_get_name()` of every role, by value.
const ROLES: [&str; 132] = [
    "invalid",
    "accelerator label",
    "alert",
    "animation",
    "arrow",
    "calendar",
    "canvas",
    "check box",
    "check menu item",
    "color chooser",
    "column header",
    "combo box",
    "date editor",
    "desktop icon",
    "desktop frame",
    "dial",
    "dialog",
    "directory pane",
    "drawing area",
    "file chooser",
    "filler",
    "focus traversable",
    "font chooser",
    "frame",
    "glass pane",
    "html container",
    "icon",
    "image",
    "internal frame",
    "label",
    "layered pane",
    "list",
    "list item",
    "menu",
    "menu bar",
    "menu item",
    "option pane",
    "page tab",
    "page tab list",
    "panel",
    "password text",
    "popup menu",
    "progress bar",
    "button",
    "radio button",
    "radio menu item",
    "root pane",
    "row header",
    "scroll bar",
    "scroll pane",
    "separator",
    "slider",
    "spin button",
    "split pane",
    "status bar",
    "table",
    "table cell",
    "table column header",
    "table row header",
    "tearoff menu item",
    "terminal",
    "text",
    "toggle button",
    "tool bar",
    "tool tip",
    "tree",
    "tree table",
    "unknown",
    "viewport",
    "window",
    "extended",
    "header",
    "footer",
    "paragraph",
    "ruler",
    "application",
    "autocomplete",
    "editbar",
    "embedded",
    "entry",
    "chart",
    "caption",
    "document frame",
    "heading",
    "page",
    "section",
    "redundant object",
    "form",
    "link",
    "input method window",
    "table row",
    "tree item",
    "document spreadsheet",
    "document presentation",
    "document text",
    "document web",
    "document email",
    "comment",
    "list box",
    "grouping",
    "image map",
    "notification",
    "info bar",
    "level bar",
    "title bar",
    "block quote",
    "audio",
    "video",
    "definition",
    "article",
    "landmark",
    "log",
    "marquee",
    "math",
    "rating",
    "timer",
    "static",
    "math fraction",
    "math root",
    "subscript",
    "superscript",
    "description list",
    "description term",
    "description value",
    "footnote",
    "content deletion",
    "content insertion",
    "mark",
    "suggestion",
    "push button menu",
    "switch",
    "last defined",
];

/// The nick of every `AtspiStateType`, by bit number, with the enum's sentinel.
const STATES: [&str; 45] = [
    "invalid",
    "active",
    "armed",
    "busy",
    "checked",
    "collapsed",
    "defunct",
    "editable",
    "enabled",
    "expandable",
    "expanded",
    "focusable",
    "focused",
    "has-tooltip",
    "horizontal",
    "iconified",
    "modal",
    "multi-line",
    "multiselectable",
    "opaque",
    "pressed",
    "resizable",
    "selectable",
    "selected",
    "sensitive",
    "showing",
    "single-line",
    "stale",
    "transient",
    "vertical",
    "visible",
    "manages-descendants",
    "indeterminate",
    "required",
    "truncated",
    "animated",
    "invalid-entry",
    "supports-autocompletion",
    "selectable-text",
    "is-default",
    "visited",
    "checkable",
    "has-popup",
    "read-only",
    "last-defined",
];

/// Elements such as editors expose their whole document through the Text interface; cap it so a
/// tree dump stays readable.
const MAX_TEXT_CHARS: i32 = 200;

/// Acting on an element found by an incomplete discovery could trigger the wrong control, so any
/// unreadable node in the searched scope, even a non-candidate, fails the strict search closed
/// instead of being skipped. The depth limit exists for the same reason: no match may hide below.
const ACTION_SEARCH_MAX_DEPTH: i64 = 64;

/// Keeps a wait with a poll interval of 0 from occupying a CPU core.
const MIN_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// How long a wait for present elements re-polls matches that have no position yet.
const POSITION_SETTLE: Duration = Duration::from_secs(1);

/// Roles a warning about an unmatched role lists.
const MAX_WARNED_ROLES: usize = 8;
/// Entries of the ref table; the least recently used ref is evicted beyond it.
const REF_TABLE_CAPACITY: usize = 4096;

/// libatspi's limit for one call, and the longer one it grants an application it met recently.
const CALL_TIMEOUT: Duration = Duration::from_millis(800);
const STARTUP_TIME: Duration = Duration::from_secs(15);
/// Calls in flight per application.
const APP_CONCURRENCY: usize = 32;

const KWIN_TIMEOUT: Duration = Duration::from_secs(5);
const PROC: &str = "/proc";
/// How long buttons show an action as a press before they act, by the toolkit that names it so.
/// They merge or drop another press before that. Both times leave room for a late timer.
///
/// Qt: `QAbstractButton::animateClick` takes 100 ms, 5 % more or less.
const QT_PRESS: (&str, Duration) = ("press", Duration::from_millis(120));
/// GTK 4: `ACTIVATE_TIMEOUT` of GtkButton is 250 ms. GTK 3 uses the same name but acts at once.
const GTK_PRESS: (&str, Duration) = ("click", Duration::from_millis(270));
/// Bound of one attempt; a wait adds its own timeout.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const RETRY_PAUSE: Duration = Duration::from_millis(500);
const HEARTBEAT: Duration = Duration::from_millis(250);
/// libdbus's default reply timeout.
const ADDRESS_TIMEOUT: Duration = Duration::from_secs(25);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// libdbus's text for a call that got no reply in time.
const NO_REPLY: &str = "Did not receive a reply. Possible causes include: the remote application \
                        did not send a reply, the message bus security policy blocked the reply, \
                        the reply timeout expired, or the network connection was broken.";

// ── Public interface ─────────────────────────────────────────────────────

/// An invoked action. `error` is set when the application did not confirm the dispatch: the
/// request was sent and the action may have run.
#[derive(Debug, Clone, PartialEq)]
pub struct Invoked {
    pub element: UIElement,
    pub action: String,
    pub error: Option<String>,
}

/// What one walk read, and what it could not read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Reading {
    pub elements: Vec<UIElement>,
    pub warnings: Vec<String>,
    pub unanswered: Vec<UnansweredApp>,
    pub depth_limit: Option<DepthLimit>,
}

/// Snapshots every KWin window of the session bus at an address; `None` when KWin did not answer.
type WindowSource = Arc<dyn Fn(&str) -> Option<Vec<KWinWindow>> + Send + Sync>;

/// The accessibility side of one engine: the ref table and the connection it belongs to.
pub struct Accessibility {
    /// Generation of the current connection; refs embed it. 0 means none was made yet.
    generation: u64,
    refs: RefTable,
    worker: Option<Worker>,
    windows: WindowSource,
    startup_time: Duration,
}

impl Default for Accessibility {
    fn default() -> Self {
        Self::new()
    }
}

impl Accessibility {
    pub fn new() -> Self {
        Self::with_windows(Arc::new(|address: &str| KWin::new(address).collect_windows().ok()))
    }

    fn with_windows(windows: WindowSource) -> Self {
        Self {
            generation: 0,
            refs: RefTable::new(0, REF_TABLE_CAPACITY),
            worker: None,
            windows,
            startup_time: STARTUP_TIME,
        }
    }

    /// Every element matching `locator` down to `max_depth`, in pre-order, with refs.
    pub fn query(
        &mut self,
        env: &SessionEnv,
        locator: &Locator,
        max_depth: i64,
    ) -> Result<Reading> {
        let criteria = Criteria::new(locator)?;
        self.run(
            env,
            "query",
            true,
            REQUEST_TIMEOUT,
            &mut || {},
            async |worker: &Worker, refs: &mut RefTable| {
                Ok(worker.walk(&criteria, max_depth).await.reading(refs, locator))
            },
        )
    }

    /// Poll the `locator` walk until its matches are present (one or more) or absent (none).
    ///
    /// Returns the reading of the last poll, whether the wait was satisfied, and the elapsed
    /// milliseconds; a timeout is data, not an error. `timeout_ms <= 0` polls exactly once.
    /// Fails at once when the process is exiting.
    /// Progress is reported on the calling thread.
    pub fn wait(
        &mut self,
        env: &SessionEnv,
        locator: &Locator,
        max_depth: i64,
        until: WaitUntil,
        timeout_ms: i64,
        poll_interval_ms: i64,
    ) -> Result<(Reading, bool, i64)> {
        let criteria = Criteria::new(locator)?;
        let wait_time = millis(timeout_ms);
        let interval = millis(poll_interval_ms).max(MIN_POLL_INTERVAL);
        check_sleep(interval.min(wait_time))?;
        let description = format!("Waiting for {}", locator.describe());
        let start = Instant::now();
        let mut last_reported = 0.0;
        let mut heartbeat = || {
            // The last walk can run past the timeout. Clamp to the total and skip values that do
            // not advance: progress::report() would treat an equal value as a new phase.
            let total = wait_time.as_secs_f64() * 1000.0;
            let elapsed = (start.elapsed().as_secs_f64() * 1000.0).min(total);
            if elapsed > last_reported {
                last_reported = elapsed;
                progress::report(elapsed, Some(total), Some(&description));
            }
        };
        self.run(
            env,
            "wait",
            true,
            wait_time + REQUEST_TIMEOUT,
            &mut heartbeat,
            async |worker: &Worker, refs: &mut RefTable| {
                let (walk, satisfied, elapsed) = tokio::select! {
                    done = worker.wait(&criteria, max_depth, until, wait_time, interval) => done,
                    () = aborted() => {
                        return Err("agent-kwin is shutting down; the wait stopped".to_owned());
                    }
                    () = progress::cancelled() => return Err("Request cancelled".to_owned()),
                };
                Ok((walk.reading(refs, locator), satisfied, elapsed))
            },
        )
    }

    /// Live data for minted refs, in order; the first stale ref is the error.
    pub fn resolve(&mut self, env: &SessionEnv, refs: &[String]) -> Result<Vec<UIElement>> {
        for reference in refs {
            self.check_ref(reference)?;
        }
        self.run(
            env,
            "resolve",
            true,
            REQUEST_TIMEOUT,
            &mut || {},
            async |worker: &Worker, table: &mut RefTable| {
                let found = worker.resolve(table, refs).await;
                found
                    .into_iter()
                    .map(|found| found.map(|found| found.element))
                    .collect::<Result<Vec<_>, String>>()
            },
        )
    }

    /// Invoke the first available of `actions` on a ref, or on the single element a strict,
    /// fail-closed search finds. `actions` are trimmed, non-empty names in priority order.
    pub fn invoke(
        &mut self,
        env: &SessionEnv,
        address: &ElementAddress,
        actions: &[String],
    ) -> Result<Invoked> {
        if let ElementAddress::Ref(address) = address {
            self.check_ref(&address.r#ref)?;
        }
        // Set while an action that was sent has no answer yet. Until then nothing can have run.
        let unanswered = Cell::new(false);
        self.run(
            env,
            "action",
            false,
            REQUEST_TIMEOUT,
            &mut || {},
            async |worker: &Worker, refs: &mut RefTable| {
                let target = match address {
                    ElementAddress::Ref(address) => {
                        worker.target_by_ref(refs, &address.r#ref, actions).await?
                    }
                    ElementAddress::Strict(address) => {
                        worker.target_by_locator(refs, &address.strict, actions).await?
                    }
                };
                unanswered.set(true);
                let Target { found, index, action } = target;
                let node = &found.entry.node;
                let sent = worker.call(node, ACTION, "DoAction", &index).await;
                worker.pressed(node, &action);
                let error = match sent {
                    Ok(true) => None,
                    Ok(false) => {
                        unanswered.set(false);
                        return Err(format!(
                            "AT-SPI action {} matched one element but the application \
                                 reported failure.",
                            repr_str(&action)
                        ));
                    }
                    // The request was sent but not confirmed (e.g. a timeout because the
                    // action opened a modal dialog): it may still have run.
                    Err(error) => Some(error.to_string()),
                };
                Ok(Invoked { element: found.element, action, error })
            },
        )
        .map_err(|error| {
            if unanswered.get() {
                Error::runtime(format!(
                    "{error}. The action may still have run; check the UI before retrying."
                ))
            } else {
                error
            }
        })
    }

    /// Reject a malformed ref, or one minted by another generation.
    pub fn check_ref(&self, reference: &str) -> Result<()> {
        check_generation(reference, self.generation)
    }

    /// Drop the connection and with it every ref.
    pub fn reset(&mut self) {
        self.worker = None;
        self.refs = RefTable::new(self.generation, REF_TABLE_CAPACITY);
    }

    /// Run one request on the current connection, bounded by `limit`.
    ///
    /// `body` fails with a refusal, which is final. A timeout or a lost connection discards the
    /// connection, and with `retry` the request runs once more on a fresh one. `heartbeat` runs
    /// periodically meanwhile.
    fn run<T>(
        &mut self,
        env: &SessionEnv,
        op: &str,
        retry: bool,
        limit: Duration,
        heartbeat: &mut dyn FnMut(),
        mut body: impl AsyncFnMut(&Worker, &mut RefTable) -> Result<T, String>,
    ) -> Result<T> {
        let mut last_error = String::new();
        let attempts = if retry { 2 } else { 1 };
        for attempt in 0..attempts {
            if attempt > 0 {
                std::thread::sleep(RETRY_PAUSE);
            }
            let outcome = match self.ensure_worker(env) {
                Ok((worker, refs)) => {
                    let request = with_heartbeat(body(worker, refs), &mut *heartbeat);
                    let outcome = worker.bus.block_on(limit, async { Ok(request.await) });
                    if outcome.is_ok() && worker.bus.connection().is_closed() {
                        Err(BusError::Local("the accessibility bus closed the connection".into()))
                    } else {
                        outcome
                    }
                }
                Err(error) => Err(error),
            };
            last_error = match outcome {
                Ok(result) => return result.map_err(Error::Runtime),
                Err(BusError::Timeout(_)) => {
                    format!(
                        "AT-SPI2 query timed out after {}s (op={op})",
                        fmt_g(limit.as_secs_f64())
                    )
                }
                Err(error) => format!("AT-SPI2 query failed: {error}"),
            };
            self.worker = None;
        }
        if retry {
            last_error
                .push_str(". Retried once but still failed — the AT-SPI2 bus may be unstable.");
        }
        Err(Error::Runtime(last_error))
    }

    /// The connection for the current session bus, replaced when its bus is another one now.
    fn ensure_worker(
        &mut self,
        env: &SessionEnv,
    ) -> std::result::Result<(&Worker, &mut RefTable), BusError> {
        let session_bus = env.dbus_address();
        let a11y_bus = a11y_bus_address(env);
        let current = self
            .worker
            .take()
            .filter(|worker| worker.session_bus == session_bus && worker.a11y_bus == a11y_bus);
        let worker = match current {
            Some(worker) => {
                worker.objects.forget_unused();
                worker
            }
            None => {
                self.generation += 1;
                self.refs = RefTable::new(self.generation, REF_TABLE_CAPACITY);
                Worker::connect(session_bus, a11y_bus, self.windows.clone(), self.startup_time)?
            }
        };
        let worker: &Worker = self.worker.insert(worker);
        Ok((worker, &mut self.refs))
    }
}

fn millis(value: i64) -> Duration {
    Duration::from_millis(u64::try_from(value).unwrap_or(0))
}

async fn with_heartbeat<T>(work: impl Future<Output = T>, heartbeat: &mut dyn FnMut()) -> T {
    let mut work = pin!(work);
    loop {
        if let Ok(result) = timeout(HEARTBEAT, work.as_mut()).await {
            return result;
        }
        heartbeat();
    }
}

/// Identity of the session's AT-SPI bus; empty when it cannot be read.
///
/// Apps reach the accessibility bus through `AT_SPI_BUS_ADDRESS` when it is set, else through
/// `org.a11y.Bus.GetAddress` on the session bus. The reply embeds the bus's guid, so it changes
/// when the a11y bus restarts even though its socket path stays the same. A connection to the old
/// one would never see the new applications, so this is probed on every request.
fn a11y_bus_address(env: &SessionEnv) -> String {
    if let Some(explicit) = env.vars.get(OsStr::new("AT_SPI_BUS_ADDRESS"))
        && !explicit.is_empty()
    {
        return explicit.to_string_lossy().into_owned();
    }
    let session_bus = env.dbus_address();
    if session_bus.is_empty() {
        return String::new();
    }
    Bus::connect(session_bus, ADDRESS_TIMEOUT)
        .and_then(|bus| {
            bus.call(
                "org.a11y.Bus",
                "/org/a11y/bus",
                "org.a11y.Bus",
                "GetAddress",
                &(),
                ADDRESS_TIMEOUT,
            )
        })
        .ok()
        .and_then(|reply| reply.body().deserialize::<String>().ok())
        .unwrap_or_default()
}

// ── Locator matching ─────────────────────────────────────────────────────

/// Reject unknown state nicks.
fn validate_state_nicks(states: &[String]) -> Result<()> {
    let Some(unknown) = states.iter().find(|state| !STATES.contains(&state.as_str())) else {
        return Ok(());
    };
    let mut names = STATES;
    names.sort_unstable();
    let hint = close_match(&unknown.to_lowercase().replace('_', "-"), &names)
        .map(|name| format!(" Did you mean {}?", repr_str(name)))
        .unwrap_or_default();
    Err(Error::runtime(format!(
        "Unknown AT-SPI state nick {}.{hint} State nicks are case-sensitive. \
         Valid state nicks: {}.",
        repr_str(unknown),
        names.join(", ")
    )))
}

/// A [`Locator`] prepared for matching. Empty values match everything.
struct Criteria {
    app: String,
    query: String,
    role: String,
    states: Vec<String>,
    mode: MatchMode,
    /// Only in spoken mode.
    spoken: Option<SpokenNameKey>,
}

impl Criteria {
    fn new(locator: &Locator) -> Result<Self> {
        let states = locator.states.clone().unwrap_or_default();
        validate_state_nicks(&states)?;
        let query = locator.query.as_deref().unwrap_or_default();
        let lower = |field: &Option<String>| field.as_deref().unwrap_or_default().to_lowercase();
        Ok(Self {
            app: lower(&locator.app),
            query: match locator.r#match {
                MatchMode::Exact => collapse_whitespace(&casefold(query)),
                _ => query.to_lowercase(),
            },
            role: lower(&locator.role),
            states,
            mode: locator.r#match,
            spoken: (locator.r#match == MatchMode::Spoken).then(|| normalize_spoken_name(query)),
        })
    }

    /// Whether to search an application; one whose name was never read may be the one meant.
    fn in_scope(&self, app: Option<&str>) -> bool {
        app.is_none_or(|name| self.matches_app(name))
    }

    /// Application-name substring, case-insensitive.
    fn matches_app(&self, name: &str) -> bool {
        name.to_lowercase().contains(&self.app)
    }

    /// Role is exact; query is substring text or an exact/spoken accessible name.
    fn matches_text(&self, name: &str, role: &str, description: &str) -> bool {
        self.matches_role(role) && self.matches_query(name, role, description)
    }

    fn matches_role(&self, role: &str) -> bool {
        self.role.is_empty() || role.to_lowercase() == self.role
    }

    fn matches_query(&self, name: &str, role: &str, description: &str) -> bool {
        if self.query.is_empty() {
            return true;
        }
        if self.mode == MatchMode::Exact {
            return collapse_whitespace(&casefold(name)) == self.query;
        }
        if let Some(spoken) = &self.spoken {
            return spoken_name_matches(spoken, &normalize_spoken_name(name));
        }
        [name, role, description].iter().any(|text| text.to_lowercase().contains(&self.query))
    }

    fn matches_states(&self, states: &[String]) -> bool {
        self.states.iter().all(|state| states.contains(state))
    }
}

// ── Ref table ────────────────────────────────────────────────────────────

/// What a ref names: the element and what is needed to re-read it in place.
#[derive(Clone)]
struct RefEntry {
    node: Node,
    /// Role at mint time; a changed role makes the ref stale.
    role: String,
    app: String,
    depth: i64,
    application: Node,
    /// The depth-1 ancestor (itself at depth 1), from which the live window mapping is recomputed;
    /// `None` for an application node.
    toplevel: Option<Node>,
}

/// LRU map from refs to the elements they name.
///
/// `n` increases for the life of the table, so minting the same element again yields a new ref.
/// Resolving a ref makes it the most recently used.
struct RefTable {
    generation: u64,
    capacity: usize,
    minted: u64,
    /// Counts uses; orders `by_use`.
    clock: u64,
    entries: HashMap<String, (u64, RefEntry)>,
    by_use: BTreeMap<u64, String>,
}

fn check_generation(reference: &str, generation: u64) -> Result<()> {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let parsed = reference
        .strip_prefix('e')
        .and_then(|rest| rest.split_once('.'))
        .filter(|(generation, n)| digits(generation) && digits(n));
    let Some((minted, _)) = parsed else {
        return Err(Error::invalid(format!(
            "Malformed ref {}: refs look like e<generation>.<n>, as element_query returns \
             them.\nRe-run element_query and copy a ref.",
            repr_str(reference)
        )));
    };
    if minted.parse() != Ok(generation) {
        return Err(Error::runtime(format!(
            "Stale ref {reference} (AT-SPI worker restarted); re-run element_query."
        )));
    }
    Ok(())
}

impl RefTable {
    fn new(generation: u64, capacity: usize) -> Self {
        Self {
            generation,
            capacity,
            minted: 0,
            clock: 0,
            entries: HashMap::new(),
            by_use: BTreeMap::new(),
        }
    }

    fn mint(&mut self, entry: RefEntry) -> String {
        self.minted += 1;
        self.clock += 1;
        let reference = format!("e{}.{}", self.generation, self.minted);
        self.entries.insert(reference.clone(), (self.clock, entry));
        self.by_use.insert(self.clock, reference.clone());
        if self.entries.len() > self.capacity
            && let Some((_, evicted)) = self.by_use.pop_first()
        {
            self.entries.remove(&evicted);
        }
        reference
    }

    fn mint_all(&mut self, found: Vec<Found>) -> Vec<UIElement> {
        found
            .into_iter()
            .map(|Found { mut element, entry, .. }| {
                element.r#ref = self.mint(entry);
                element
            })
            .collect()
    }

    /// The entry `reference` names, now most recently used, or why it is stale.
    fn resolve(&mut self, reference: &str) -> Result<RefEntry, String> {
        check_generation(reference, self.generation).map_err(|error| error.to_string())?;
        let Some((used, entry)) = self.entries.get_mut(reference) else {
            return Err(format!(
                "Stale ref {reference} (evicted from the ref table or never issued); \
                 re-run element_query."
            ));
        };
        self.clock += 1;
        if let Some(reference) = self.by_use.remove(used) {
            self.by_use.insert(self.clock, reference);
        }
        *used = self.clock;
        Ok(entry.clone())
    }
}

// ── The accessibility bus ────────────────────────────────────────────────

/// One application on the accessibility bus.
struct App {
    bus_name: String,
    /// Set once the application was asked to announce the objects it destroys.
    announces: OnceCell<()>,
    /// It left the bus.
    gone: AtomicBool,
    /// The `dead` flag of the object at each path, while something holds it.
    objects: Mutex<HashMap<Arc<str>, Weak<AtomicBool>>>,
    first_seen: Instant,
    /// When it last answered, in milliseconds after `first_seen`.
    last_reply_ms: AtomicU64,
    permits: Semaphore,
    /// Path of its application node, once the registry listed it.
    root: OnceLock<Arc<str>>,
    /// The last name read from it. The bus never reuses a unique name, so it is no other
    /// application's.
    name: Mutex<Option<String>>,
    // The rest describes the current poll only.
    /// `name` was read in this poll.
    named: AtomicBool,
    /// Elements of it are in scope.
    searched: AtomicBool,
    /// A call got no reply in time. Further calls fail at once: waiting for each would add up to
    /// more than a request may take.
    silent: AtomicBool,
}

impl App {
    fn new(bus_name: &str) -> Self {
        Self {
            bus_name: bus_name.to_owned(),
            announces: OnceCell::new(),
            gone: AtomicBool::new(false),
            objects: Mutex::default(),
            first_seen: Instant::now(),
            last_reply_ms: AtomicU64::new(0),
            permits: Semaphore::new(APP_CONCURRENCY),
            root: OnceLock::new(),
            name: Mutex::default(),
            named: AtomicBool::new(false),
            searched: AtomicBool::new(false),
            silent: AtomicBool::new(false),
        }
    }

    fn is_silent(&self) -> bool {
        self.silent.load(Ordering::Relaxed)
    }
}

/// One accessible object.
///
/// Equal nodes are the same object, which an equal path does not prove: an application may give
/// the path of a destroyed object to a new one.
#[derive(Clone)]
struct Node {
    app: Arc<App>,
    path: Arc<str>,
    /// Shared by every node of the object; set when the application destroyed it.
    dead: Arc<AtomicBool>,
}

impl Node {
    fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire) || self.app.gone.load(Ordering::Acquire)
    }
}

impl PartialEq for Node {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.dead, &other.dead)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The applications and objects in use, by bus name and path.
#[derive(Default)]
struct Objects {
    apps: Mutex<HashMap<String, Arc<App>>>,
}

impl Objects {
    fn node(&self, bus_name: &str, path: &str) -> Node {
        let app = {
            let mut apps = lock(&self.apps);
            match apps.get(bus_name) {
                Some(app) => app.clone(),
                None => {
                    let app = Arc::new(App::new(bus_name));
                    apps.insert(bus_name.to_owned(), app.clone());
                    app
                }
            }
        };
        let mut objects = lock(&app.objects);
        let known = objects
            .get_key_value(path)
            .and_then(|(path, dead)| Some((path.clone(), dead.upgrade()?)));
        let (path, dead) = known.unwrap_or_else(|| {
            let path: Arc<str> = path.into();
            let dead = Arc::new(AtomicBool::new(false));
            objects.insert(path.clone(), Arc::downgrade(&dead));
            (path, dead)
        });
        drop(objects);
        Node { app, path, dead }
    }

    /// Mark what a removal signal names as dead; a later object at the same path is another one.
    fn apply(&self, signal: &Message) {
        let header = signal.header();
        let body = signal.body();
        match header.member().map(|member| member.as_str()) {
            Some("RemoveAccessible") => {
                if let Ok((bus_name, path)) = body.deserialize::<(String, OwnedObjectPath)>() {
                    self.remove(&bus_name, path.as_str());
                }
            }
            Some("StateChanged") => {
                // The type of the later arguments differs between toolkits.
                if let Ok(arguments) = body.deserialize::<Structure<'_>>()
                    && let [Variant::Str(state), Variant::I32(set), ..] = arguments.fields()
                    && state.as_str() == "defunct"
                    && *set != 0
                    && let (Some(sender), Some(path)) = (header.sender(), header.path())
                {
                    self.remove(sender.as_str(), path.as_str());
                }
            }
            Some("NameOwnerChanged") => {
                if let Ok((name, _, owner)) = body.deserialize::<(String, String, String)>()
                    && owner.is_empty()
                {
                    self.remove_app(&name);
                }
            }
            _ => {}
        }
    }

    fn remove_app(&self, bus_name: &str) {
        if let Some(app) = lock(&self.apps).remove(bus_name) {
            app.gone.store(true, Ordering::Release);
        }
    }

    fn remove(&self, bus_name: &str, path: &str) {
        let Some(app) = lock(&self.apps).get(bus_name).cloned() else { return };
        let removed = lock(&app.objects).remove(path);
        if let Some(dead) = removed.and_then(|dead| dead.upgrade()) {
            dead.store(true, Ordering::Release);
        }
    }

    fn begin_poll(&self) {
        for app in lock(&self.apps).values() {
            for flag in [&app.named, &app.searched, &app.silent] {
                flag.store(false, Ordering::Relaxed);
            }
        }
    }

    /// The applications on the bus that `keep` selects, in the order they were met.
    fn select(&self, keep: impl Fn(&Arc<App>) -> bool) -> Vec<Arc<App>> {
        let mut apps: Vec<_> = lock(&self.apps).values().filter(|app| keep(app)).cloned().collect();
        apps.sort_by_key(|app| app.first_seen);
        apps
    }

    fn forget_unused(&self) {
        for app in lock(&self.apps).values() {
            lock(&app.objects).retain(|_, dead| dead.strong_count() > 0);
        }
    }
}

/// Apply removal signals as they arrive, also between requests: unread messages would block the
/// connection. A request is answered once every message received before it was applied.
async fn track_removals(
    mut messages: MessageStream,
    mut requests: mpsc::UnboundedReceiver<oneshot::Sender<()>>,
    objects: Arc<Objects>,
) {
    loop {
        tokio::select! {
            // In this order, so a request is only taken when no message is waiting.
            biased;
            message = messages.next() => match message {
                Some(Ok(message)) if message.message_type() == Type::Signal => {
                    objects.apply(&message);
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return,
            },
            request = requests.recv() => match request {
                // The requester may have timed out meanwhile.
                Some(applied) => { let _ = applied.send(()); }
                None => return,
            },
        }
    }
}

/// A failed call, displayed like the `GLib.Error` libatspi reports.
#[derive(Debug)]
enum CallError {
    /// No reply within our own limit: a busy application, about which nothing is known. The bus
    /// daemon's `NoReply` error is not this: it means the application exited during the call.
    Silent,
    Failed(String),
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Silent => NO_REPLY,
            Self::Failed(text) => text,
        };
        write!(f, "atspi_error: {text} (1)")
    }
}

/// One connection to an accessibility bus.
struct Worker {
    bus: Bus,
    session_bus: String,
    a11y_bus: String,
    objects: Arc<Objects>,
    /// Requests to [`track_removals`].
    removals: mpsc::UnboundedSender<oneshot::Sender<()>>,
    windows: WindowSource,
    /// How long an application may take to answer after it was first met.
    startup_time: Duration,
    /// End of the wait in progress: a starting application must not hold it up for longer.
    wait_deadline: Cell<Option<Instant>>,
    /// Elements that may still show a press, and until when.
    presses: RefCell<Vec<(Node, Instant)>>,
}

impl Worker {
    fn connect(
        session_bus: &str,
        a11y_bus: String,
        windows: WindowSource,
        startup_time: Duration,
    ) -> std::result::Result<Self, BusError> {
        if a11y_bus.is_empty() {
            // An empty address would select the session bus of the environment.
            return Err(BusError::Local(
                "Couldn't connect to accessibility bus. Is at-spi-bus-launcher running?".into(),
            ));
        }
        let bus = Bus::connect(&a11y_bus, CONNECT_TIMEOUT)?;
        let objects = Arc::new(Objects::default());
        let (removals, requests) = mpsc::unbounded_channel();
        bus.block_on(CONNECT_TIMEOUT, async {
            let messages = MessageStream::from(bus.connection());
            tokio::spawn(track_removals(messages, requests, objects.clone()));
            let dbus = "org.freedesktop.DBus";
            for rule in REMOVAL_SIGNALS {
                bus.connection()
                    .call_method(Some(dbus), "/org/freedesktop/DBus", Some(dbus), "AddMatch", &rule)
                    .await?;
            }
            Ok(())
        })?;
        Ok(Self {
            bus,
            session_bus: session_bus.to_owned(),
            a11y_bus,
            objects,
            removals,
            windows,
            startup_time,
            wait_deadline: Cell::new(None),
            presses: RefCell::default(),
        })
    }

    fn node(&self, bus_name: &str, path: &str) -> Node {
        self.objects.node(bus_name, path)
    }

    /// Wait until every removal signal received so far is applied.
    ///
    /// An application's signals arrive before its later replies, so after a reply this covers
    /// everything the application destroyed before it answered.
    async fn apply_removals(&self) {
        let (applied, done) = oneshot::channel();
        // Both fail only when the connection is lost, which fails the request by itself.
        if self.removals.send(applied).is_ok() {
            let _ = done.await;
        }
    }

    /// The name of an application, empty when it cannot be read. One that does not answer goes
    /// by its last known name; `None` when there is none.
    ///
    /// The first time this also makes the application announce the objects it destroys. ATK
    /// stays silent, and keeps answering for destroyed objects, until a client asks for its bus
    /// address; libatspi does so whenever it meets an application. The answer itself is of no
    /// use here, and not every toolkit has one.
    async fn app_name(&self, application: &Node) -> Option<String> {
        let announce = application.app.announces.get_or_init(|| async {
            let root = self.node(&application.app.bus_name, ROOT_PATH);
            let _: Result<String, CallError> =
                self.call(&root, APPLICATION, "GetApplicationBusAddress", &()).await;
        });
        let (_, name) = tokio::join!(announce, self.name(application));
        let app = &application.app;
        match name {
            Ok(name) => {
                app.named.store(true, Ordering::Relaxed);
                *lock(&app.name) = Some(name.clone());
                Some(name)
            }
            Err(CallError::Silent) => lock(&app.name).clone(),
            Err(CallError::Failed(_)) => Some(String::new()),
        }
    }

    /// Call one method of `node`.
    ///
    /// Applications answer one call at a time, so with several in flight libatspi's limit counts
    /// from the application's last answer: a slow one is not mistaken for a hung one.
    async fn call<T: serde::de::DeserializeOwned + zbus::Type>(
        &self,
        node: &Node,
        interface: &str,
        method: &str,
        body: &(impl serde::Serialize + DynamicType),
    ) -> Result<T, CallError> {
        let app = &*node.app;
        let _permit = app.permits.acquire().await;
        if app.is_silent() {
            return Err(CallError::Silent);
        }
        let limit = CALL_TIMEOUT.max(self.startup_time.saturating_sub(app.first_seen.elapsed()));
        // Only the limit of one call may outlast the wait, counted from the last answer too.
        let due = |from: Instant| match self.wait_deadline.get() {
            Some(wait_deadline) => (from + limit).min(wait_deadline).max(from + CALL_TIMEOUT),
            None => from + limit,
        };
        let mut call = pin!(self.bus.connection().call_method(
            Some(app.bus_name.as_str()),
            &*node.path,
            Some(interface),
            method,
            body,
        ));
        let mut deadline = due(Instant::now());
        let reply = loop {
            if let Ok(reply) = timeout_at(deadline, call.as_mut()).await {
                break reply;
            }
            let last_reply = Duration::from_millis(app.last_reply_ms.load(Ordering::Relaxed));
            let extended = due(app.first_seen + last_reply);
            if extended <= deadline {
                app.silent.store(true, Ordering::Relaxed);
                return Err(CallError::Silent);
            }
            deadline = extended;
        };
        let answered = u64::try_from(app.first_seen.elapsed().as_millis()).unwrap_or(u64::MAX);
        app.last_reply_ms.store(answered, Ordering::Relaxed);
        if let Err(zbus::Error::FDO(error)) = &reply
            && matches!(**error, zbus::fdo::Error::ServiceUnknown(_))
        {
            self.check_exit(app).await;
        }
        let reply = reply.map_err(|error| {
            CallError::Failed(match error {
                zbus::Error::MethodError(_, message, _) => message.unwrap_or_default(),
                zbus::Error::FDO(error) => error.description().unwrap_or_default().to_owned(),
                other => other.to_string(),
            })
        })?;
        let body = reply.body();
        body.deserialize().map_err(|error| CallError::Failed(error.to_string()))
    }

    /// Forget `app` if it left the bus. One the registry still listed after its removal signal was
    /// applied gets no other. The error of a call is no proof: an application can send the same.
    async fn check_exit(&self, app: &App) {
        let dbus = "org.freedesktop.DBus";
        let name = app.bus_name.as_str();
        let owned = self
            .bus
            .connection()
            .call_method(Some(dbus), "/org/freedesktop/DBus", Some(dbus), "NameHasOwner", &name)
            .await
            .and_then(|reply| reply.body().deserialize::<bool>());
        if matches!(owned, Ok(false)) {
            app.gone.store(true, Ordering::Release);
            self.objects.remove_app(name);
        }
    }

    async fn property<T>(&self, node: &Node, interface: &str, name: &str) -> Result<T, CallError>
    where
        T: TryFrom<OwnedVariant>,
        T::Error: fmt::Display,
    {
        let value: OwnedVariant =
            self.call(node, "org.freedesktop.DBus.Properties", "Get", &(interface, name)).await?;
        T::try_from(value).map_err(|error| CallError::Failed(error.to_string()))
    }

    async fn name(&self, node: &Node) -> Result<String, CallError> {
        self.property(node, ACCESSIBLE, "Name").await
    }

    /// `atspi_accessible_get_role_name()`, or `unknown` when it is empty.
    async fn role(&self, node: &Node) -> Result<String, CallError> {
        let role: u32 = self.call(node, ACCESSIBLE, "GetRole", &()).await?;
        let role = role as usize;
        if role != ROLE_EXTENDED
            && let Some(name) = ROLES.get(role)
        {
            return Ok((*name).to_owned());
        }
        let name: String = self.call(node, ACCESSIBLE, "GetRoleName", &()).await?;
        Ok(if name.is_empty() { "unknown".to_owned() } else { name })
    }

    async fn states(&self, node: &Node) -> Result<Vec<String>, CallError> {
        let words: Vec<u32> = self.call(node, ACCESSIBLE, "GetState", &()).await?;
        Ok(state_nicks(&words))
    }

    async fn interfaces(&self, node: &Node) -> Result<Vec<String>, CallError> {
        self.call(node, ACCESSIBLE, "GetInterfaces", &()).await
    }

    async fn child_count(&self, node: &Node) -> Result<i32, CallError> {
        self.property(node, ACCESSIBLE, "ChildCount").await
    }

    async fn child(&self, node: &Node, index: i32) -> Result<Option<Node>, CallError> {
        let (bus_name, path): (String, OwnedObjectPath) =
            self.call(node, ACCESSIBLE, "GetChildAtIndex", &index).await?;
        Ok((path.as_str() != NULL_PATH).then(|| self.node(&bus_name, path.as_str())))
    }

    /// The children of `node` in order; `None` is a child the application reports as missing.
    async fn children(&self, node: &Node, count: i32) -> Vec<Result<Option<Node>, CallError>> {
        stream::iter(0..count)
            .map(|index| self.child(node, index))
            .buffered(APP_CONCURRENCY)
            .collect()
            .await
    }

    /// Window-local extents of an element with a Component interface.
    async fn extents(&self, node: &Node) -> Option<[i64; 4]> {
        let (x, y, width, height): (i32, i32, i32, i32) =
            self.call(node, COMPONENT, "GetExtents", &COORD_WINDOW).await.ok()?;
        Some([x, y, width, height].map(i64::from))
    }

    /// The raw action names by index; the outer error is a failure to count them.
    async fn action_names(&self, node: &Node) -> Result<Vec<Result<String, CallError>>, CallError> {
        let count: i32 = self.property(node, ACTION, "NActions").await?;
        Ok(stream::iter(0..count)
            .map(async |index| self.call(node, ACTION, "GetName", &index).await)
            .buffered(APP_CONCURRENCY)
            .collect()
            .await)
    }

    async fn text(&self, node: &Node) -> Option<String> {
        let count: i32 = self.property(node, TEXT, "CharacterCount").await.ok()?;
        if count == 0 {
            return None;
        }
        let range = (0_i32, count.min(MAX_TEXT_CHARS));
        let mut text: String = self.call(node, TEXT, "GetText", &range).await.ok()?;
        if count > MAX_TEXT_CHARS {
            text.push('…');
        }
        Some(text)
    }

    async fn pid(&self, app: &Node) -> Option<i64> {
        let bus = self.node("org.freedesktop.DBus", "/org/freedesktop/DBus");
        let name = app.app.bus_name.as_str();
        let pid: u32 = self
            .call(&bus, "org.freedesktop.DBus", "GetConnectionUnixProcessID", &name)
            .await
            .ok()?;
        (pid > 0).then_some(i64::from(pid))
    }

    /// The process name behind an application, or empty.
    async fn process_name(&self, app: &Node) -> String {
        let Some(pid) = self.pid(app).await else { return String::new() };
        let name = std::fs::read_to_string(format!("{PROC}/{pid}/comm")).unwrap_or_default();
        name.trim().to_owned()
    }

    /// Snapshot every KWin window; `None` when KWin did not answer.
    async fn kwin_windows(&self) -> Option<Vec<KWinWindow>> {
        // The KWin client blocks on a runtime of its own, which this thread's runtime forbids.
        let (sender, receiver) = oneshot::channel();
        let (windows, address) = (self.windows.clone(), self.session_bus.clone());
        // Without a thread the sender is dropped, which reads as no answer.
        let _ = std::thread::Builder::new().spawn(move || {
            // Nobody listens any more when the query outlived its timeout.
            let _ = sender.send(windows(&address));
        });
        timeout(KWIN_TIMEOUT, receiver).await.ok()?.ok()?
    }
}

/// The nicks of the active states of an AT-SPI state set, in bit order.
fn state_nicks(words: &[u32]) -> Vec<String> {
    let &[low, high] = words else { return Vec::new() };
    let bits = (u64::from(high) << 32) | u64::from(low);
    let active = STATES.iter().enumerate().filter(|(bit, _)| bits & (1_u64 << *bit) != 0);
    active.map(|(_, nick)| (*nick).to_owned()).collect()
}

/// Read a subtree with many calls in flight and return `visit`'s data in pre-order.
///
/// `visit` reads one node at a depth and returns its data and the children to descend into.
async fn read_tree<T, F>(root: Node, depth: i64, visit: impl Fn(Node, i64) -> F) -> Vec<T>
where
    F: Future<Output = (T, Vec<Node>)>,
{
    let start = |slot: usize, node: Node, depth: i64| {
        let read = visit(node, depth);
        async move { (slot, depth, read.await) }
    };
    // Slots are in discovery order, where the children of one node are adjacent.
    let mut slots: Vec<(Option<T>, Range<usize>)> = vec![(None, 0..0)];
    let mut reads = FuturesUnordered::new();
    reads.push(start(0, root, depth));
    while let Some((slot, depth, (data, children))) = reads.next().await {
        let first = slots.len();
        for child in children {
            reads.push(start(slots.len(), child, depth + 1));
            slots.push((None, 0..0));
        }
        slots[slot] = (Some(data), first..slots.len());
    }
    let mut ordered = Vec::with_capacity(slots.len());
    let mut pending = vec![0];
    while let Some(slot) = pending.pop() {
        let (data, children) = &mut slots[slot];
        ordered.extend(data.take());
        pending.extend(children.clone().rev());
    }
    ordered
}

// ── query / wait: the lenient filtered walk ──────────────────────────────

/// What matching needs to know about an element.
struct Basics {
    role: String,
    name: String,
    description: String,
    states: Vec<String>,
    child_count: i32,
}

/// One element a walk selected and the entry its ref will name.
struct Found {
    /// Without a rect until [`Found::place`]; without a ref until it is minted.
    element: UIElement,
    /// Window-local.
    extents: Option<[i64; 4]>,
    /// Index of its top-level in its application's mappings; `None` for an application node.
    toplevel: Option<usize>,
    entry: RefEntry,
}

/// What a walk notes besides its matches.
#[derive(Default)]
struct Survey {
    /// Roles of the elements that match every other field of a locator, with their number.
    other_roles: BTreeMap<String, usize>,
    /// Nodes at the depth limit that have children.
    unsearched: i64,
}

/// The outcome of one walk.
struct Walk {
    found: Vec<Found>,
    survey: Survey,
    max_depth: i64,
    unanswered: Vec<UnansweredApp>,
    registry_silent: bool,
}

impl Walk {
    /// Whether everything in scope answered, so that an element not found is not there.
    fn is_complete(&self) -> bool {
        !self.registry_silent && !self.unanswered.iter().any(|app| app.in_scope)
    }

    fn reading(self, refs: &mut RefTable, locator: &Locator) -> Reading {
        let Survey { other_roles, unsearched } = self.survey;
        let mut warnings = Vec::new();
        if self.registry_silent {
            warnings.push(
                "The accessibility registry did not answer; applications may be missing, not gone."
                    .to_owned(),
            );
        }
        if self.found.is_empty() && !other_roles.is_empty() {
            warnings.push(role_warning(locator, other_roles));
        }
        Reading {
            elements: refs.mint_all(self.found),
            warnings,
            unanswered: self.unanswered,
            depth_limit: (unsearched > 0).then_some(DepthLimit {
                max_depth: self.max_depth,
                unsearched_subtrees: unsearched,
            }),
        }
    }
}

/// Says which roles the elements have that only the role of `locator` excluded.
fn role_warning(locator: &Locator, roles: BTreeMap<String, usize>) -> String {
    let role = repr_str(locator.role.as_deref().unwrap_or_default());
    let others = Locator { role: None, ..locator.clone() };
    let mut roles: Vec<_> = roles.into_iter().collect();
    roles.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    let more = roles.len().saturating_sub(MAX_WARNED_ROLES);
    let listed: Vec<_> = roles
        .iter()
        .take(MAX_WARNED_ROLES)
        .map(|(role, count)| format!("{} ({count})", bare_field(role)))
        .collect();
    let listed = listed.join(", ");
    let more = if more > 0 { format!(" and {more} more") } else { String::new() };
    if others.is_empty() {
        format!("No searched element has role {role}; the roles present are {listed}{more}.")
    } else {
        format!(
            "No searched element that matches {} has role {role}; those that match have \
             {listed}{more}.",
            others.describe()
        )
    }
}

/// The application a subtree belongs to and what is searched in it.
struct Scope<'a> {
    application: &'a Node,
    app: &'a str,
    criteria: &'a Criteria,
    survey: &'a RefCell<Survey>,
}

struct AppWalk<'w> {
    windows: AppWindows<'w>,
    found: Vec<Found>,
}

impl Worker {
    /// One filtered pre-order walk from the application nodes (depth 0).
    ///
    /// Elements deeper than `max_depth` are not visited (`<= 0`: application nodes only).
    /// Non-matching elements are hidden but their children are still searched. A node that cannot
    /// be read is skipped with its subtree; applications without children are included. An
    /// application that stops answering ends its part of the walk.
    async fn walk(&self, criteria: &Criteria, max_depth: i64) -> Walk {
        self.objects.begin_poll();
        let max_depth = max_depth.max(0);
        let survey = RefCell::default();
        let before = self.kwin_windows().await;
        let walks = self
            .applications()
            .await
            .into_iter()
            .filter_map(|app| app.ok().flatten())
            .map(|app| self.walk_app(app, criteria, max_depth, before.as_deref(), &survey));
        let mut walks: Vec<AppWalk> = join_all(walks).await.into_iter().flatten().collect();

        if let Some(before) = &before {
            let after = self.kwin_windows().await;
            for walk in &mut walks {
                walk.windows.settle(Path::new(PROC), before, after.as_deref());
            }
        }
        let mut all = Vec::new();
        for AppWalk { windows, mut found } in walks {
            for found in &mut found {
                match found.toplevel {
                    Some(index) => found.place(&windows.mappings[index]),
                    None => found.place(&Mapping::failed("not-a-window")),
                }
            }
            all.append(&mut found);
        }
        Walk {
            found: all,
            survey: survey.into_inner(),
            max_depth,
            unanswered: self.unanswered().await,
            registry_silent: self.node(REGISTRY, ROOT_PATH).app.is_silent(),
        }
    }

    /// The children of the desktop, then the applications it no longer lists although they are
    /// still on the bus: the registry drops one that has not answered it for a while, and does
    /// not list it again once it recovers.
    async fn applications(&self) -> Vec<Result<Option<Node>, CallError>> {
        let desktop = self.node(REGISTRY, ROOT_PATH);
        let mut apps: Vec<_> = match self.child_count(&desktop).await {
            Ok(count) => self
                .children(&desktop, count)
                .await
                .into_iter()
                .map(|app| app.map_err(unreadable("desktop child")))
                .collect(),
            Err(error) => vec![Err(unreadable("desktop child count")(error))],
        };
        let listed: Vec<Node> = apps.iter().filter_map(|app| app.as_ref().ok()?.clone()).collect();
        for Node { app, path, .. } in &listed {
            let _ = app.root.set(path.clone());
        }
        // An application that exited is not on the bus any more.
        self.apply_removals().await;
        let dropped = self.objects.select(|app| {
            app.root.get().is_some() && !listed.iter().any(|node| Arc::ptr_eq(&node.app, app))
        });
        for app in dropped {
            if let Some(root) = app.root.get() {
                apps.push(Ok(Some(self.node(&app.bus_name, root))));
            }
        }
        apps
    }

    /// The applications that did not answer in this poll.
    async fn unanswered(&self) -> Vec<UnansweredApp> {
        let silent = self.objects.select(|app| {
            app.is_silent() && ![REGISTRY, "org.freedesktop.DBus"].contains(&&*app.bus_name)
        });
        let mut unanswered = Vec::with_capacity(silent.len());
        for app in silent {
            let name = lock(&app.name).clone();
            unanswered.push(UnansweredApp {
                name_source: match name {
                    Some(_) if app.named.load(Ordering::Relaxed) => NameSource::Current,
                    Some(_) => NameSource::LastKnown,
                    None => NameSource::Unknown,
                },
                app: name,
                pid: self.pid(&self.node(&app.bus_name, ROOT_PATH)).await,
                in_scope: app.searched.load(Ordering::Relaxed),
            });
        }
        unanswered
    }

    async fn walk_app<'w>(
        &self,
        application: Node,
        criteria: &Criteria,
        max_depth: i64,
        kwin: Option<&'w [KWinWindow]>,
        survey: &RefCell<Survey>,
    ) -> Option<AppWalk<'w>> {
        let app = self.app_name(&application).await;
        if !criteria.in_scope(app.as_deref()) {
            return None;
        }
        application.app.searched.store(true, Ordering::Relaxed);
        let app = app.unwrap_or_default();
        let basics = self.basics(&application).await?;
        let has_children = basics.child_count > 0;
        let scope = &Scope { application: &application, app: &app, criteria, survey };
        let mut found = Vec::new();
        found.extend(self.found(scope, None, &application, 0, basics).await);
        if max_depth < 1 {
            survey.borrow_mut().unsearched += i64::from(has_children);
            return Some(AppWalk { windows: AppWindows::default(), found });
        }
        let windows = self.app_windows(&application, kwin).await;
        let subtrees = windows.toplevels.iter().enumerate().filter_map(|(index, toplevel)| {
            let toplevel = toplevel.as_ref()?;
            Some(read_tree(toplevel.clone(), 1, move |node, depth| {
                self.visit(scope, max_depth, (index, toplevel), node, depth)
            }))
        });
        found.extend(join_all(subtrees).await.into_iter().flatten().flatten());
        Some(AppWalk { windows, found })
    }

    async fn visit(
        &self,
        scope: &Scope<'_>,
        max_depth: i64,
        toplevel: (usize, &Node),
        node: Node,
        depth: i64,
    ) -> (Option<Found>, Vec<Node>) {
        // An embedded part, such as web content, can be of another process than its parent.
        node.app.searched.store(true, Ordering::Relaxed);
        let Some(basics) = self.basics(&node).await else { return (None, Vec::new()) };
        let count = if depth < max_depth {
            basics.child_count
        } else {
            scope.survey.borrow_mut().unsearched += i64::from(basics.child_count > 0);
            0
        };
        let (children, found) = tokio::join!(
            self.children(&node, count),
            self.found(scope, Some(toplevel), &node, depth, basics),
        );
        (found, children.into_iter().filter_map(|child| child.ok().flatten()).collect())
    }

    /// `None` when the element cannot be read. Like libatspi, only an unreadable role says so:
    /// failing properties read as empty and an unreadable state set as `defunct`. A property
    /// that got no reply says nothing, so neither does the element.
    async fn basics(&self, node: &Node) -> Option<Basics> {
        fn answered<T>(read: Result<T, CallError>, failed: T) -> Option<T> {
            match read {
                Ok(value) => Some(value),
                Err(CallError::Failed(_)) => Some(failed),
                Err(CallError::Silent) => None,
            }
        }
        let (role, name, description, states, child_count) = tokio::join!(
            self.role(node),
            self.name(node),
            self.property::<String>(node, ACCESSIBLE, "Description"),
            self.states(node),
            self.child_count(node),
        );
        Some(Basics {
            role: role.ok()?,
            name: answered(name, String::new())?,
            description: answered(description, String::new())?,
            states: answered(states, vec!["defunct".to_owned()])?,
            child_count: answered(child_count, -1)?,
        })
    }

    /// The element when it matches; the rest of its data is only read then.
    async fn found(
        &self,
        scope: &Scope<'_>,
        toplevel: Option<(usize, &Node)>,
        node: &Node,
        depth: i64,
        basics: Basics,
    ) -> Option<Found> {
        let Basics { role, name, description, states, .. } = &basics;
        if !scope.criteria.matches_query(name, role, description)
            || !scope.criteria.matches_states(states)
        {
            return None;
        }
        if !scope.criteria.matches_role(role) {
            *scope.survey.borrow_mut().other_roles.entry(role.clone()).or_default() += 1;
            return None;
        }
        let entry = RefEntry {
            node: node.clone(),
            role: role.clone(),
            app: scope.app.to_owned(),
            depth,
            application: scope.application.clone(),
            toplevel: toplevel.map(|(_, node)| node.clone()),
        };
        let mut found = self.read_details(entry, basics).await;
        found.toplevel = toplevel.map(|(index, _)| index);
        Some(found)
    }

    async fn read_details(&self, entry: RefEntry, basics: Basics) -> Found {
        let node = &entry.node;
        let interfaces = self.interfaces(node).await.unwrap_or_default();
        let has = |interface: &str| interfaces.iter().any(|name| name == interface);
        let (extents, actions, text, (value, value_max)) = tokio::join!(
            async { if has(COMPONENT) { self.extents(node).await } else { None } },
            async {
                if !has(ACTION) {
                    return Vec::new();
                }
                let names = self.action_names(node).await.unwrap_or_default();
                let readable = names.into_iter().map_while(|name| name.ok());
                readable.filter(|name| !name.is_empty()).collect()
            },
            // Editors and entries carry their content in the Text interface rather than in the
            // name, so without this their contents are invisible to callers.
            async { if has(TEXT) { self.text(node).await } else { None } },
            // Scrollbars and sliders keep their position in the Value interface; without it a
            // caller can see that a scrollbar exists but not where it sits.
            async {
                if !has(VALUE) {
                    return (None, None);
                }
                let (value, maximum) = tokio::join!(
                    self.property::<f64>(node, VALUE, "CurrentValue"),
                    self.property::<f64>(node, VALUE, "MaximumValue"),
                );
                let value = value.ok();
                (value, value.and(maximum.ok()))
            },
        );
        let element = UIElement {
            r#ref: String::new(),
            role: basics.role,
            name: basics.name,
            description: basics.description,
            states: basics.states,
            depth: entry.depth,
            app: entry.app.clone(),
            window_id: None,
            child_count: i64::from(basics.child_count),
            rect: None,
            unavailable: None,
            actions,
            text: text.unwrap_or_default(),
            value,
            value_max,
        };
        Found { element, extents, toplevel: None, entry }
    }

    /// Poll the walk; returns the last one, whether the wait was satisfied and the elapsed ms.
    ///
    /// Present matches that will have a position in a moment are re-polled for up to
    /// [`POSITION_SETTLE`], bounded by the timeout, and then returned as they are. That is so if
    /// KWin's window list changed during the walk, or if the application has not laid out the
    /// matches yet and none of them has a position.
    async fn wait(
        &self,
        criteria: &Criteria,
        max_depth: i64,
        until: WaitUntil,
        limit: Duration,
        interval: Duration,
    ) -> (Walk, bool, i64) {
        let start = Instant::now();
        let deadline = start + limit;
        self.wait_deadline.set(Some(deadline));
        let mut settle_deadline = None;
        loop {
            let walk = self.walk(criteria, max_depth).await;
            let now = Instant::now();
            let satisfied = match until {
                WaitUntil::Present => !walk.found.is_empty(),
                WaitUntil::Absent => walk.found.is_empty() && walk.is_complete(),
            };
            let settling = until == WaitUntil::Present && {
                let is =
                    |found: &Found, reason| found.element.unavailable.as_deref() == Some(reason);
                let shown =
                    |found: &Found| found.element.states.iter().any(|name| name == "showing");
                walk.found.iter().any(|found| is(found, "windows-changed"))
                    || (walk.found.iter().any(|found| is(found, "empty-extents") && shown(found))
                        && walk.found.iter().all(|found| found.element.rect.is_none()))
            };
            if satisfied && settling {
                // Typically a window that is still opening or a page that is loading: re-poll
                // briefly so the caller gets coordinates, then return what is there.
                let settle = *settle_deadline.get_or_insert(deadline.min(now + POSITION_SETTLE));
                if now < settle {
                    sleep(interval.min(settle - now)).await;
                    continue;
                }
            }
            if satisfied || now >= deadline {
                let elapsed = ((now - start).as_secs_f64() * 1000.0).round_ties_even();
                self.wait_deadline.set(None);
                return (walk, satisfied, elapsed as i64);
            }
            sleep(interval.min(deadline - now)).await;
        }
    }
}

// ── resolve: live data for minted refs ───────────────────────────────────

fn gone(reference: &str) -> String {
    format!("Stale ref {reference} (element no longer exists); re-run element_query.")
}

/// Why the element `reference` names could not be read.
fn lost(reference: &str, node: &Node) -> String {
    if node.app.is_silent() && !node.is_dead() {
        format!(
            "Ref {reference} did not answer: its application is busy, and the element may still \
             exist.\nRetry with the same ref when the application is idle."
        )
    } else {
        gone(reference)
    }
}

impl Worker {
    /// Re-read every ref's element with its live rect and window mapping, or say why it is stale.
    ///
    /// A changed name is tolerated, a changed role is not. Every application involved is mapped
    /// once against one KWin window snapshot, with the same stability check as a walk.
    async fn resolve(&self, table: &mut RefTable, refs: &[String]) -> Vec<Result<Found, String>> {
        self.objects.begin_poll();
        let before = self.kwin_windows().await;
        let entries: Vec<_> = refs.iter().map(|reference| table.resolve(reference)).collect();
        let reads = refs.iter().zip(entries).map(async |(reference, entry)| {
            let entry = entry?;
            let basics = self.basics(&entry.node).await;
            self.apply_removals().await;
            let basics = basics
                .filter(|basics| !basics.states.iter().any(|state| state == "defunct"))
                .filter(|_| !entry.node.is_dead())
                .ok_or_else(|| lost(reference, &entry.node))?;
            if basics.role != entry.role {
                return Err(format!(
                    "Stale ref {reference} (role changed from {} to {}); \
                     re-run element_query.",
                    repr_str(&entry.role),
                    repr_str(&basics.role)
                ));
            }
            let mut found = self.read_details(entry, basics).await;
            found.element.r#ref.clone_from(reference);
            Ok(found)
        });
        let mut results: Vec<Result<Found, String>> = join_all(reads).await;

        let mut apps: Vec<Node> = Vec::new();
        for found in results.iter().flatten() {
            if found.entry.toplevel.is_some() && !apps.contains(&found.entry.application) {
                apps.push(found.entry.application.clone());
            }
        }
        let windows = apps.iter().map(|app| self.app_windows(app, before.as_deref()));
        let mut windows = join_all(windows).await;
        if let Some(before) = &before {
            let after = self.kwin_windows().await;
            for windows in &mut windows {
                windows.settle(Path::new(PROC), before, after.as_deref());
            }
        }
        for found in results.iter_mut().flatten() {
            let Some(toplevel) = &found.entry.toplevel else {
                found.place(&Mapping::failed("not-a-window"));
                continue;
            };
            let mapping = apps
                .iter()
                .position(|app| *app == found.entry.application)
                .map(|index| &windows[index])
                .and_then(|windows| windows.mapping(toplevel));
            // Without one the top-level is no longer one of its application's children.
            found.place(mapping.unwrap_or(&Mapping::failed("window-set-mismatch")));
        }
        // What went silent later has unread details, or a position that is not known.
        results
            .into_iter()
            .zip(refs)
            .map(|(result, reference)| {
                let found = result?;
                for node in [&found.entry.node, &found.entry.application] {
                    if node.app.is_silent() {
                        return Err(lost(reference, node));
                    }
                }
                Ok(found)
            })
            .collect()
    }
}

// ── action: invoke by ref or by strict locator ───────────────────────────

/// The element and the action index to invoke.
struct Target {
    found: Found,
    index: i32,
    action: String,
}

/// One (element, action) pair a strict search found.
struct Candidate {
    entry: RefEntry,
    name: String,
    action: String,
}

/// What a strict search reads from one element.
#[derive(Default)]
struct StrictNode {
    candidate: Option<Candidate>,
    /// Non-empty action names of a matching element.
    exposed: Vec<String>,
}

/// A read needed to evaluate every element in scope failed.
struct Incomplete {
    reason: String,
    /// Whose subtree could not be read completely; empty when unknown.
    application: String,
    /// `application` is the name `app=` compares, not that of the process.
    named: bool,
    /// It did not answer, as opposed to answering with an error.
    silent: bool,
}

impl Incomplete {
    /// Refusal text naming the incompletely read application and how to get around it.
    fn message(&self, app_filter: &str) -> String {
        let Self { reason, application, named, silent } = self;
        if application.is_empty() {
            let remedy = if *silent { ".\nRetry when it is idle." } else { "" };
            return format!("Incomplete discovery: {reason}{remedy}");
        }
        let remedy = if *silent {
            // It is in scope, or may be: only its answer can tell.
            let scope = if app_filter.is_empty() && *named {
                "Retry when it is idle, or set app= to the application you mean."
            } else {
                "Retry when it is idle."
            };
            scope.to_owned()
        } else if app_filter.is_empty() && *named {
            format!("Set app={} to scope the search.", repr_str(application))
        } else {
            // Already scoped: only a ref, which skips the search, gets past it.
            "Find the element with element_query, then act on its ref.".to_owned()
        };
        format!(
            "Incomplete discovery in application {}: {reason}.\n{remedy}",
            repr_str(application)
        )
    }
}

/// Names what an error reply kept from being read.
fn unreadable(what: &'static str) -> impl FnOnce(CallError) -> CallError {
    move |error| match error {
        CallError::Silent => CallError::Silent,
        CallError::Failed(_) => {
            let error = error.to_string();
            CallError::Failed(format!("could not read {what}: {}", prose_field(&error)))
        }
    }
}

fn exposed_text(actions: &[String]) -> String {
    if actions.is_empty() { "(none)".to_owned() } else { bare_list(actions) }
}

impl Worker {
    /// Remember that `action` was sent to `node`.
    fn pressed(&self, node: &Node, action: &str) {
        let press =
            [QT_PRESS, GTK_PRESS].into_iter().find(|(name, _)| action.eq_ignore_ascii_case(name));
        if let Some((_, time)) = press {
            self.presses.borrow_mut().push((node.clone(), Instant::now() + time));
        }
    }

    /// Wait until `node` has acted on its last press; returns whether that took a wait. Fails at
    /// once when the process is exiting.
    async fn finish_press(&self, node: &Node) -> Result<bool, String> {
        let end = {
            let mut presses = self.presses.borrow_mut();
            let now = Instant::now();
            presses.retain(|(_, end)| *end > now);
            presses.iter().find(|(pressed, _)| pressed == node).map(|(_, end)| *end)
        };
        let Some(end) = end else { return Ok(false) };
        tokio::select! {
            () = sleep_until(end) => Ok(true),
            () = aborted() => {
                Err("agent-kwin is shutting down; the action was not sent".to_owned())
            }
            () = progress::cancelled() => Err("Request cancelled".to_owned()),
        }
    }

    /// The live element and the first available action in the caller's priority order.
    async fn target_by_ref(
        &self,
        refs: &mut RefTable,
        reference: &str,
        actions: &[String],
    ) -> Result<Target, String> {
        // Before the reads, because the press may change the element.
        if let Ok(entry) = refs.resolve(reference) {
            self.finish_press(&entry.node).await?;
        }
        let resolved = self.resolve(refs, &[reference.to_owned()]).await.pop();
        let found = resolved.unwrap_or_else(|| Err(gone(reference)))?;
        let node = &found.entry.node;
        let interfaces = self.interfaces(node).await.map_err(|_| lost(reference, node))?;
        let mut names = Vec::new();
        if interfaces.iter().any(|name| name == ACTION) {
            for name in self.action_names(node).await.map_err(|_| lost(reference, node))? {
                names.push(name.map_err(|_| lost(reference, node))?);
            }
        }
        // The last check before the action is sent.
        self.apply_removals().await;
        if node.is_dead() {
            return Err(gone(reference));
        }
        for wanted in actions {
            let lower = wanted.to_lowercase();
            let index = names
                .iter()
                .position(|name| name == wanted)
                .or_else(|| names.iter().position(|name| name.to_lowercase() == lower));
            if let Some(index) = index
                && let Ok(number) = i32::try_from(index)
            {
                return Ok(Target { index: number, action: names.swap_remove(index), found });
            }
        }
        names.retain(|name| !name.is_empty());
        let missing = match actions {
            [action] => format!("no AT-SPI action {}", repr_str(action)),
            _ => format!("none of AT-SPI actions {}", repr_list(actions)),
        };
        Err(format!(
            "Element {reference} [{}] {} has {missing}; it exposes: {}.\n\
             Use one of those action names.",
            bare_field(&found.element.role),
            quoted_field(&found.element.name),
            exposed_text(&names)
        ))
    }

    /// The single (element, action) candidate of a strict search; refuse anything else.
    async fn target_by_locator(
        &self,
        refs: &mut RefTable,
        locator: &Locator,
        actions: &[String],
    ) -> Result<Target, String> {
        let criteria = Criteria::new(locator).map_err(|error| error.to_string())?;
        let (mut candidates, exposed) = loop {
            let found = self
                .strict_candidates(&criteria, actions)
                .await
                .map_err(|incomplete| incomplete.message(&criteria.app))?;
            // The press may change what matches, so search again after it.
            if let [only] = &found.0[..]
                && self.finish_press(&only.entry.node).await?
            {
                continue;
            }
            break found;
        };
        let description = locator.describe();
        if candidates.is_empty() {
            let wanted = match actions {
                [action] => format!("AT-SPI action {}", repr_str(action)),
                _ => format!("any AT-SPI action in {}", repr_list(actions)),
            };
            return Err(format!(
                "No element matching {description} exposes {wanted}. \
                 Matching elements expose: {}.\n\
                 Use one of those action names, or check the locator with element_query.",
                exposed_text(&exposed)
            ));
        }
        if candidates.len() == 1 {
            let Candidate { entry, action, .. } = candidates.remove(0);
            let reference = refs.mint(entry);
            return self.target_by_ref(refs, &reference, &[action]).await;
        }
        let count = candidates.len();
        let listed: Vec<String> = candidates
            .into_iter()
            .map(|Candidate { entry, name, .. }| {
                let (role, name) = (bare_field(&entry.role).into_owned(), quoted_field(&name));
                let app = bare_field(&entry.app).into_owned();
                format!("[{role}] {name} in {app} ({})", refs.mint(entry))
            })
            .collect();
        let expose = match actions {
            [action] => repr_str(action),
            _ => format!("an action in {}", repr_list(actions)),
        };
        Err(format!(
            "Refused ambiguous AT-SPI action: {count} elements matching {description} \
             expose {expose}: {}\n\
             Narrow the locator (role, states, app) or act on one ref.",
            listed.join("; ")
        ))
    }

    /// One preferred matching action per element, with fail-closed discovery, and every action
    /// name the matching elements expose.
    async fn strict_candidates(
        &self,
        criteria: &Criteria,
        actions: &[String],
    ) -> Result<(Vec<Candidate>, Vec<String>), Incomplete> {
        self.objects.begin_poll();
        let priorities: Vec<String> = actions.iter().map(|action| action.to_lowercase()).collect();
        let apps = self.applications().await.into_iter().map(async |app| match app {
            Ok(Some(app)) => self.strict_app(&app, criteria, &priorities).await,
            Ok(None) => Ok(Vec::new()),
            Err(error) => {
                let (reason, silent) = match error {
                    CallError::Silent => {
                        ("the accessibility registry did not answer".to_owned(), true)
                    }
                    CallError::Failed(reason) => (reason, false),
                };
                Err(Incomplete { reason, application: String::new(), named: false, silent })
            }
        });
        let mut candidates = Vec::new();
        let mut exposed: Vec<String> = Vec::new();
        // In desktop order, so the first failure is reported however the reads interleaved.
        for nodes in join_all(apps).await {
            for node in nodes? {
                candidates.extend(node.candidate);
                for action in node.exposed {
                    if !exposed.contains(&action) {
                        exposed.push(action);
                    }
                }
            }
        }
        Ok((candidates, exposed))
    }

    /// Every element of one application in pre-order; empty when the app filter excludes it.
    async fn strict_app(
        &self,
        application: &Node,
        criteria: &Criteria,
        priorities: &[String],
    ) -> Result<Vec<StrictNode>, Incomplete> {
        let app = self.app_name(application).await;
        if !criteria.in_scope(app.as_deref()) {
            return Ok(Vec::new());
        }
        let app = app.unwrap_or_default();
        let survey = RefCell::default();
        let scope = &Scope { application, app: &app, criteria, survey: &survey };
        let (root, toplevels) =
            self.strict_visit(scope, priorities, None, application.clone(), 0).await;
        let subtrees = toplevels.iter().map(|toplevel| {
            read_tree(toplevel.clone(), 1, move |node, depth| {
                self.strict_visit(scope, priorities, Some(toplevel), node, depth)
            })
        });
        let subtrees = join_all(subtrees).await;
        let nodes: Result<Vec<StrictNode>, CallError> =
            std::iter::once(root).chain(subtrees.into_iter().flatten()).collect();
        match nodes {
            Ok(nodes) => Ok(nodes),
            Err(error) => {
                self.apply_removals().await;
                if application.is_dead() {
                    // It exited, and its elements with it.
                    return Ok(Vec::new());
                }
                let (reason, silent) = match error {
                    CallError::Silent => ("the application did not answer".to_owned(), true),
                    CallError::Failed(reason) => (reason, false),
                };
                let named = !app.is_empty();
                let application = if named { app } else { self.process_name(application).await };
                Err(Incomplete { reason, application, named, silent })
            }
        }
    }

    async fn strict_visit(
        &self,
        scope: &Scope<'_>,
        priorities: &[String],
        toplevel: Option<&Node>,
        node: Node,
        depth: i64,
    ) -> (Result<StrictNode, CallError>, Vec<Node>) {
        match self.strict_node(scope, priorities, toplevel, node, depth).await {
            Ok((node, children)) => (Ok(node), children),
            Err(error) => (Err(error), Vec::new()),
        }
    }

    async fn strict_node(
        &self,
        scope: &Scope<'_>,
        priorities: &[String],
        toplevel: Option<&Node>,
        node: Node,
        depth: i64,
    ) -> Result<(StrictNode, Vec<Node>), CallError> {
        if depth > ACTION_SEARCH_MAX_DEPTH {
            return Err(CallError::Failed(format!(
                "accessibility subtree deeper than {ACTION_SEARCH_MAX_DEPTH} levels"
            )));
        }
        let (role, name, description, count) = tokio::join!(
            self.role(&node),
            self.name(&node),
            self.property::<String>(&node, ACCESSIBLE, "Description"),
            self.child_count(&node),
        );
        // The role first: of an application that does not answer, libatspi reports only that.
        let role = role.map_err(unreadable("element role"))?;
        let name = name.map_err(unreadable("element name"))?;
        let description = description.map_err(unreadable("element description"))?;

        let mut matched = scope.criteria.matches_text(&name, &role, &description);
        if matched && !scope.criteria.states.is_empty() {
            let states = self.states(&node).await.map_err(unreadable("element states"))?;
            matched = scope.criteria.matches_states(&states);
        }
        let mut result = StrictNode::default();
        // An element without an Action interface is not a candidate; every other failure to
        // enumerate its actions is a read fault.
        if matched
            && self
                .interfaces(&node)
                .await
                .map_err(unreadable("action interface"))?
                .iter()
                .any(|name| name == ACTION)
        {
            let names = self.action_names(&node).await.map_err(unreadable("action count"))?;
            for action in names {
                let action = action.map_err(unreadable("action name"))?;
                if !action.is_empty() {
                    result.exposed.push(action);
                }
            }
            let chosen = priorities.iter().find_map(|wanted| {
                result.exposed.iter().find(|action| action.to_lowercase() == *wanted)
            });
            result.candidate = chosen.map(|action| Candidate {
                entry: RefEntry {
                    node: node.clone(),
                    role,
                    app: scope.app.to_owned(),
                    depth,
                    application: scope.application.clone(),
                    // Children of the application node are top-levels themselves.
                    toplevel: toplevel.cloned(),
                },
                name,
                action: action.clone(),
            });
        }
        let count = count.map_err(unreadable("child count"))?;
        let mut children = Vec::new();
        for child in self.children(&node, count).await {
            children.extend(child.map_err(unreadable("child"))?);
        }
        Ok((result, children))
    }
}

// ── AT-SPI top-level → KWin window mapping ───────────────────────────────
//
// AT-SPI reports window-local coordinates; a Wayland client cannot know where the compositor
// placed it. KWin does know, so each AT-SPI top-level is matched to exactly one KWin window and
// the whole subtree is translated by the origin of the KWin rectangle it matched. Any uncertainty
// (the KWin query failing, no candidate, several candidates, a window set that changed mid-walk)
// fails closed: elements report "unavailable" with a reason instead of coordinates that would
// click the wrong place.
//
// AT-SPI's window-local origin is the client's surface origin. For most windows that is KWin's
// client geometry; a client-side decorated window (Chromium) draws its shadow inside the surface,
// so its top-level matches KWin's buffer geometry instead.

/// How one AT-SPI top-level maps to a KWin window.
#[derive(Debug)]
struct Mapping<'w> {
    window: Option<&'w KWinWindow>,
    /// Why the mapping failed, else empty.
    reason: &'static str,
    /// Translation from window-local to screen coordinates.
    offset: Option<(i64, i64)>,
}

impl Mapping<'_> {
    fn failed(reason: &'static str) -> Self {
        Self { window: None, reason, offset: None }
    }
}

/// The top-levels of one application, aligned with their mappings.
#[derive(Default)]
struct AppWindows<'w> {
    toplevels: Vec<Option<Node>>,
    mappings: Vec<Mapping<'w>>,
    /// The KWin window pids of the application.
    pids: BTreeSet<i64>,
}

/// What the matcher reads from one top-level.
struct Toplevel {
    name: String,
    extents: Option<[i64; 4]>,
}

impl Worker {
    /// Match every top-level of one application to a KWin window.
    async fn app_windows<'w>(&self, app: &Node, kwin: Option<&'w [KWinWindow]>) -> AppWindows<'w> {
        let (pid, count) = tokio::join!(self.pid(app), self.child_count(app));
        let children = self.children(app, count.unwrap_or(-1)).await;
        let toplevels: Vec<Option<Node>> =
            children.into_iter().map(|child| child.ok().flatten()).collect();
        let reads = toplevels.iter().map(async |toplevel| {
            let node = toplevel.as_ref()?;
            let (name, interfaces) = tokio::join!(self.name(node), self.interfaces(node));
            let has_extents = interfaces.is_ok_and(|names| names.iter().any(|n| n == COMPONENT));
            let extents = if has_extents { self.extents(node).await } else { None };
            Some(Toplevel { name: name.unwrap_or_default(), extents })
        });
        let (pids, mut mappings) =
            map_toplevels(Path::new(PROC), pid, &join_all(reads).await, kwin);
        if app.app.is_silent() {
            // An unread name would match any caption, and so perhaps the wrong window.
            for mapping in &mut mappings {
                *mapping = Mapping::failed(NOT_ANSWERING);
            }
        }
        AppWindows { toplevels, mappings, pids }
    }
}

impl<'w> AppWindows<'w> {
    fn mapping(&self, toplevel: &Node) -> Option<&Mapping<'w>> {
        let index = self.toplevels.iter().position(|node| node.as_ref() == Some(toplevel))?;
        self.mappings.get(index)
    }

    /// Unmap every top-level when the app's KWin windows changed since the `before` snapshot.
    ///
    /// The traversal takes a while; a window opening, closing or moving during it would otherwise
    /// translate elements against stale geometry. A Flatpak instance can gain a window owner
    /// meanwhile, so the owners are resolved again against the second snapshot.
    fn settle(&mut self, proc: &Path, before: &[KWinWindow], after: Option<&[KWinWindow]>) {
        let Some(after) = after else {
            // Cannot prove the snapshot was stable; fail closed for everything.
            for mapping in self.mappings.iter_mut().filter(|mapping| mapping.offset.is_some()) {
                *mapping = Mapping::failed("windows-changed");
            }
            return;
        };
        let mut owners = self.pids.clone();
        for pid in &self.pids {
            owners.extend(window_pids(proc, *pid, after));
        }
        if window_keys(before, &owners) != window_keys(after, &owners) {
            for mapping in &mut self.mappings {
                *mapping = Mapping::failed("windows-changed");
            }
        }
    }
}

impl Found {
    /// Turn window-local extents into screen coordinates, or mark them unavailable.
    ///
    /// Element-level problems win over mapping problems. An offset is usable only when the element
    /// is both visible and showing and its window is on the current virtual desktop and activity.
    fn place(&mut self, mapping: &Mapping<'_>) {
        let element = &mut self.element;
        element.window_id = mapping.window.map(|window| window.id.clone());
        let has_state = |nick: &str| element.states.iter().any(|state| state == nick);
        let placed = match (self.extents, mapping.window, mapping.offset) {
            (None, ..) if self.entry.node.app.is_silent() => Err(NOT_ANSWERING),
            (None, ..) => Err("no-extents"),
            (Some([_, _, width, height]), ..) if width <= 0 || height <= 0 => Err("empty-extents"),
            (Some(extents), Some(window), Some(offset)) => {
                let current = window.current_desktop.as_ref().filter(|id| !id.is_empty());
                if !has_state("showing") {
                    Err("not-showing")
                } else if !has_state("visible") {
                    Err("not-visible")
                } else if !window.on_current_activity {
                    Err("inactive-activity")
                } else if window.on_all_desktops {
                    Ok((extents, offset))
                } else if window.desktops.is_empty() {
                    Err("desktop-unavailable")
                } else {
                    match current {
                        None => Err("desktop-unavailable"),
                        Some(id) if !window.desktops.contains(id) => Err("inactive-desktop"),
                        Some(_) => Ok((extents, offset)),
                    }
                }
            }
            _ => Err(if mapping.reason.is_empty() { "unmapped" } else { mapping.reason }),
        };
        match placed {
            Ok(([x, y, width, height], (dx, dy))) => {
                element.rect = Some(Rect { x: x + dx, y: y + dy, width, height });
                element.unavailable = None;
            }
            Err(reason) => {
                element.rect = None;
                element.unavailable = Some(reason.to_owned());
            }
        }
    }
}

/// Match the top-levels of one application to KWin windows.
///
/// A child that vanished mid-walk, a top-level with several candidate windows, two top-levels
/// claiming the same KWin window, or a top-level only the caption check tells apart from a
/// same-size sibling unmaps the whole application: a partial mapping could silently click the
/// wrong window. A top-level that no KWin window matches is unmapped alone: it cannot take a
/// window from a sibling, and Chromium keeps hidden omnibox popups as AT-SPI top-levels that
/// report themselves showing.
fn map_toplevels<'w>(
    proc: &Path,
    pid: Option<i64>,
    toplevels: &[Option<Toplevel>],
    kwin: Option<&'w [KWinWindow]>,
) -> (BTreeSet<i64>, Vec<Mapping<'w>>) {
    let unmapped = |reason| toplevels.iter().map(|_| Mapping::failed(reason)).collect();
    let Some(pid) = pid else {
        return (BTreeSet::new(), unmapped("pid-unavailable"));
    };
    let Some(kwin) = kwin else {
        return (BTreeSet::from([pid]), unmapped("kwin-query-failed"));
    };
    if toplevels.iter().any(Option::is_none) {
        return (BTreeSet::from([pid]), unmapped("window-set-mismatch"));
    }

    let pids = window_pids(proc, pid, kwin);
    let mut poisoned = false;
    let mut claimed = BTreeSet::new();
    let mut mappings = Vec::with_capacity(toplevels.len());
    for toplevel in toplevels.iter().flatten() {
        let Some(extents) = toplevel.extents else {
            // No extents at all: nothing to translate, and nothing to match.
            mappings.push(Mapping::failed("no-extents"));
            continue;
        };
        let size = [extents[2], extents[3]];
        mappings.push(match match_toplevel(&pids, &toplevel.name, size, kwin) {
            Ok((window, origin)) => {
                poisoned |= !claimed.insert(window.id.as_str());
                Mapping {
                    window: Some(window),
                    reason: "",
                    offset: Some((origin[0] - extents[0], origin[1] - extents[1])),
                }
            }
            Err(reason) => {
                // A caption-only miss does not prove a top-level owns no window: an unnamed
                // sibling of the same size could still claim that window.
                poisoned |= reason == AMBIGUOUS
                    || !matches!(match_toplevel(&pids, "", size, kwin), Err(NO_KWIN_WINDOW));
                Mapping::failed(reason)
            }
        });
    }
    if poisoned {
        for mapping in mappings.iter_mut().filter(|mapping| mapping.window.is_some()) {
            *mapping = Mapping::failed("ambiguous-window-match");
        }
    }
    (pids, mappings)
}

const NO_KWIN_WINDOW: &str = "no-kwin-window";
const NOT_ANSWERING: &str = "not-answering";
const AMBIGUOUS: &str = "ambiguous";

/// Match one AT-SPI top-level to exactly one KWin window.
///
/// Returns the window and the screen origin of the KWin rectangle the window-local coordinates
/// start from, or the failure reason. No singleton shortcut: every candidate must survive the
/// caption and size checks even when it is the only window of the process. The size is compared
/// with both the client geometry and the buffer geometry, whose shadow margin a client-side
/// decorated window includes in its own coordinates; exactly one window may match through either.
/// When that window matches through both, the client origin is used.
fn match_toplevel<'w>(
    pids: &BTreeSet<i64>,
    name: &str,
    size: [i64; 2],
    kwin: &'w [KWinWindow],
) -> Result<(&'w KWinWindow, [i64; 2]), &'static str> {
    let mut matches = kwin
        .iter()
        .filter(|window| {
            pids.contains(&window.pid)
                && eligible(window)
                && caption_consistent(&window.caption, name)
        })
        .filter_map(|window| {
            [window.client, window.buffer]
                .into_iter()
                .find(|rect| [rect[2], rect[3]] == size)
                .map(|rect| (window, [rect[0], rect[1]]))
        });
    let found = matches.next().ok_or(NO_KWIN_WINDOW)?;
    if matches.any(|(window, _)| window.id != found.0.id) {
        return Err(AMBIGUOUS);
    }
    Ok(found)
}

/// KWin windows that can own an AT-SPI top-level.
///
/// Popups stay eligible: GTK3 menus are separate AT-SPI top-levels backed by KWin popup windows,
/// and excluding them would leave a wrong singleton match. They still must pass the caption and
/// size checks.
fn eligible(window: &KWinWindow) -> bool {
    window.managed && !window.deleted && !window.desktop && !window.dock && !window.notification
}

/// Caption check; it applies only when both sides are non-empty.
///
/// Both sides are compared with whitespace runs collapsed to one space, the same way KWin
/// simplifies a client title into its caption: KWrite 26.08 names its AT-SPI frame
/// 'file.txt  — KWrite' (two spaces) while KWin shows 'file.txt — KWrite'.
///
/// Accepts exact equality or the KDE " — App" suffix KWin shows for KDE apps (AT-SPI 'Open File'
/// vs KWin 'Open File — KWrite'). A plain prefix is never accepted: 'Document' must not match
/// 'Document 2 — KWrite'.
fn caption_consistent(caption: &str, name: &str) -> bool {
    let (name, caption) = (collapse_whitespace(name), collapse_whitespace(caption));
    if name.is_empty() || caption.is_empty() {
        return true;
    }
    caption.strip_prefix(&name).is_some_and(|rest| rest.is_empty() || rest.starts_with(" — "))
}

/// Identity, desktop and activity membership and geometry of the windows of `owners`, to compare
/// snapshots.
fn window_keys<'w>(windows: &'w [KWinWindow], owners: &BTreeSet<i64>) -> BTreeSet<impl Ord + 'w> {
    windows
        .iter()
        .filter(|window| owners.contains(&window.pid))
        .map(|window| {
            (
                (window.id.as_str(), window.pid, window.caption.as_str()),
                (
                    window.current_desktop.as_deref(),
                    window.on_all_desktops,
                    window.on_current_activity,
                ),
                window.desktops.iter().map(String::as_str).collect::<BTreeSet<_>>(),
                (window.client, window.buffer),
            )
        })
        .collect()
}

/// The cgroup v2 path of a process.
fn cgroup(proc: &Path, pid: i64) -> Option<String> {
    let text = std::fs::read_to_string(proc.join(format!("{pid}/cgroup"))).ok()?;
    text.lines().find_map(|line| line.strip_prefix("0::")).map(str::to_owned)
}

/// Whether a cgroup is one app instance's `app-flatpak-<app-id>-<n>.scope`.
fn is_flatpak_scope(cgroup: &str) -> bool {
    let unit = cgroup.rsplit('/').next().unwrap_or_default();
    unit.strip_prefix("app-flatpak-")
        .and_then(|rest| rest.strip_suffix(".scope"))
        .and_then(|rest| rest.rsplit_once('-'))
        .is_some_and(|(app, instance)| {
            !app.is_empty()
                && !instance.is_empty()
                && instance.bytes().all(|byte| byte.is_ascii_digit())
        })
}

/// KWin window pids that belong to the AT-SPI application `pid`.
///
/// Normally the same pid. A Flatpak app reaches the accessibility bus through its sandbox's
/// `xdg-dbus-proxy`, so AT-SPI reports the proxy's pid while KWin reports the app's. Both run in
/// the instance's own scope cgroup, which identifies the windows of that instance and no other.
fn window_pids(proc: &Path, pid: i64, kwin: &[KWinWindow]) -> BTreeSet<i64> {
    let mut pids = BTreeSet::from([pid]);
    if kwin.iter().any(|window| window.pid == pid) {
        return pids;
    }
    let is_proxy = std::fs::read_to_string(proc.join(format!("{pid}/comm")))
        .is_ok_and(|comm| comm.trim() == "xdg-dbus-proxy");
    if is_proxy
        && let Some(scope) = cgroup(proc, pid)
        && is_flatpak_scope(&scope)
    {
        let owners = kwin.iter().map(|window| window.pid);
        pids.extend(owners.filter(|owner| cgroup(proc, *owner).as_ref() == Some(&scope)));
    }
    pids
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    use serde_json::{Value, json};
    use zbus::ObjectPath;

    use super::*;
    use crate::bus::test_bus::PrivateBus;
    use crate::models::{RefAddr, StrictAddr};

    // ── A fake desktop on a private bus ──────────────────────────────────

    const APP_NAMES: [&str; 3] =
        ["org.agentkwin.Fake0", "org.agentkwin.Fake1", "org.agentkwin.Fake2"];
    /// Nobody owns this name.
    const EXITED_APP: &str = "org.agentkwin.Exited";
    const TIMEOUT: Duration = Duration::from_secs(10);

    struct FakeNode {
        id: usize,
        name: String,
        role: String,
        states: Vec<&'static str>,
        actions: Vec<&'static str>,
        extents: Option<(i32, i32, i32, i32)>,
        /// The method or property that answers with an error.
        broken: Option<&'static str>,
        children: Vec<FakeNode>,
    }

    fn node(name: &str, role: &str, children: Vec<FakeNode>) -> FakeNode {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        FakeNode {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            name: name.to_owned(),
            role: role.to_owned(),
            states: vec!["enabled", "visible"],
            actions: Vec::new(),
            extents: None,
            broken: None,
            children,
        }
    }

    fn button(name: &str, actions: &[&'static str]) -> FakeNode {
        FakeNode { actions: actions.to_vec(), ..node(name, "button", Vec::new()) }
    }

    fn kcalc(children: Vec<FakeNode>) -> FakeNode {
        node("kcalc", "application", vec![node("KCalc", "frame", children)])
    }

    #[derive(Default)]
    struct Desktop {
        apps: Vec<FakeNode>,
        /// Calls answered so far.
        calls: usize,
        dispatched: Vec<(String, String)>,
        refuse_actions: bool,
        /// A client asked for the bus address, so removals are announced.
        announces: bool,
        /// Removed from the tree but, like GTK 3's, still answering.
        destroyed: Vec<FakeNode>,
        /// Removals to announce before the next reply.
        unannounced: Vec<usize>,
        /// The method that destroys its element while it is answered.
        destroy_on: Option<&'static str>,
        /// How many more calls the first application answers.
        answers_left: Option<usize>,
        /// Leave the first application out of the registry's list.
        delisted: bool,
        /// List an application that has already left the bus, after the others.
        lists_exited: bool,
        registry_silent: bool,
        /// How long the first application takes for each answer.
        delay: Duration,
    }

    impl Desktop {
        /// Whether `call` gets a reply.
        fn answers(&mut self, call: &Message) -> bool {
            let header = call.header();
            match header.destination().map(|name| name.as_str()) {
                Some(REGISTRY) => !self.registry_silent,
                Some(name) if name == APP_NAMES[0] => match &mut self.answers_left {
                    None => true,
                    Some(0) => false,
                    Some(left) => {
                        *left -= 1;
                        true
                    }
                },
                _ => true,
            }
        }
    }

    fn find(nodes: &[FakeNode], id: usize) -> Option<&FakeNode> {
        nodes.iter().find_map(
            |node| {
                if node.id == id { Some(node) } else { find(&node.children, id) }
            },
        )
    }

    fn reference(app: &str, node: Option<&FakeNode>) -> (String, ObjectPath<'static>) {
        let path = node.map_or(NULL_PATH.to_owned(), |node| format!("/node/{}", node.id));
        (app.to_owned(), ObjectPath::try_from(path).expect("valid path"))
    }

    fn removal(app: &str, id: usize) -> Message {
        let path = ObjectPath::try_from(format!("/node/{id}")).expect("valid path");
        Message::signal("/org/a11y/atspi/cache", "org.a11y.atspi.Cache", "RemoveAccessible")
            .build(&((app, path),))
            .expect("valid signal")
    }

    fn answer(desktop: &mut Desktop, call: &Message) -> zbus::Result<Message> {
        desktop.calls += 1;
        let header = call.header();
        let member = header.member().expect("calls have a member").to_string();
        let path = header.path().expect("calls have a path").to_string();
        let app = header.destination().expect("calls have a destination").to_string();
        let body = call.body();
        let key = if member == "Get" { body.deserialize::<(String, String)>()?.1 } else { member };
        let reply = Message::method_return(&header);
        if app == REGISTRY {
            let hidden = usize::from(desktop.delisted);
            return match key.as_str() {
                "ChildCount" => {
                    let count = desktop.apps.len() - hidden + usize::from(desktop.lists_exited);
                    reply.build(&Variant::from(count as i32))
                }
                _ => {
                    let index = body.deserialize::<i32>()? as usize + hidden;
                    if index == desktop.apps.len() && desktop.lists_exited {
                        return reply.build(&((EXITED_APP, ObjectPath::try_from(ROOT_PATH)?),));
                    }
                    reply.build(&(reference(APP_NAMES[index], desktop.apps.get(index)),))
                }
            };
        }
        if key == "GetApplicationBusAddress" {
            desktop.announces = true;
            return reply.build(&"");
        }
        let id = path.rsplit('/').next().and_then(|id| id.parse().ok());
        let node =
            id.and_then(|id| find(&desktop.apps, id).or_else(|| find(&desktop.destroyed, id)));
        if desktop.destroy_on == Some(key.as_str()) {
            desktop.unannounced.extend(id);
        }
        let Some(node) = node.filter(|node| node.broken != Some(key.as_str())) else {
            return Message::error(&header, "org.freedesktop.DBus.Error.Failed")
                .build(&"injected failure");
        };
        match key.as_str() {
            "Name" => reply.build(&Variant::from(node.name.as_str())),
            "Description" => reply.build(&Variant::from("")),
            "ChildCount" => reply.build(&Variant::from(node.children.len() as i32)),
            "NActions" => reply.build(&Variant::from(node.actions.len() as i32)),
            "GetChildAtIndex" => {
                let index = body.deserialize::<i32>()? as usize;
                reply.build(&(reference(&app, node.children.get(index)),))
            }
            "GetRole" => {
                let role = ROLES.iter().position(|role| *role == node.role);
                reply.build(&(role.unwrap_or(ROLE_EXTENDED) as u32))
            }
            "GetRoleName" => reply.build(&node.role),
            "GetState" => {
                let bits = node.states.iter().fold(0_u64, |bits, state| {
                    let bit = STATES.iter().position(|nick| nick == state);
                    bits | (1_u64 << bit.expect("known state"))
                });
                reply.build(&vec![bits as u32, (bits >> 32) as u32])
            }
            "GetInterfaces" => {
                let mut interfaces = vec![ACCESSIBLE];
                interfaces.extend((!node.actions.is_empty()).then_some(ACTION));
                interfaces.extend(node.extents.map(|_| COMPONENT));
                reply.build(&interfaces)
            }
            "GetExtents" => reply.build(&(node.extents.expect("has extents"),)),
            "GetName" => reply.build(&node.actions[body.deserialize::<i32>()? as usize]),
            "DoAction" => {
                let action = node.actions[body.deserialize::<i32>()? as usize];
                let done = (node.name.clone(), action.to_owned());
                desktop.dispatched.push(done);
                reply.build(&!desktop.refuse_actions)
            }
            other => panic!("unexpected call {other}"),
        }
    }

    fn serve(address: &str, desktop: &Mutex<Desktop>, ready: &mpsc::Sender<()>) {
        let bus = Bus::connect(address, TIMEOUT).expect("connect the fake desktop");
        let mut calls = MessageStream::from(bus.connection());
        for name in APP_NAMES.into_iter().chain([REGISTRY]) {
            let dbus = "org.freedesktop.DBus";
            bus.call(dbus, "/org/freedesktop/DBus", dbus, "RequestName", &(name, 4_u32), TIMEOUT)
                .expect("own a name");
        }
        ready.send(()).expect("the test waits");
        // Ends with an error when the test kills the bus.
        let _ = bus.block_on(Duration::from_secs(600), async {
            while let Some(message) = calls.next().await {
                let message = message?;
                if message.message_type() == Type::MethodCall {
                    let (reply, removed, delay) = {
                        let mut desktop = desktop.lock().expect("no panic");
                        if !desktop.answers(&message) {
                            continue;
                        }
                        let reply = answer(&mut desktop, &message)?;
                        let removed = std::mem::take(&mut desktop.unannounced);
                        let first =
                            message.header().destination().is_some_and(|to| to == APP_NAMES[0]);
                        let delay = if first { desktop.delay } else { Duration::ZERO };
                        (reply, if desktop.announces { removed } else { Vec::new() }, delay)
                    };
                    sleep(delay).await;
                    for id in removed {
                        bus.connection().send(&removal(APP_NAMES[0], id)).await?;
                    }
                    bus.connection().send(&reply).await?;
                }
            }
            Ok(())
        });
    }

    struct Fixture {
        bus: PrivateBus,
        desktop: Arc<Mutex<Desktop>>,
        env: SessionEnv,
        a11y: Accessibility,
    }

    impl Fixture {
        fn new(apps: Vec<FakeNode>) -> Self {
            Self::with_windows(apps, Arc::new(|_: &str| None))
        }

        fn with_windows(apps: Vec<FakeNode>, windows: WindowSource) -> Self {
            let bus = PrivateBus::start();
            let desktop = Arc::new(Mutex::new(Desktop { apps, ..Desktop::default() }));
            let (sender, ready) = mpsc::channel();
            let (served, address) = (desktop.clone(), bus.address.clone());
            std::thread::spawn(move || serve(&address, &served, &sender));
            ready.recv_timeout(TIMEOUT).expect("the fake desktop starts");
            let address = bus.address.clone().into();
            let env = SessionEnv::new(BTreeMap::from([("AT_SPI_BUS_ADDRESS".into(), address)]));
            let mut a11y = Accessibility::with_windows(windows);
            // Every application counts as started, so a silent one costs one call timeout.
            a11y.startup_time = Duration::ZERO;
            Self { bus, desktop, env, a11y }
        }

        fn desktop(&self) -> MutexGuard<'_, Desktop> {
            self.desktop.lock().expect("no panic")
        }

        /// Change the first element of the first application's frame.
        fn edit(&self, edit: impl FnOnce(&mut FakeNode)) {
            edit(&mut self.desktop().apps[0].children[0].children[0]);
        }

        /// Remove that element from the tree; it keeps answering at its path.
        fn destroy(&self) -> usize {
            let mut desktop = self.desktop();
            let node = desktop.apps[0].children[0].children.remove(0);
            let id = node.id;
            desktop.unannounced.push(id);
            desktop.destroyed.push(node);
            id
        }

        fn read(&mut self, fields: Value, max_depth: i64) -> Reading {
            self.a11y.query(&self.env, &locator(fields), max_depth).expect("query")
        }

        fn query(&mut self, fields: Value) -> Vec<UIElement> {
            self.read(fields, 100).elements
        }

        /// One poll of an absent wait.
        fn absent(&mut self, fields: Value) -> (Reading, bool) {
            let (reading, satisfied, _) = self
                .a11y
                .wait(&self.env, &locator(fields), 64, WaitUntil::Absent, 0, 10)
                .expect("wait");
            (reading, satisfied)
        }

        fn wait(
            &mut self,
            fields: Value,
            until: WaitUntil,
            ms: i64,
        ) -> (Vec<UIElement>, bool, i64) {
            let (reading, satisfied, elapsed) =
                self.a11y.wait(&self.env, &locator(fields), 15, until, ms, 10).expect("wait");
            (reading.elements, satisfied, elapsed)
        }

        fn resolve(&mut self, reference: &str) -> Result<UIElement> {
            let mut elements = self.a11y.resolve(&self.env, &[reference.to_owned()])?;
            Ok(elements.remove(0))
        }

        fn act(&mut self, address: Value, actions: &[&str]) -> Result<Invoked> {
            let address = match address {
                Value::String(r#ref) => ElementAddress::Ref(RefAddr { r#ref }),
                fields => ElementAddress::Strict(StrictAddr { strict: locator(fields) }),
            };
            let actions: Vec<String> = actions.iter().map(|&name| name.to_owned()).collect();
            self.a11y.invoke(&self.env, &address, &actions)
        }

        fn refusal(&mut self, address: Value, actions: &[&str]) -> String {
            self.act(address, actions).expect_err("refused").to_string()
        }

        fn dispatched(&self) -> Vec<(String, String)> {
            self.desktop().dispatched.clone()
        }
    }

    fn locator(fields: Value) -> Locator {
        serde_json::from_value(fields).expect("valid locator")
    }

    fn criteria(fields: Value) -> Criteria {
        Criteria::new(&locator(fields)).unwrap_or_else(|error| panic!("{error}"))
    }

    fn window(pid: i64, id: &str, caption: &str, client: [i64; 4], buffer: [i64; 4]) -> KWinWindow {
        KWinWindow {
            pid,
            id: id.to_owned(),
            app: "app".to_owned(),
            caption: caption.to_owned(),
            normal: true,
            dialog: false,
            utility: false,
            popup: false,
            managed: true,
            deleted: false,
            desktop: false,
            dock: false,
            notification: false,
            active: false,
            closeable: true,
            moveable: true,
            resizeable: true,
            desktops: vec!["d1".to_owned()],
            on_all_desktops: false,
            current_desktop: Some("d1".to_owned()),
            on_current_activity: true,
            transient: false,
            transient_for: None,
            modal: false,
            frame: client,
            client,
            buffer,
        }
    }

    // ── Matching ─────────────────────────────────────────────────────────

    #[test]
    fn locator_matching_rules() {
        let states = ["enabled", "focusable", "focused"].map(str::to_owned);
        for (fields, expected) in [
            (json!({}), true),
            (json!({"query": "", "role": "", "states": []}), true),
            (json!({"query": "seven"}), true),
            (json!({"query": "EVE"}), true),
            (json!({"query": "BUTTON"}), true),
            (json!({"query": "digit"}), true),
            (json!({"query": "eight"}), false),
            (json!({"role": "Push Button"}), true),
            (json!({"role": "button"}), false),
            (json!({"states": ["focused"]}), true),
            (json!({"states": ["focused", "enabled"]}), true),
            (json!({"states": ["focused", "checked"]}), false),
            (json!({"query": "seven", "role": "push button", "states": ["focused"]}), true),
            (json!({"query": "seven", "role": "label"}), false),
        ] {
            let criteria = criteria(fields.clone());
            let matched = criteria.matches_text("Seven", "push button", "Digit 7")
                && criteria.matches_states(&states);
            assert_eq!(matched, expected, "{fields}");
        }
        // A state is compared as a whole nick.
        let focusable = criteria(json!({"states": ["focusable"]}));
        assert!(!focusable.matches_states(&["focused".to_owned()]));

        assert!(criteria(json!({})).matches_app("kcalc"));
        for (app, expected) in [("", true), ("KCalc", true), ("calc", true), ("kwrite", false)] {
            assert_eq!(criteria(json!({"app": app})).matches_app("kcalc"), expected, "{app}");
        }
    }

    #[test]
    fn name_matching_modes() {
        for (mode, query, name, expected) in [
            ("exact", "save as", "  SAVE\tAS ", true),
            ("exact", "STRASSE", "Straße", true),
            ("exact", "save", "Save As", false),
            ("exact", "save as", "Save As...", false),
            ("exact", "...", "...", true),
            ("spoken", "save as", "SaveAs...", true),
            ("spoken", "save as", "Save As?!", true),
            ("spoken", "save as", "Saves A", false),
            ("spoken", "résumé", "Re\u{301}sume\u{301}", true),
            ("spoken", "saveas", "Save As", false),
            ("spoken", "save as", "Save-As", false),
        ] {
            let criteria = criteria(json!({"query": query, "match": mode}));
            assert_eq!(criteria.matches_text(name, "", ""), expected, "{mode} {query} {name}");
            assert!(!criteria.matches_text("Other", query, query), "{mode} reads names only");
        }
    }

    #[test]
    fn unknown_states_are_refused_with_a_suggestion() {
        for (state, hint) in [
            ("Visible", "'Visible'. Did you mean 'visible'? State"),
            ("has_tooltip", "'has_tooltip'. Did you mean 'has-tooltip'? State"),
            ("focus", "'focus'. Did you mean 'focused'? State"),
            ("not-a-state-zz", "'not-a-state-zz'. State"),
            ("", "''. State"),
        ] {
            let locator = locator(json!({"states": ["enabled", state]}));
            let error = Criteria::new(&locator).err().expect("refused").to_string();
            assert!(error.starts_with(&format!("Unknown AT-SPI state nick {hint}")), "{error}");
        }
        // Every nick of the enum is known, its sentinels included.
        for state in STATES {
            assert_eq!(criteria(json!({"states": [state]})).states, [state]);
        }
    }

    #[test]
    fn unknown_states_are_refused_before_anything_is_read() {
        let mut fixture = Fixture::new(vec![kcalc(vec![button("Seven", &["Press"])])]);
        for state in ["Visible", "has_tooltip", "Enabled", "focus", "not-a-state-zz", ""] {
            let fields = json!({"app": "kcalc", "query": "Seven", "states": ["enabled", state]});
            let locator = locator(fields.clone());
            let Fixture { a11y, env, .. } = &mut fixture;
            let mut errors = vec![a11y.query(env, &locator, 15).expect_err("refused").to_string()];
            for until in [WaitUntil::Present, WaitUntil::Absent] {
                let refused = a11y.wait(env, &locator, 15, until, 0, 10).expect_err("refused");
                errors.push(refused.to_string());
            }
            errors.push(fixture.refusal(fields, &["Press"]));
            for error in errors {
                let expected = format!("Unknown AT-SPI state nick {}.", repr_str(state));
                assert!(error.starts_with(&expected), "{error}");
            }
        }
        assert_eq!(fixture.desktop().calls, 0);
    }

    // ── Walks ────────────────────────────────────────────────────────────

    #[test]
    fn a_walk_is_one_filtered_pre_order_walk() {
        let mut seven = button("Seven", &["Press"]);
        seven.states = vec!["enabled", "focused"];
        let mut broken = node("Broken", "panel", vec![node("Hidden", "label", Vec::new())]);
        broken.broken = Some("GetRole");
        let pad = node("", "panel", vec![seven, button("Eight", &[])]);
        let custom = node("Result", "provider-specific control", Vec::new());
        let mut fixture = Fixture::new(vec![
            kcalc(vec![pad, broken, custom]),
            node("kwrite", "application", vec![node("Seven", "frame", Vec::new())]),
            node("portal", "application", Vec::new()),
        ]);
        let summary = |elements: Vec<UIElement>| -> Vec<(i64, String, String)> {
            elements.into_iter().map(|e| (e.depth, e.app, e.name)).collect()
        };
        let expected = [
            (0, "kcalc", "kcalc"),
            (1, "kcalc", "KCalc"),
            (2, "kcalc", ""),
            (3, "kcalc", "Seven"),
            (3, "kcalc", "Eight"),
            (2, "kcalc", "Result"),
            (0, "kwrite", "kwrite"),
            (1, "kwrite", "Seven"),
            (0, "portal", "portal"),
        ]
        .map(|(depth, app, name)| (depth, app.to_owned(), name.to_owned()));
        assert_eq!(summary(fixture.query(json!({}))), expected);

        let found = fixture.query(json!({"query": "seven", "states": ["focused"]}));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].states, ["enabled", "focused"]);
        assert_eq!(found[0].actions, ["Press"]);
        assert_eq!(found[0].unavailable.as_deref(), Some("no-extents"));
        assert_eq!(fixture.query(json!({"role": "PROVIDER-SPECIFIC CONTROL"})).len(), 1);
        assert!(fixture.query(json!({"role": "provider-specific"})).is_empty());
        assert_eq!(fixture.query(json!({"query": "seven", "app": "KCALC"})).len(), 1);
        assert_eq!(fixture.query(json!({"role": "BUTTON"})).len(), 2);

        for (max_depth, count) in [(-3, 3), (0, 3), (1, 5), (2, 7)] {
            let found = fixture.read(json!({}), max_depth);
            assert_eq!(found.elements.len(), count, "max_depth {max_depth}");
        }
    }

    #[test]
    fn name_modes_filter_the_walk() {
        let names = ["  Save\tAs ", "SaveAs...", "Save As Copy"];
        let buttons = names.map(|name| button(name, &[])).into();
        let mut fixture = Fixture::new(vec![kcalc(buttons)]);
        for (mode, expected) in [("exact", names[0]), ("spoken", names[1])] {
            let found = fixture.query(json!({"query": "save as", "app": "kcalc", "match": mode}));
            let found: Vec<&str> = found.iter().map(|element| element.name.as_str()).collect();
            // Spoken matching ignores the whitespace differences as well.
            let expected = if mode == "exact" { vec![expected] } else { vec![names[0], expected] };
            assert_eq!(found, expected, "{mode}");
        }
    }

    #[test]
    fn waits_report_presence_absence_and_timeouts_as_data() {
        let mut fixture = Fixture::new(vec![kcalc(vec![button("Eight", &[])])]);
        let (found, satisfied, _) = fixture.wait(json!({"query": "Eight"}), WaitUntil::Present, 0);
        assert!(satisfied && found.len() == 1);
        let (found, satisfied, _) = fixture.wait(json!({"query": "Nine"}), WaitUntil::Present, -5);
        assert!(!satisfied && found.is_empty());
        let (found, satisfied, elapsed) =
            fixture.wait(json!({"query": "Eight"}), WaitUntil::Absent, 30);
        assert!(!satisfied && found.len() == 1 && elapsed >= 30, "{elapsed}");
        // A valid state or an unknown role that nothing has is an absence, not an error.
        for (fields, absent) in [
            (json!({"query": "Eight", "states": ["enabled"]}), false),
            (json!({"query": "Nine", "states": ["enabled"]}), true),
            (json!({"query": "Eight", "states": ["checked"]}), true),
            (json!({"role": "another provider role"}), true),
        ] {
            let (found, satisfied, _) = fixture.wait(fields.clone(), WaitUntil::Absent, 0);
            assert_eq!((satisfied, found.is_empty()), (absent, absent), "{fields}");
        }
        fixture.desktop().apps[0].children[0].children.clear();
        assert!(fixture.wait(json!({"query": "Eight"}), WaitUntil::Absent, 0).1);
    }

    #[test]
    fn a_walk_counts_the_subtrees_below_its_depth() {
        let pad = |children| node("", "panel", children);
        let tree = kcalc(vec![pad(vec![button("Seven", &[])]), pad(Vec::new())]);
        let mut fixture = Fixture::new(vec![tree]);
        for (max_depth, unsearched) in [(-3, 1), (0, 1), (1, 1), (2, 1), (3, 0)] {
            let limit = fixture.read(json!({"query": "none"}), max_depth).depth_limit;
            let expected = (unsearched > 0).then_some(DepthLimit {
                max_depth: max_depth.max(0),
                unsearched_subtrees: unsearched,
            });
            assert_eq!(limit, expected, "max_depth {max_depth}");
        }
    }

    #[test]
    fn an_unmatched_role_names_the_roles_there_are() {
        let mut fixture = Fixture::new(vec![kcalc(vec![
            button("Seven", &[]),
            node("Seven", "label", Vec::new()),
            button("Seventy", &[]),
        ])]);
        let (reading, satisfied) =
            fixture.absent(json!({"app": "kcalc", "query": "seven", "role": "push button"}));
        assert!(satisfied);
        assert_eq!(
            reading.warnings,
            ["No searched element that matches query='seven', app='kcalc' has role \
              'push button'; those that match have button (2), label (1)."]
        );
        assert_eq!(
            fixture.read(json!({"role": "x"}), 15).warnings,
            ["No searched element has role 'x'; the roles present are button (2), \
              application (1), frame (1), label (1)."]
        );
        // Nothing to say when the role matched, or when the other fields match nothing either.
        for fields in [json!({"role": "button"}), json!({"query": "none", "role": "x"})] {
            assert!(fixture.read(fields.clone(), 15).warnings.is_empty(), "{fields}");
        }

        let roles = ROLES[..12].iter().map(|role| node("", role, Vec::new())).collect();
        let (reading, _) = Fixture::new(vec![kcalc(roles)]).absent(json!({"role": "x"}));
        assert!(reading.warnings[0].ends_with(" and 6 more."), "{:?}", reading.warnings);
    }

    // -- Applications that do not answer ------------------------------------------------------

    /// Stops answering at every possible point; no result may then read as an absence.
    #[test]
    fn a_silent_application_is_never_taken_for_a_missing_element() {
        std::thread::scope(|scope| {
            for answers in 0..32 {
                scope.spawn(move || {
                    let mut fixture = Fixture::with_windows(
                        vec![placed_kcalc()],
                        Arc::new(|_: &str| Some(vec![kcalc_window()])),
                    );
                    let seven = json!({"query": "Seven", "app": "kcalc"});
                    let known = fixture.query(seven.clone()).remove(0);
                    let context = format!("after {answers} answers");
                    fixture.desktop().answers_left = Some(answers);

                    let (reading, satisfied) = fixture.absent(seven.clone());
                    assert!(!satisfied, "{context}");
                    assert!(
                        !reading.elements.is_empty() || !reading.unanswered.is_empty(),
                        "{context}"
                    );
                    for element in &reading.elements {
                        assert!(
                            element.rect == known.rect
                                || element.unavailable.as_deref() == Some(NOT_ANSWERING),
                            "{context}: {element:?}"
                        );
                    }

                    for address in [seven, json!(known.r#ref)] {
                        fixture.desktop().answers_left = Some(answers);
                        match fixture.act(address, &["Press"]) {
                            Ok(invoked) => assert_eq!(invoked.action, "Press"),
                            Err(error) => {
                                let error = error.to_string();
                                assert!(error.contains("did not answer"), "{context}: {error}");
                            }
                        }
                    }
                    fixture.desktop().answers_left = None;
                    assert_eq!(fixture.resolve(&known.r#ref).expect("recovers").rect, known.rect);
                });
            }
        });
    }

    #[test]
    fn a_silent_application_is_scoped_by_its_last_known_name() {
        let apps = || {
            vec![
                kcalc(vec![button("Seven", &["Press"])]),
                node("kwrite", "application", vec![button("Open", &["Press"])]),
            ]
        };
        let silent = |name_source, in_scope| {
            let app = (name_source != NameSource::Unknown).then(|| "kcalc".to_owned());
            let pid = Some(i64::from(std::process::id()));
            [UnansweredApp { app, pid, name_source, in_scope }]
        };
        let elsewhere = json!({"app": "kwrite", "query": "none"});
        let open = json!({"app": "kwrite", "query": "Open"});

        // Never named, it may be the application meant.
        let mut fixture = Fixture::new(apps());
        fixture.desktop().answers_left = Some(0);
        let (reading, satisfied) = fixture.absent(elsewhere.clone());
        assert_eq!(
            (satisfied, &*reading.unanswered),
            (false, &silent(NameSource::Unknown, true)[..])
        );
        let refusal = fixture.refusal(open.clone(), &["Press"]);
        assert!(
            refusal.ends_with("the application did not answer.\nRetry when it is idle."),
            "{refusal}"
        );

        // Once named, it is out of the way of a search in another application.
        fixture.desktop().answers_left = None;
        fixture.query(json!({}));
        fixture.desktop().answers_left = Some(0);
        let (reading, satisfied) = fixture.absent(elsewhere);
        assert_eq!(
            (satisfied, &*reading.unanswered),
            (true, &silent(NameSource::LastKnown, false)[..])
        );
        assert!(fixture.act(open, &["Press"]).is_ok());
        let (reading, satisfied) = fixture.absent(json!({"app": "kcalc", "query": "none"}));
        assert_eq!(
            (satisfied, &*reading.unanswered),
            (false, &silent(NameSource::LastKnown, true)[..])
        );
        assert_eq!(
            fixture.refusal(json!({"query": "Open"}), &["Press"]),
            "Incomplete discovery in application 'kcalc': the application did not answer.\n\
             Retry when it is idle, or set app= to the application you mean."
        );
        // The rest of the desktop is still listed.
        assert!(fixture.query(json!({})).iter().all(|element| element.app == "kwrite"));
    }

    #[test]
    fn an_application_the_registry_dropped_is_still_searched() {
        let mut fixture = Fixture::new(vec![kcalc(vec![button("Seven", &["Press"])])]);
        let seven = json!({"query": "Seven"});
        fixture.query(seven.clone());
        fixture.desktop().delisted = true;
        assert!(!fixture.absent(seven.clone()).1);
        assert!(fixture.act(seven.clone(), &["Press"]).is_ok());
        fixture.desktop().answers_left = Some(0);
        assert!(!fixture.absent(seven).1);
    }

    #[test]
    fn an_application_that_exited_is_not_searched_again() {
        let mut fixture = Fixture::new(vec![kcalc(vec![button("Seven", &["Press"])])]);
        let seven = json!({"query": "Seven"});
        // The registry can still list it after the bus announced its exit.
        fixture.desktop().lists_exited = true;
        assert_eq!(fixture.query(seven.clone()).len(), 1);
        let while_listed = fixture.act(seven.clone(), &["Press"]);
        fixture.desktop().lists_exited = false;
        let afterwards = fixture.act(seven, &["Press"]);
        for acted in [afterwards, while_listed] {
            assert_eq!(acted.expect("acts").error, None);
        }
    }

    #[test]
    fn a_late_first_answer_does_not_double_the_wait() {
        let mut fixture = Fixture::new(vec![kcalc(Vec::new())]);
        fixture.a11y.startup_time = TIMEOUT;
        fixture.desktop().delay = Duration::from_millis(1800);
        fixture.desktop().answers_left = Some(1);
        let (_, satisfied, elapsed) =
            fixture.wait(json!({"query": "Seven"}), WaitUntil::Present, 2000);
        assert!(!satisfied);
        // The answer grants the calls after it one call timeout, not the whole wait again.
        assert!((2000..3200).contains(&elapsed), "{elapsed}");
    }

    #[test]
    fn a_silent_registry_is_not_an_empty_desktop() {
        let mut fixture = Fixture::new(vec![kcalc(vec![button("Seven", &["Press"])])]);
        fixture.desktop().registry_silent = true;
        let (reading, satisfied) = fixture.absent(json!({"query": "Seven"}));
        assert!(!satisfied && reading.unanswered.is_empty());
        assert!(reading.warnings[0].contains("registry did not answer"), "{:?}", reading.warnings);
        assert_eq!(
            fixture.refusal(json!({"query": "Seven"}), &["Press"]),
            "Incomplete discovery: the accessibility registry did not answer.\nRetry when it is idle."
        );
    }

    #[test]
    fn a_request_that_keeps_failing_is_retried_once() {
        let mut fixture = Fixture::new(Vec::new());
        fixture.bus.stop();
        let started = Instant::now();
        let error = fixture.a11y.query(&fixture.env, &Locator::default(), 15);
        let error = error.expect_err("the bus is gone").to_string();
        assert!(started.elapsed() >= RETRY_PAUSE);
        assert!(error.starts_with("AT-SPI2 query failed: "), "{error}");
        let retried = ". Retried once but still failed — the AT-SPI2 bus may be unstable.";
        assert!(error.ends_with(retried), "{error}");
        // Each attempt is a connection of its own.
        assert_eq!(fixture.a11y.generation, 2);
    }

    #[test]
    fn a_poll_interval_without_end_is_refused() {
        let mut fixture = Fixture::with_windows(Vec::new(), Arc::new(|_: &str| Some(Vec::new())));
        let endless = 9_000_000_000_000_000;
        let locator = locator(json!({"query": "zzz"}));
        let mut wait = |timeout_ms, poll_interval_ms| {
            let until = WaitUntil::Present;
            fixture.a11y.wait(&fixture.env, &locator, 15, until, timeout_ms, poll_interval_ms)
        };
        let error = wait(endless, endless).err().unwrap();
        assert_eq!(error.to_string(), "timestamp out of range for platform time_t");
        // The timeout bounds the interval.
        assert!(!wait(50, endless).unwrap().1);
    }

    #[test]
    fn wait_progress_increases_and_never_exceeds_its_total() {
        // The one walk outlives the timeout by several heartbeats.
        let windows = Arc::new(|_: &str| {
            std::thread::sleep(HEARTBEAT * 2);
            Some(Vec::new())
        });
        let mut fixture = Fixture::with_windows(Vec::new(), windows);
        let events = Arc::new(Mutex::new(Vec::new()));
        let log = events.clone();
        let report = move |value: f64, total: Option<f64>, message: Option<&str>| {
            log.lock().expect("ok").push((value, total, message.map(str::to_owned)));
        };
        let timeout_ms = 300;
        let (_, satisfied, _) = progress::scope(Box::new(report), || {
            fixture.wait(json!({"query": "zzz"}), WaitUntil::Present, timeout_ms)
        });
        assert!(!satisfied);
        let events = events.lock().expect("ok");
        assert!(events.is_sorted_by(|earlier, later| earlier.0 < later.0), "{events:?}");
        assert_eq!(events.last().map(|event| event.0), Some(300.0));
        for (_, total, message) in events.iter() {
            assert_eq!(
                (*total, message.as_deref()),
                (Some(300.0), Some("Waiting for query='zzz'"))
            );
        }
    }

    fn placed_button() -> FakeNode {
        let mut button = button("Seven", &["Press"]);
        button.states = vec!["enabled", "visible", "showing"];
        button.extents = Some((10, 20, 30, 40));
        button
    }

    fn placed_kcalc() -> FakeNode {
        let mut app = kcalc(vec![placed_button()]);
        app.children[0].extents = Some((0, 0, 400, 500));
        app
    }

    fn kcalc_window() -> KWinWindow {
        let rect = [150, 120, 400, 500];
        window(i64::from(std::process::id()), "w1", "KCalc", rect, rect)
    }

    #[test]
    fn every_poll_snapshots_the_windows_before_and_after_its_walk() {
        let snapshots = Arc::new(AtomicUsize::new(0));
        let count = snapshots.clone();
        let windows = Arc::new(move |_: &str| {
            count.fetch_add(1, Ordering::Relaxed);
            Some(vec![kcalc_window()])
        });
        let mut fixture = Fixture::with_windows(vec![placed_kcalc()], windows);
        for fields in [json!({"query": "Seven"}), json!({"query": "Nine"}), json!({"app": "none"})]
        {
            snapshots.store(0, Ordering::Relaxed);
            fixture.wait(fields.clone(), WaitUntil::Present, 0);
            assert_eq!(snapshots.load(Ordering::Relaxed), 2, "{fields}");
        }
    }

    #[test]
    fn a_window_change_during_the_walk_is_repolled_until_mapped() {
        let snapshots = Mutex::new(0);
        let windows = Arc::new(move |_: &str| {
            let mut count = snapshots.lock().expect("no panic");
            *count += 1;
            // The window opens between the two snapshots of the first walk.
            Some(if *count == 1 { Vec::new() } else { vec![kcalc_window()] })
        });
        let mut fixture = Fixture::with_windows(vec![placed_kcalc()], windows);
        let (found, satisfied, _) =
            fixture.wait(json!({"query": "Seven"}), WaitUntil::Present, 5000);
        assert!(satisfied);
        assert_eq!(found[0].rect, Some(Rect { x: 160, y: 140, width: 30, height: 40 }));
        assert_eq!(found[0].unavailable, None);
    }

    #[test]
    fn a_match_that_is_not_laid_out_yet_is_repolled_briefly() {
        let wait = |states: &[&'static str], laid_out: bool| {
            let windows = Arc::new(|_: &str| Some(vec![kcalc_window()]));
            let mut fixture = Fixture::with_windows(vec![placed_kcalc()], windows);
            fixture.edit(|button| {
                button.extents = Some((0, 0, 0, 0));
                button.states = states.to_vec();
            });
            let desktop = fixture.desktop.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                if laid_out {
                    let mut desktop = desktop.lock().expect("no panic");
                    desktop.apps[0].children[0].children[0].extents = Some((10, 20, 30, 40));
                }
            });
            let (found, satisfied, elapsed) =
                fixture.wait(json!({"query": "Seven"}), WaitUntil::Present, 5000);
            assert!(satisfied);
            (found[0].rect.is_some(), elapsed)
        };
        let shown = ["visible", "showing"];
        assert!(wait(&shown, true).0);
        let (placed, elapsed) = wait(&shown, false);
        assert!(!placed && elapsed >= 1000, "{elapsed}");
        // A hidden element is not about to get a position.
        let (placed, elapsed) = wait(&[], false);
        assert!(!placed && elapsed < 1000, "{elapsed}");
    }

    #[test]
    fn a_permanently_unavailable_match_is_returned_by_the_first_poll() {
        let snapshots = Arc::new(AtomicUsize::new(0));
        let count = snapshots.clone();
        let windows = Arc::new(move |_: &str| {
            count.fetch_add(1, Ordering::Relaxed);
            Some(vec![kcalc_window()])
        });
        let mut fixture = Fixture::with_windows(vec![placed_kcalc()], windows);
        fixture.edit(|button| button.extents = None);
        let (found, satisfied, _) =
            fixture.wait(json!({"query": "Seven"}), WaitUntil::Present, 5000);
        assert!(satisfied);
        assert_eq!((found[0].rect, found[0].unavailable.as_deref()), (None, Some("no-extents")));
        assert_eq!(snapshots.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn refs_resolved_together_share_one_window_snapshot() {
        let snapshots = Arc::new(AtomicUsize::new(0));
        let count = snapshots.clone();
        let windows = Arc::new(move |_: &str| {
            count.fetch_add(1, Ordering::Relaxed);
            Some(vec![kcalc_window()])
        });
        let mut app = placed_kcalc();
        app.children[0].children.push(FakeNode { name: "Eight".to_owned(), ..placed_button() });
        let mut fixture = Fixture::with_windows(vec![app], windows);
        let refs: Vec<String> =
            fixture.query(json!({"role": "button"})).into_iter().map(|e| e.r#ref).collect();
        snapshots.store(0, Ordering::Relaxed);
        let found = fixture.a11y.resolve(&fixture.env, &refs).expect("resolves");
        let found: Vec<(&str, &str)> =
            found.iter().map(|e| (e.r#ref.as_str(), e.name.as_str())).collect();
        assert_eq!(found, [("e1.1", "Seven"), ("e1.2", "Eight")]);
        assert_eq!(snapshots.load(Ordering::Relaxed), 2, "one before and one after the reads");
    }

    #[test]
    fn a_window_that_never_settles_is_returned_after_the_settle_time() {
        let snapshots = Mutex::new(0);
        let windows = Arc::new(move |_: &str| {
            let mut count = snapshots.lock().expect("no panic");
            *count += 1;
            let mut window = kcalc_window();
            window.client[0] += *count;
            Some(vec![window])
        });
        let mut fixture = Fixture::with_windows(vec![placed_kcalc()], windows);
        let (found, satisfied, elapsed) =
            fixture.wait(json!({"query": "Seven"}), WaitUntil::Present, 10_000);
        assert!(satisfied);
        assert_eq!(found[0].unavailable.as_deref(), Some("windows-changed"));
        assert!((1000..5000).contains(&elapsed), "{elapsed}");
    }

    #[test]
    fn queries_and_old_refs_share_the_click_geometry_policy() {
        let current = Arc::new(Mutex::new(kcalc_window()));
        let source = current.clone();
        let windows = Arc::new(move |_: &str| Some(vec![source.lock().expect("ok").clone()]));
        let mut fixture = Fixture::with_windows(vec![placed_kcalc()], windows);
        let original = fixture.query(json!({"query": "Seven"})).remove(0);
        assert!(original.rect.is_some());

        fixture.edit(|button| button.states = vec!["enabled", "sensitive"]);
        for element in [
            fixture.query(json!({"query": "Seven"})).remove(0),
            fixture.resolve(&original.r#ref).expect("resolves"),
        ] {
            assert_eq!(element.rect, None);
            assert_eq!(element.unavailable.as_deref(), Some("not-showing"));
            assert_eq!(element.window_id.as_deref(), Some("w1"));
        }
        fixture.edit(|button| button.states = vec!["visible", "showing"]);
        current.lock().expect("ok").desktops = vec!["d2".to_owned()];
        let element = fixture.resolve(&original.r#ref).expect("resolves");
        assert_eq!(element.unavailable.as_deref(), Some("inactive-desktop"));
        // An element without a click position can still be acted on.
        assert_eq!(fixture.act(json!(original.r#ref), &["press"]).expect("acts").action, "Press");
        current.lock().expect("ok").desktops = vec!["d1".to_owned()];
        assert_eq!(fixture.resolve(&original.r#ref).expect("resolves").rect, original.rect);
    }

    // ── Refs ─────────────────────────────────────────────────────────────

    #[test]
    fn refs_follow_the_element_until_it_is_another_one() {
        let mut fixture = Fixture::new(vec![kcalc(vec![button("Seven", &["Press"])])]);
        let first = fixture.query(json!({"query": "Seven"})).remove(0).r#ref;
        let again = fixture.query(json!({"query": "Seven"})).remove(0).r#ref;
        assert_eq!((first.as_str(), again.as_str()), ("e1.1", "e1.2"));

        fixture.edit(|button| button.name = "Eight".to_owned());
        assert!(fixture.resolve(&again).is_ok());
        let resolved = fixture.resolve(&first).expect("a changed name is tolerated");
        assert_eq!((resolved.name.as_str(), resolved.r#ref.as_str()), ("Eight", "e1.1"));

        fixture.edit(|button| button.role = "toggle button".to_owned());
        assert_eq!(
            fixture.resolve(&first).expect_err("stale").to_string(),
            "Stale ref e1.1 (role changed from 'button' to 'toggle button'); \
             re-run element_query."
        );
        fixture.edit(|button| button.role = "button".to_owned());
        let gone = "Stale ref e1.1 (element no longer exists); re-run element_query.";
        fixture.edit(|button| button.states = vec!["defunct"]);
        assert_eq!(fixture.resolve(&first).expect_err("stale").to_string(), gone);
        fixture.desktop().apps[0].children[0].children.clear();
        assert_eq!(fixture.resolve(&first).expect_err("stale").to_string(), gone);

        fixture.a11y.reset();
        fixture.query(json!({}));
        assert_eq!(
            fixture.a11y.check_ref(&first),
            Err(Error::runtime("Stale ref e1.1 (AT-SPI worker restarted); re-run element_query."))
        );
    }

    #[test]
    fn refs_of_a_destroyed_element_stay_dead_when_its_path_is_reused() {
        let mut fixture = Fixture::new(vec![kcalc(vec![button("Seven", &["Press"])])]);
        let old = fixture.query(json!({"query": "Seven"})).remove(0).r#ref;
        let gone = format!("Stale ref {old} (element no longer exists); re-run element_query.");
        let id = fixture.destroy();
        assert_eq!(fixture.refusal(json!(old), &["Press"]), gone);
        assert_eq!(fixture.resolve(&old).expect_err("stale").to_string(), gone);
        assert!(fixture.dispatched().is_empty());

        let reused = FakeNode { id, ..button("Seven", &["Press"]) };
        fixture.desktop().apps[0].children[0].children.push(reused);
        let new = fixture.query(json!({"query": "Seven"})).remove(0).r#ref;
        assert_eq!(fixture.act(json!(new), &["Press"]).expect("acts").action, "Press");
        assert_eq!(fixture.refusal(json!(old), &["Press"]), gone);
        assert_eq!(fixture.dispatched().len(), 1);
    }

    #[test]
    fn an_element_destroyed_while_its_actions_are_read_is_not_acted_on() {
        let mut fixture = Fixture::new(vec![kcalc(vec![button("Seven", &["Press"])])]);
        let reference = fixture.query(json!({"query": "Seven"})).remove(0).r#ref;
        fixture.desktop().destroy_on = Some("GetName");
        assert_eq!(
            fixture.refusal(json!(reference), &["Press"]),
            format!("Stale ref {reference} (element no longer exists); re-run element_query.")
        );
        assert!(fixture.dispatched().is_empty());
    }

    #[test]
    fn removal_signals_kill_exactly_what_they_name() {
        let state = |name: &str, set: i32| {
            Message::signal("/node/1", "org.a11y.atspi.Event.Object", "StateChanged")
                .sender(":1.1")
                .build(&(name, set, 0_i32, Variant::from(0_i32), (":1.1", "/root")))
        };
        let owner = |name: &str, new: &str| {
            Message::signal("/org/freedesktop/DBus", "org.freedesktop.DBus", "NameOwnerChanged")
                .build(&(name, ":1.1", new))
        };
        for (signal, expected) in [
            (Ok(removal(":1.1", 1)), [true, false, false]),
            (state("defunct", 1), [true, false, false]),
            (state("defunct", 0), [false; 3]),
            (state("focused", 1), [false; 3]),
            (owner(":1.1", ""), [true, true, false]),
            (owner(":1.1", ":1.3"), [false; 3]),
        ] {
            let signal = signal.expect("valid signal");
            let objects = Objects::default();
            let nodes = [(":1.1", "/node/1"), (":1.1", "/node/2"), (":1.2", "/node/1")]
                .map(|(bus_name, path)| objects.node(bus_name, path));
            objects.apply(&signal);
            assert_eq!(nodes.each_ref().map(Node::is_dead), expected, "{signal:?}");
            assert!(!objects.node(":1.1", "/node/1").is_dead(), "a later object is alive");
        }
    }

    #[test]
    fn malformed_refs_name_the_expected_shape() {
        for reference in
            ["", "E1.2 ", "E1.2", "1.2", "x e1.2", "e1", "e1.", "e.1", "e1.x", "e1.2x", "e1.2.3"]
        {
            assert_eq!(
                check_generation(reference, 1),
                Err(Error::invalid(format!(
                    "Malformed ref '{reference}': refs look like e<generation>.<n>, as \
                     element_query returns them.\nRe-run element_query and copy a ref."
                )))
            );
        }
    }

    fn ref_entry() -> RefEntry {
        let node = Objects::default().node(":1.1", "/node");
        RefEntry {
            node: node.clone(),
            role: "panel".to_owned(),
            app: "app".to_owned(),
            depth: 0,
            application: node,
            toplevel: None,
        }
    }

    #[test]
    fn the_least_recently_used_ref_is_evicted() {
        let entry = ref_entry();
        let mut table = RefTable::new(3, 3);
        for _ in 0..3 {
            table.mint(entry.clone());
        }
        assert!(table.resolve("e3.1").is_ok());
        assert_eq!(table.mint(entry), "e3.4");
        assert!(table.resolve("e3.1").is_ok());
        assert_eq!(
            table.resolve("e3.2").err().as_deref(),
            Some(
                "Stale ref e3.2 (evicted from the ref table or never issued); \
                 re-run element_query."
            )
        );
        assert!(table.resolve("e3.3").is_ok());
        assert!(table.resolve("e3.01").is_err(), "refs are compared as text");
    }

    // ── Actions ──────────────────────────────────────────────────────────

    #[test]
    fn refusals_list_the_exposed_actions() {
        let mut fixture = Fixture::new(vec![kcalc(vec![
            button("Seven", &["Press", "SetFocus"]),
            button("Seventy", &["Press"]),
            node("Seven", "label", Vec::new()),
        ])]);
        let reference = fixture.query(json!({"query": "Seven"})).remove(0).r#ref;
        assert_eq!(
            fixture.refusal(json!(reference), &["Pre"]),
            "Element e1.1 [button] \"Seven\" has no AT-SPI action 'Pre'; it exposes: Press, \
             SetFocus.\nUse one of those action names."
        );
        assert_eq!(
            fixture.refusal(json!({"query": "seven", "app": "kcalc"}), &["Toggle"]),
            "No element matching query='seven', app='kcalc' exposes AT-SPI action 'Toggle'. \
             Matching elements expose: Press, SetFocus.\n\
             Use one of those action names, or check the locator with element_query."
        );
        assert_eq!(
            fixture.refusal(json!({"role": "label"}), &["Press", "click"]),
            "No element matching role='label' exposes any AT-SPI action in ['Press', 'click']. \
             Matching elements expose: (none).\n\
             Use one of those action names, or check the locator with element_query."
        );
        assert_eq!(
            fixture.refusal(json!({"query": "seven"}), &["PRESS"]),
            "Refused ambiguous AT-SPI action: 2 elements matching query='seven' expose 'PRESS': \
             [button] \"Seven\" in kcalc (e1.4); [button] \"Seventy\" in kcalc (e1.5)\n\
             Narrow the locator (role, states, app) or act on one ref."
        );
        assert!(fixture.dispatched().is_empty());
        // The refusal's refs are usable.
        assert_eq!(fixture.act(json!("e1.4"), &["press"]).expect("acts").action, "Press");
        assert_eq!(fixture.dispatched(), [("Seven".to_owned(), "Press".to_owned())]);
    }

    #[test]
    fn the_first_available_action_is_invoked_once_per_element() {
        for (available, wanted, chosen) in [
            (&["Press", "Press"][..], &["Press"][..], "Press"),
            (&["press", "PRESS"], &["Press"], "press"),
            (&["click", "Press", "click"], &["Press", "click"], "Press"),
            (&["click", "click"], &["Press", "click"], "click"),
        ] {
            let mut fixture = Fixture::new(vec![kcalc(vec![button("Save As", available)])]);
            let invoked = fixture.act(json!({"query": "save as"}), wanted).expect("acts");
            assert_eq!((invoked.action.as_str(), invoked.error), (chosen, None));
            assert_eq!(fixture.dispatched(), [("Save As".to_owned(), chosen.to_owned())]);
        }

        // Repeated actions of one element are one candidate; equally named elements are not.
        let twin = || button("Save As", &["click", "Press", "click"]);
        let mut fixture = Fixture::new(vec![kcalc(vec![twin(), twin()])]);
        let save_as = json!({"query": "save as"});
        let refusal = fixture.refusal(save_as.clone(), &["Press", "click"]);
        assert!(refusal.starts_with("Refused ambiguous AT-SPI action: 2 elements "), "{refusal}");
        let refusal = fixture.refusal(save_as, &["Toggle"]);
        assert!(refusal.contains("Matching elements expose: click, Press.\n"), "{refusal}");
    }

    #[test]
    fn a_fallback_reports_the_action_it_invoked() {
        for (available, chosen) in
            [(&["click", "click"][..], "click"), (&["click", "Press"], "Press")]
        {
            for by_ref in [false, true] {
                let mut fixture = Fixture::new(vec![kcalc(vec![button("Save As...", available)])]);
                let locator = json!({"query": "save as", "match": "spoken", "app": "kcalc"});
                let address =
                    if by_ref { json!(fixture.query(locator).remove(0).r#ref) } else { locator };
                let wanted = &["Press", "click"];

                let confirmed = fixture.act(address.clone(), wanted).expect("acts");
                assert_eq!((confirmed.action.as_str(), confirmed.error), (chosen, None));

                fixture.desktop().refuse_actions = true;
                assert_eq!(
                    fixture.refusal(address.clone(), wanted),
                    format!(
                        "AT-SPI action '{chosen}' matched one element but the application \
                         reported failure."
                    )
                );
                let once = ("Save As...".to_owned(), chosen.to_owned());
                assert_eq!(fixture.dispatched(), [once.clone(), once]);

                fixture.edit(|button| button.broken = Some("DoAction"));
                let unconfirmed = fixture.act(address, wanted).expect("was sent");
                assert_eq!(unconfirmed.action, chosen);
                assert!(unconfirmed.error.is_some());
            }
        }
    }

    #[test]
    fn an_unconfirmed_dispatch_is_data_and_a_refused_one_an_error() {
        let mut fixture = Fixture::new(vec![kcalc(vec![button("Seven", &["Press"])])]);
        fixture.desktop().refuse_actions = true;
        assert_eq!(
            fixture.refusal(json!({"query": "Seven"}), &["press"]),
            "AT-SPI action 'Press' matched one element but the application reported failure."
        );
        fixture.edit(|button| button.broken = Some("DoAction"));
        let invoked = fixture.act(json!({"query": "Seven"}), &["Press"]).expect("was sent");
        assert_eq!(invoked.error.as_deref(), Some("atspi_error: injected failure (1)"));
    }

    /// Buttons merge or drop a press while they still show the last one (#218).
    #[test]
    fn a_second_press_waits_for_the_first() {
        let eight = json!({"query": "Eight"});
        for (action, (_, time)) in [("Press", QT_PRESS), ("click", GTK_PRESS)] {
            let buttons = ["Seven", "Eight"].map(|name| button(name, &[action, "Toggle"]));
            let mut fixture = Fixture::new(vec![kcalc(buttons.into())]);
            let by_ref = json!(fixture.query(json!({"query": "Seven"})).remove(0).r#ref);
            let strict = json!({"query": "Seven"});
            for address in [&by_ref, &strict] {
                let start = Instant::now();
                fixture.act(address.clone(), &[action]).expect("acts");
                // The press of another button does not make it forget this one.
                fixture.act(eight.clone(), &[action]).expect("acts");
                fixture.act(address.clone(), &[action]).expect("acts");
                assert!(start.elapsed() >= time, "{:?}", start.elapsed());
                std::thread::sleep(time);
            }

            // What the first press shows counts for a strict search.
            fixture.act(strict.clone(), &[action]).expect("acts");
            let sent = fixture.dispatched().len();
            let desktop = fixture.desktop.clone();
            let opened = std::thread::spawn(move || {
                std::thread::sleep(time / 2);
                let mut desktop = desktop.lock().expect("no panic");
                desktop.apps[0].children[0].children.push(button("Seven", &[action]));
            });
            let refusal = fixture.refusal(strict, &[action]);
            opened.join().expect("no panic");
            assert!(refusal.starts_with("Refused ambiguous AT-SPI action: 2 "), "{refusal}");
            assert_eq!(fixture.dispatched().len(), sent);
        }

        // Nothing else waits. A slow machine can miss the time once, a wait always does.
        let buttons = ["Seven", "Eight"].map(|name| button(name, &["click", "Toggle"]));
        let mut fixture = Fixture::new(vec![kcalc(buttons.into())]);
        let [seven, eight] = ["Seven", "Eight"]
            .map(|name| json!(fixture.query(json!({"query": name})).remove(0).r#ref));
        let mut unhindered = || {
            std::thread::sleep(GTK_PRESS.1);
            let start = Instant::now();
            for (address, action) in [(&seven, "Toggle"), (&seven, "click"), (&eight, "click")] {
                fixture.act(address.clone(), &[action]).expect("acts");
            }
            start.elapsed() < GTK_PRESS.1
        };
        assert!((0..20).any(|_| unhindered()), "a first press waits");
    }

    fn nested(levels: usize) -> FakeNode {
        let inner = (0..levels - 2)
            .fold(button("Seven", &["Press"]), |inner, _| node("", "filler", vec![inner]));
        kcalc(vec![inner])
    }

    #[test]
    fn a_strict_search_fails_closed_below_depth_64() {
        let mut fixture = Fixture::new(vec![nested(64)]);
        let invoked = fixture.act(json!({"query": "Seven"}), &["press"]).expect("acts");
        assert_eq!(invoked.element.depth, 64);
        fixture.desktop().apps = vec![nested(65)];
        assert_eq!(
            fixture.refusal(json!({"query": "Seven"}), &["Press"]),
            "Incomplete discovery in application 'kcalc': accessibility subtree deeper than 64 \
             levels.\nSet app='kcalc' to scope the search."
        );
        assert_eq!(fixture.dispatched().len(), 1);
        assert_eq!(fixture.query(json!({"query": "Seven"}))[0].depth, 65);
    }

    #[test]
    fn a_strict_search_fails_closed_on_any_unreadable_element() {
        for (broken, what) in [
            ("GetRole", "element role"),
            ("Name", "element name"),
            ("Description", "element description"),
            ("ChildCount", "child count"),
        ] {
            let mut other = node("Other", "label", Vec::new());
            other.broken = Some(broken);
            let mut fixture = Fixture::new(vec![kcalc(vec![button("Seven", &["Press"]), other])]);
            assert_eq!(
                fixture.refusal(json!({"query": "Seven", "app": "kcalc"}), &["Press"]),
                format!(
                    "Incomplete discovery in application 'kcalc': could not read {what}: \
                     atspi_error: injected failure (1).\n\
                     Find the element with element_query, then act on its ref."
                )
            );
            assert!(fixture.dispatched().is_empty());
        }
    }

    // ── Window mapping ───────────────────────────────────────────────────

    /// Chromium's client rect excludes the shadow it draws inside its surface; AT-SPI reports the
    /// whole surface.
    fn chromium(id: &str, caption: &str) -> KWinWindow {
        window(3675, id, caption, [131, 8, 1018, 738], [115, -2, 1050, 780])
    }

    type Offsets = Vec<(Option<(i64, i64)>, &'static str)>;

    /// The mappings of application `pid` after a walk between the snapshots `before` and `after`.
    fn settled(
        proc: &Path,
        pid: i64,
        toplevels: &[(&str, [i64; 2])],
        before: &[KWinWindow],
        after: &[KWinWindow],
    ) -> Offsets {
        let toplevels: Vec<Option<Toplevel>> = toplevels
            .iter()
            .map(|(name, [width, height])| {
                Some(Toplevel { name: (*name).to_owned(), extents: Some([0, 0, *width, *height]) })
            })
            .collect();
        let (pids, mappings) = map_toplevels(proc, Some(pid), &toplevels, Some(before));
        let mut windows = AppWindows { toplevels: Vec::new(), mappings, pids };
        windows.settle(proc, before, Some(after));
        windows.mappings.into_iter().map(|mapping| (mapping.offset, mapping.reason)).collect()
    }

    fn offsets(toplevels: &[(&str, [i64; 2])], kwin: &[KWinWindow]) -> Offsets {
        settled(Path::new(PROC), 3675, toplevels, kwin, kwin)
    }

    #[test]
    fn toplevels_map_to_exactly_one_window() {
        let size = [1050, 780];
        let hello = "Hello Probe - Chromium";
        // Through the buffer, with a hidden popup left alone.
        assert_eq!(
            offsets(&[(hello, size), ("", [856, 88])], &[chromium("w1", hello)]),
            [(Some((115, -2)), ""), (None, "no-kwin-window")]
        );
        // Two windows of one size and caption leave nothing to tell them apart.
        assert_eq!(
            offsets(
                &[(hello, size), ("", [856, 88])],
                &[chromium("w1", hello), chromium("w2", hello)]
            ),
            [(None, "ambiguous"), (None, "no-kwin-window")]
        );
        // Their captions do.
        let other = window(3675, "w2", hello, [400, 300, 1018, 738], [384, 290, 1050, 780]);
        assert_eq!(
            offsets(
                &[("example.org - Chromium", size), (hello, size)],
                &[chromium("w1", "example.org - Chromium"), other]
            ),
            [(Some((115, -2)), ""), (Some((384, 290)), "")]
        );
        // A caption-only miss must not leave its window to an unnamed sibling.
        let error_page = "x.invalid - Network error - Chromium";
        let kwin = [chromium("w1", "x.invalid - Chromium")];
        assert_eq!(offsets(&[(error_page, size)], &kwin), [(None, "no-kwin-window")]);
        for size in [[1018, 738], size] {
            let (named, unnamed) = ((error_page, size), ("", size));
            let (miss, unsafe_match) = ((None, "no-kwin-window"), (None, "ambiguous-window-match"));
            assert_eq!(offsets(&[named, unnamed], &kwin), [miss, unsafe_match]);
            assert_eq!(offsets(&[unnamed, named], &kwin), [unsafe_match, miss]);
        }
        // A match through the client geometry does not hide one through the buffer: the error
        // page's client rect has the size of the loaded frame.
        let loaded = "example.org - Chromium";
        let error = window(3675, "error", loaded, [800, 200, 1050, 780], [784, 190, 1082, 822]);
        assert_eq!(
            offsets(
                &[(loaded, size), ("example.org - Network error - Chromium", [1082, 822])],
                &[chromium("loaded", loaded), error]
            ),
            [(None, "ambiguous"), (None, "no-kwin-window")]
        );
        // One ambiguous top-level unmaps the siblings that did match.
        let plain = |id, caption, rect| window(3675, id, caption, rect, rect);
        assert_eq!(
            offsets(
                &[("Calculator", [400, 500]), ("Untitled", [300, 200])],
                &[
                    plain("w1", "Calculator", [100, 200, 400, 500]),
                    plain("w2", "Untitled", [600, 200, 300, 200]),
                    plain("w3", "Untitled", [900, 200, 300, 200]),
                ]
            ),
            [(None, "ambiguous-window-match"), (None, "ambiguous")]
        );
        // The client origin wins when the client geometry matches too.
        let decorated = window(3675, "w1", "Calculator", [100, 200, 400, 500], [90, 190, 400, 500]);
        assert_eq!(offsets(&[("Calculator", [400, 500])], &[decorated]), [(Some((100, 200)), "")]);
    }

    #[test]
    fn a_window_change_during_the_walk_unmaps_the_app() {
        let proc = Path::new(PROC);
        let hello = "Hello Probe - Chromium";
        let toplevels = [(hello, [1050, 780])];
        let before = [chromium("w1", hello)];
        let grown = [window(3675, "w1", hello, [131, 8, 1018, 738], [110, -7, 1060, 790])];
        assert_eq!(settled(proc, 3675, &toplevels, &before, &before), [(Some((115, -2)), "")]);
        assert_eq!(settled(proc, 3675, &toplevels, &before, &grown), [(None, "windows-changed")]);

        // The desktops count too, though not their order.
        let toplevels = [("KCalc", [400, 500])];
        let both = |ids: [&str; 2]| ids.map(str::to_owned).to_vec();
        let base = KWinWindow { desktops: both(["d1", "d2"]), ..kcalc_window() };
        for (after, expected) in [
            (KWinWindow { desktops: both(["d2", "d1"]), ..base.clone() }, (Some((150, 120)), "")),
            (
                KWinWindow { desktops: vec!["d2".to_owned()], ..base.clone() },
                (None, "windows-changed"),
            ),
            (
                KWinWindow { current_desktop: Some("d2".to_owned()), ..base.clone() },
                (None, "windows-changed"),
            ),
            (KWinWindow { on_all_desktops: true, ..base.clone() }, (None, "windows-changed")),
            (KWinWindow { on_current_activity: false, ..base.clone() }, (None, "windows-changed")),
        ] {
            let before = std::slice::from_ref(&base);
            let context = format!("{after:?}");
            let actual = settled(proc, base.pid, &toplevels, before, &[after]);
            assert_eq!(actual, [expected], "{context}");
        }
    }

    // ── Flatpak ──────────────────────────────────────────────────────────

    const BETTERBIRD_SCOPE: &str = "app-flatpak-eu.betterbird.Betterbird-4142079893.scope";
    const OTHER_SCOPE: &str = "app-flatpak-org.mozilla.Thunderbird-1234567890.scope";

    /// A `/proc` with the given processes: pid, name and systemd unit.
    fn fake_proc(processes: &[(i64, &str, &str)]) -> tempfile::TempDir {
        let root = tempfile::tempdir().expect("a directory");
        for (pid, comm, unit) in processes {
            let process = root.path().join(pid.to_string());
            std::fs::create_dir(&process).expect("a new pid");
            std::fs::write(process.join("comm"), format!("{comm}\n")).expect("writes");
            let slice = "/user.slice/user-1000.slice/user@1000.service/app.slice";
            std::fs::write(process.join("cgroup"), format!("0::{slice}/{unit}\n")).expect("writes");
        }
        root
    }

    #[test]
    fn a_flatpak_proxy_owns_the_windows_of_its_own_instance() {
        let caption = "Inbox - Betterbird";
        let toplevels = [(caption, [1200, 800])];
        let inbox = |pid, id, x| {
            let rect = [x, 20, 1200, 800];
            window(pid, id, caption, rect, rect)
        };
        let proc = fake_proc(&[
            (287_882, "xdg-dbus-proxy", BETTERBIRD_SCOPE),
            (287_894, "betterbird", BETTERBIRD_SCOPE),
            (287_895, "betterbird", BETTERBIRD_SCOPE),
            (300, "thunderbird", OTHER_SCOPE),
        ]);
        let own = inbox(287_894, "w1", 10);
        let foreign = inbox(300, "w2", 500);
        let mapped = (Some((10, 20)), "");
        let changed = (None, "windows-changed");
        let settle = |before: &[KWinWindow], after: &[KWinWindow]| {
            settled(proc.path(), 287_882, &toplevels, before, after)
        };

        // A window of another instance is never a candidate, whatever its caption and size.
        let kwin = [own.clone(), foreign.clone()];
        assert_eq!(settle(&kwin, &kwin), [mapped]);
        assert_eq!(window_pids(proc.path(), 287_882, &kwin), BTreeSet::from([287_882, 287_894]));

        // Stability follows the owner of the window, resolved again on the second snapshot.
        let before = std::slice::from_ref(&own);
        assert_eq!(settle(before, &[inbox(287_894, "w1", 40)]), [changed]);
        assert_eq!(settle(before, &[own.clone(), inbox(287_895, "w2", 500)]), [changed]);
        assert_eq!(settle(before, &[own.clone(), foreign]), [mapped]);
    }

    #[test]
    fn other_pids_without_windows_get_no_alias() {
        let rect = [10, 20, 1200, 800];
        let kwin = [window(200, "w1", "Inbox", rect, rect)];
        for (comm, unit) in [
            // In the sandbox, but not its proxy.
            ("helper", BETTERBIRD_SCOPE),
            // A proxy outside of a Flatpak instance.
            ("xdg-dbus-proxy", "session-2.scope"),
        ] {
            let proc = fake_proc(&[(100, comm, unit), (200, "app", unit)]);
            assert_eq!(window_pids(proc.path(), 100, &kwin), BTreeSet::from([100]), "{comm}");
            assert_eq!(
                settled(proc.path(), 100, &[("Inbox", [1200, 800])], &kwin, &kwin),
                [(None, "no-kwin-window")],
                "{comm}"
            );
        }
    }

    // ── Click rectangles ─────────────────────────────────────────────────

    /// A menu item with `states` and window-local `extents`, placed through `mapping`.
    fn place(states: &[&str], extents: Option<[i64; 4]>, mapping: &Mapping<'_>) -> UIElement {
        let element = serde_json::from_value(json!({
            "ref": "e1.7", "role": "menu item", "name": "About KCalc", "description": "About it",
            "states": states, "depth": 2, "app": "kcalc", "window_id": null, "child_count": 0,
            "rect": null, "unavailable": null, "actions": ["Press"], "text": "About",
            "value": null, "value_max": null
        }))
        .expect("an element");
        let mut found = Found { element, extents, toplevel: None, entry: ref_entry() };
        let before = found.element.clone();
        found.place(mapping);
        // Everything but the position is still reported.
        let UIElement { window_id, rect, unavailable, .. } = found.element.clone();
        assert_eq!(found.element, UIElement { window_id, rect, unavailable, ..before });
        found.element
    }

    fn mapped(window: &KWinWindow) -> Mapping<'_> {
        Mapping { window: Some(window), reason: "", offset: Some((150, 120)) }
    }

    const EXTENTS: Option<[i64; 4]> = Some([4, 61, 100, 20]);
    const ON_SCREEN: [&str; 2] = ["visible", "showing"];

    #[test]
    fn a_click_rectangle_needs_a_visible_and_showing_element() {
        let window = kcalc_window();
        let hidden = KWinWindow { desktops: vec!["d2".to_owned()], ..window.clone() };
        for (states, reason) in [
            (&[][..], "not-showing"),
            (&["visible"], "not-showing"),
            (&["showing"], "not-visible"),
            (&["enabled", "sensitive"], "not-showing"),
        ] {
            // The state is named even when the window is on another desktop too.
            for window in [&window, &hidden] {
                let element = place(states, EXTENTS, &mapped(window));
                assert_eq!(element.rect, None, "{states:?}");
                assert_eq!(element.unavailable.as_deref(), Some(reason), "{states:?}");
                assert_eq!(element.window_id.as_deref(), Some("w1"));
            }
        }
        let element = place(&ON_SCREEN, EXTENTS, &mapped(&window));
        assert_eq!(element.rect, Some(Rect { x: 154, y: 181, width: 100, height: 20 }));
        assert_eq!(element.unavailable, None);
        assert_eq!(element.window_id.as_deref(), Some("w1"));
    }

    #[test]
    fn a_click_rectangle_needs_a_window_on_the_current_desktop() {
        for (desktops, current, on_all_desktops, reason) in [
            (&["d1"][..], Some("d1"), false, None),
            (&["d1", "d2"], Some("d1"), false, None),
            (&["d2"], Some("d1"), false, Some("inactive-desktop")),
            (&[], Some("d1"), true, None),
            (&[], None, true, None),
            (&[], Some("d1"), false, Some("desktop-unavailable")),
            (&["d1"], None, false, Some("desktop-unavailable")),
            (&["d1"], Some(""), false, Some("desktop-unavailable")),
        ] {
            let window = KWinWindow {
                desktops: desktops.iter().map(|&id| id.to_owned()).collect(),
                current_desktop: current.map(str::to_owned),
                on_all_desktops,
                ..kcalc_window()
            };
            let element = place(&ON_SCREEN, EXTENTS, &mapped(&window));
            assert_eq!(element.unavailable.as_deref(), reason, "{window:?}");
            assert_eq!(element.rect.is_some(), reason.is_none(), "{window:?}");
            assert_eq!(element.window_id.as_deref(), Some("w1"));
        }
    }

    #[test]
    fn a_click_rectangle_needs_a_window_on_the_current_activity() {
        for on_all_desktops in [false, true] {
            let window =
                KWinWindow { on_current_activity: false, on_all_desktops, ..kcalc_window() };
            let element = place(&ON_SCREEN, EXTENTS, &mapped(&window));
            assert_eq!(element.rect, None);
            assert_eq!(element.unavailable.as_deref(), Some("inactive-activity"));
            assert_eq!(element.window_id.as_deref(), Some("w1"));
        }
    }

    #[test]
    fn extents_then_mapping_then_state_explain_a_missing_rectangle() {
        let hidden = KWinWindow { desktops: vec!["d2".to_owned()], ..kcalc_window() };
        for states in [&[][..], &["showing"], &ON_SCREEN] {
            for mapping in [mapped(&hidden), Mapping::failed("ambiguous")] {
                for (extents, reason) in
                    [(None, "no-extents"), (Some([4, 61, 0, 20]), "empty-extents")]
                {
                    let element = place(states, extents, &mapping);
                    assert_eq!(element.rect, None);
                    assert_eq!(element.unavailable.as_deref(), Some(reason), "{states:?}");
                }
            }
            for (mapping, reason) in [
                ("ambiguous", "ambiguous"),
                ("no-kwin-window", "no-kwin-window"),
                ("windows-changed", "windows-changed"),
                ("kwin-query-failed", "kwin-query-failed"),
                ("", "unmapped"),
            ] {
                let element = place(states, EXTENTS, &Mapping::failed(mapping));
                assert_eq!((element.rect, element.window_id), (None, None));
                assert_eq!(element.unavailable.as_deref(), Some(reason), "{states:?}");
            }
        }
    }

    #[test]
    fn captions_match_exactly_or_with_the_app_suffix() {
        for (caption, name, expected) in [
            // KWrite 26.08 names its frame with two spaces, KWrite 25.04 without the app.
            ("file.txt — KWrite", "file.txt  — KWrite", true),
            ("file.txt — KWrite", "file.txt ", true),
            ("Open File — KWrite", "Open File", true),
            ("Calculator", "Calculator", true),
            ("other.txt — KWrite", "file.txt  — KWrite", false),
            ("other.txt — KWrite", "file.txt ", false),
            ("file.txt — Kate", "file.txt  — KWrite", false),
            ("Document 2 — KWrite", "Document", false),
            ("file.txt.bak — KWrite", "file.txt", false),
            ("", "Document", true),
            ("file.txt — KWrite", "  ", true),
        ] {
            assert_eq!(caption_consistent(caption, name), expected, "{caption} / {name}");
        }
    }

    #[test]
    fn only_flatpak_instance_scopes_alias_pids() {
        let slice = "/user.slice/user-1000.slice/user@1000.service/app.slice";
        for (unit, expected) in [
            ("app-flatpak-eu.betterbird.Betterbird-4142079893.scope", true),
            ("app-flatpak-eu.betterbird.Betterbird.scope", false),
            ("session-2.scope", false),
        ] {
            assert_eq!(is_flatpak_scope(&format!("{slice}/{unit}")), expected, "{unit}");
        }
    }
}
