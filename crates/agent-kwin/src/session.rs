//! KWin Wayland sessions.
//!
//! - Virtual sessions: a private D-Bus daemon and `kwin_wayland --virtual` under our supervisor.
//! - Live sessions: attached to a KWin that is already running (real desktop or container).

use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read, Seek, SeekFrom};
use std::mem;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{ChildStdout, Command, Stdio};
use std::slice;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::getuid;
use zbus::{DynamicType, Message, OwnedVariant, Variant};

use crate::bus::{Bus, BusError};
use crate::deps;
use crate::error::{Error, Result};
use crate::lockfile::{ExclusiveLock, POLL_INTERVAL, SharedLock};
use crate::models::{AppEntry, AppLogResult, HomeMode, KeptPaths, Retention, SessionKind};
use crate::process::{self, Child, Exec, KILL_GRACE, Registry, TERM_GRACE};
use crate::progress;
use crate::pyfmt::repr_str;
use crate::sound;
use crate::supervisor::{DATA_DIR, Options, RUNTIME_DIR_VARIABLE, SERVICE_DIR_PREFIX};

pub(crate) const A11Y_BUS_NAME: &str = "org.a11y.Bus";
pub(crate) const A11Y_BUS_PATH: &str = "/org/a11y/bus";
/// `IsEnabled` of this interface is the switch toolkits read to decide whether to expose an
/// accessibility tree. Firefox follows it at runtime; a stock Plasma session leaves it false.
pub(crate) const A11Y_STATUS_INTERFACE: &str = "org.a11y.Status";
pub(crate) const ATSPI_REGISTRY_BUS_NAME: &str = "org.a11y.atspi.Registry";
/// The operator's opt-in to run the accessibility launcher in the server's own security domain.
pub(crate) const ATSPI_DIRECT_START_ENV: &str = "AGENT_KWIN_ATSPI_DIRECT_START";

/// Bound of one whole D-Bus exchange about accessibility, so that a stalled bus never holds the registry
/// lock or the server exit longer.
const A11Y_CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Upper bound of the startup handshake. The supervisor bounds its own steps and reports first
/// in practice; this covers what it cannot report, such as being killed.
const STARTUP_READ_TIMEOUT: Duration = Duration::from_secs(60);
const SOCKET_TIMEOUT: Duration = Duration::from_secs(10);
/// Time the session's group gets after SIGTERM, and again after SIGKILL.
const SESSION_STOP_GRACE: Duration = Duration::from_secs(5);
/// Stdout is diagnostics, not a stream: only this much of it is kept.
const MAX_STDOUT_TAIL: usize = 4096;
/// How much of the end of stderr, where the reason of a failure is, an error contains.
const MAX_STDERR_TAIL: u64 = 4096;

type Vars = BTreeMap<OsString, OsString>;

/// Configuration of a virtual session.
///
/// `home` and `retention` are fixed at start: what `stop` removes is registered for removal
/// right when it is created, so every exit path keeps the same directories.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionConfig {
    pub screen_width: i64,
    pub screen_height: i64,
    pub enable_clipboard: bool,
    /// `Isolated` gives launched apps a private temporary HOME with XDG dirs; `Host` keeps the
    /// host HOME (KWin still gets a temporary XDG_CONFIG_HOME).
    pub home: HomeMode,
    pub retention: Retention,
    pub extra_env: BTreeMap<String, String>,
    pub output_count: i64,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            screen_width: 1920,
            screen_height: 1080,
            enable_clipboard: false,
            home: HomeMode::Host,
            retention: Retention::default(),
            extra_env: BTreeMap::new(),
            output_count: 1,
        }
    }
}

/// Runtime information about a session.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunningInfo {
    pub dbus_address: String,
    pub wayland_socket: String,
    /// The leader of a virtual session's process group; 0 for a live session.
    pub kwin_pid: i64,
    pub screenshot_dir: PathBuf,
    pub home_dir: Option<PathBuf>,
    /// The runtime directory of a virtual session's services, its sound server included.
    pub service_dir: Option<PathBuf>,
    /// Degraded-but-running conditions, such as a failed AT-SPI bus activation.
    pub startup_warnings: Vec<String>,
}

/// A launched application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    pub pid: i64,
    pub command: String,
    pub log_path: PathBuf,
}

/// The environment of a program or client that belongs to the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEnv {
    pub vars: BTreeMap<OsString, OsString>,
    runtime_dir: PathBuf,
    wayland_socket: PathBuf,
}

impl SessionEnv {
    pub fn new(vars: BTreeMap<OsString, OsString>) -> Self {
        let get = |name: &str| vars.get(OsStr::new(name)).cloned();
        let display = get("WAYLAND_DISPLAY").unwrap_or_default();
        let runtime_dir = runtime_dir(get(RUNTIME_DIR_VARIABLE));
        let wayland_socket = runtime_dir.join(display);
        Self { vars, runtime_dir, wayland_socket }
    }

    /// The session bus address, or `""` for the default bus.
    pub fn dbus_address(&self) -> &str {
        let address = self.vars.get(OsStr::new("DBUS_SESSION_BUS_ADDRESS"));
        address.and_then(|address| address.to_str()).unwrap_or_default()
    }

    pub fn runtime_dir(&self) -> &Path {
        &self.runtime_dir
    }

    /// Absolute path of the compositor's socket.
    pub fn wayland_socket(&self) -> &Path {
        &self.wayland_socket
    }
}

/// The session the engine works on.
#[derive(Debug)]
pub enum Session {
    Virtual(VirtualSession),
    Live(LiveSession),
}

impl Session {
    /// Start an isolated session. Startup is reported as progress steps 1-3 (KWin started, KWin
    /// ready, Wayland socket ready) out of `progress_total`, so the caller can append its own.
    ///
    /// A failed start leaves nothing behind except a home that `retention` keeps.
    pub fn start_virtual(config: SessionConfig, progress_total: f64) -> Result<Self> {
        deps::require("kwin_wayland")?;
        deps::require("dbus-daemon")?;
        let host = Host {
            registry: Arc::clone(process::registry()),
            temp_dir: process::temp_dir()?.to_owned(),
            runtime_dir: runtime_dir(env::var_os(RUNTIME_DIR_VARIABLE)),
        };
        // Read from the server's environment, never from what a client can set for a session.
        let atspi_direct_start =
            env::var_os(ATSPI_DIRECT_START_ENV).is_some_and(|value| value == "1");
        let options = |wayland_socket: &Path, service_dir: &Path| Options {
            wayland_socket: wayland_socket.to_owned(),
            service_dir: service_dir.to_owned(),
            width: config.screen_width,
            height: config.screen_height,
            output_count: config.output_count,
            atspi_direct_start,
            private_data: config.home == HomeMode::Host,
        };
        VirtualSession::start(&host, &config, progress_total, |wayland_socket, service_dir| {
            let mut command = process::own_command("__supervisor");
            command.args(options(wayland_socket, service_dir).to_args());
            Ok(command)
        })
        .map(Self::Virtual)
    }

    /// Attach to a running KWin, whose lifecycle stays its own.
    ///
    /// Only `retention.artifacts` applies. The caller registers `screenshot_dir` with the
    /// process registry unless it is retained.
    pub fn connect_live(
        dbus_address: String,
        wayland_socket: String,
        screenshot_dir: PathBuf,
        retention: Retention,
    ) -> Self {
        let registry = Arc::clone(process::registry());
        let info =
            RunningInfo { dbus_address, wayland_socket, screenshot_dir, ..RunningInfo::default() };
        Self::Live(LiveSession { info, retention, apps: Apps::new(registry), stopped: false })
    }

    pub fn kind(&self) -> SessionKind {
        match self {
            Self::Virtual(_) => SessionKind::Virtual,
            Self::Live(_) => SessionKind::Live,
        }
    }

    pub fn is_running(&mut self) -> bool {
        match self {
            Self::Virtual(session) => session.is_running(),
            Self::Live(session) => !session.stopped,
        }
    }

    pub fn info(&self) -> &RunningInfo {
        match self {
            Self::Virtual(session) => &session.info,
            Self::Live(session) => &session.info,
        }
    }

    /// The server's environment pointed at this session.
    pub fn env(&self) -> SessionEnv {
        SessionEnv::new(session_vars(env::vars_os().collect(), self.info()))
    }

    /// What broke since the start without ending the session.
    pub fn loss(&self) -> Option<&'static str> {
        let Self::Virtual(session) = self else { return None };
        session.info.service_dir.as_deref().and_then(|dir| session.sound.loss(dir))
    }

    /// Launch an application in the session, its output going to a log file.
    pub fn launch_app(
        &mut self,
        argv: &[String],
        extra_env: &BTreeMap<String, String>,
    ) -> Result<App> {
        if !self.is_running() {
            return Err(Error::runtime("Session is not running"));
        }
        let host = env::vars_os().collect();
        match self {
            Self::Virtual(session) => {
                let vars = virtual_app_vars(host, &session.info, extra_env);
                session.apps.launch(argv, vars, &session.info.screenshot_dir)
            }
            Self::Live(session) => {
                let vars = live_app_vars(host, &session.info, extra_env);
                session.apps.launch(argv, vars, &session.info.screenshot_dir)
            }
        }
    }

    fn launched(&mut self) -> &mut Apps {
        match self {
            Self::Virtual(session) => &mut session.apps,
            Self::Live(session) => &mut session.apps,
        }
    }

    /// Every app launched through this session, in launch order, with its state.
    pub fn apps(&mut self) -> Vec<AppEntry> {
        self.launched().entries()
    }

    /// The last `last_n_lines` lines (0 = all) of an app's captured stdout and stderr.
    pub fn read_app_log(&mut self, pid: i64, last_n_lines: i64) -> Result<AppLogResult> {
        self.launched().read_log(pid, last_n_lines)
    }

    /// Keep accessibility on until `stop()`; false when it was already on. It goes off again with
    /// the last client that needs it, unless it was on before the first one.
    pub fn enable_accessibility(&mut self) -> Result<bool> {
        let dbus_address = &self.info().dbus_address;
        let registry = process::registry();
        // Before the switch is read: another client may be about to turn it off. Recorded in the
        // registry, so an exit while a tool is busy releases it too.
        let claim = AccessibilityClaim::new(dbus_address, self.env().runtime_dir())?;
        registry.claim_accessibility(claim)?;
        if accessibility_enabled(dbus_address)? {
            return Ok(false);
        }
        registry.switch_accessibility_on(dbus_address)?;
        Ok(true)
    }

    /// Stop everything the session started.
    pub fn stop(&mut self) -> Stopped {
        match self {
            Self::Virtual(session) => session.stop(),
            Self::Live(session) => session.stop(),
        }
    }
}

/// What is left of a stopped session.
#[derive(Debug, Default)]
pub struct Stopped {
    /// The retained directories that still exist.
    pub kept: KeptPaths,
    /// One for each temporary path that could not be removed.
    pub warnings: Vec<String>,
}

/// Where sessions keep their resources.
struct Host {
    registry: Arc<Registry>,
    temp_dir: PathBuf,
    runtime_dir: PathBuf,
}

#[derive(Debug)]
pub struct VirtualSession {
    info: RunningInfo,
    retention: Retention,
    apps: Apps,
    registry: Arc<Registry>,
    /// The supervisor, once spawned.
    supervisor: Option<Child>,
    /// Registered paths that `stop` removes.
    owned_paths: Vec<PathBuf>,
    sound: sound::Available,
    stopped: bool,
}

impl VirtualSession {
    fn start(
        host: &Host,
        config: &SessionConfig,
        progress_total: f64,
        supervisor: impl FnOnce(&Path, &Path) -> io::Result<Command>,
    ) -> Result<Self> {
        if !host.runtime_dir.is_dir() {
            return Err(Error::Runtime(format!(
                "No runtime directory: {} does not exist.\n\
                 Set {RUNTIME_DIR_VARIABLE} to an existing directory that only you can access.",
                repr_str(&host.runtime_dir.to_string_lossy())
            )));
        }
        let mut session = Self {
            info: RunningInfo::default(),
            retention: config.retention,
            apps: Apps::new(Arc::clone(&host.registry)),
            registry: Arc::clone(&host.registry),
            supervisor: None,
            owned_paths: Vec::new(),
            sound: sound::Available::default(),
            stopped: false,
        };
        match session.boot(host, config, progress_total, supervisor) {
            Ok(()) => Ok(session),
            Err(error) => {
                session.stop();
                Err(error)
            }
        }
    }

    /// Have `path` removed by `stop`, or by the registry when `stop` cannot run.
    fn own(&mut self, path: PathBuf) -> Result<()> {
        self.registry.register_temp_dir(&path)?;
        self.owned_paths.push(path);
        Ok(())
    }

    fn boot(
        &mut self,
        host: &Host,
        config: &SessionConfig,
        progress_total: f64,
        supervisor: impl FnOnce(&Path, &Path) -> io::Result<Command>,
    ) -> Result<()> {
        let total = Some(progress_total);
        // The compositor must not read the host's config dir, so it gets the isolated home's or
        // a throwaway one. XDG_DATA_HOME and XDG_CACHE_HOME of a host home are deliberately not
        // isolated: Qt aborts when a standard data dir does not exist.
        let config_dir = if config.home == HomeMode::Isolated {
            let home = make_temp_dir(&host.temp_dir, "agent-kwin-home-")?;
            self.info.home_dir = Some(home.clone());
            if !config.retention.home {
                self.own(home.clone())?;
            }
            for subdir in [".config", ".local/share", ".local/state", ".cache"] {
                fs::create_dir_all(home.join(subdir))?;
            }
            home.join(".config")
        } else {
            let dir = make_temp_dir(&host.temp_dir, "agent-kwin-config-")?;
            self.own(dir.clone())?;
            dir
        };
        write_deterministic_session_config(&config_dir)?;

        let (service_dir, id) = make_service_dir(&host.runtime_dir)?;
        self.own(service_dir.clone())?;
        self.info.wayland_socket = format!("wayland-agent-kwin-{id}");
        let socket_path = host.runtime_dir.join(&self.info.wayland_socket);
        self.own(socket_path.clone())?;
        self.own(socket_path.with_extension("lock"))?;
        if config.home == HomeMode::Isolated {
            // Apps and dconf-service have the same settings. It flags a change in its runtime
            // directory and apps look in theirs, so without this they keep the old value.
            let flags = host.runtime_dir.join("dconf");
            match fs::DirBuilder::new().mode(0o700).create(&flags) {
                Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                    return Err(process::os_error(&error, &flags));
                }
                _ => symlink(&flags, service_dir.join("dconf"))?,
            }
        } else {
            fs::create_dir(service_dir.join(DATA_DIR))?;
        }

        // stderr goes to a file, not a pipe: once nobody drains a pipe, a descendant blocks on
        // it forever. The file is also the diagnostic source when startup fails.
        let mut stderr = tempfile::tempfile_in(&host.temp_dir)?;
        let vars = compositor_vars(
            env::vars_os().collect(),
            self.info.home_dir.as_deref(),
            &config_dir,
            &service_dir,
            &config.extra_env,
        );
        let mut command = supervisor(&socket_path, &service_dir)?;
        command
            .env_clear()
            .envs(vars)
            // stdin is the MCP server's JSON-RPC transport; no descendant may read from it.
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(stderr.try_clone()?);
        let registry = &self.registry;
        let child = self.supervisor.insert(registry.spawn(&mut command)?);
        progress::report(1.0, total, Some("Starting KWin"));

        let startup = read_startup_output(registry, child, total);
        // Without READY the start has already failed, so the socket is only probed to pick the
        // reason instead of waiting for it.
        let socket_ready = if startup.ready {
            progress::report(2.0, total, Some("KWin ready"));
            wait_for_socket(registry, child, &socket_path)
        } else {
            socket_path.exists()
        };
        if !socket_ready || !startup.ready {
            let reason = if socket_ready {
                "Session setup failed: did not receive READY signal"
            } else {
                "KWin failed to start"
            };
            // Everything must have exited before the diagnostics are complete.
            registry.terminate(&mut [&mut *child], SESSION_STOP_GRACE, SESSION_STOP_GRACE);
            let teardown = match registry.poll(child) {
                Some(_) => "",
                None => "; session teardown timed out",
            };
            let detail = startup_diagnostics(&read_stderr(&mut stderr), &startup.tail);
            return Err(Error::Runtime(format!("{reason}{teardown}.{detail}")));
        }
        progress::report(3.0, total, Some("Wayland socket ready"));
        self.info.kwin_pid = child.pid();
        self.info.dbus_address = startup.dbus_address;
        self.info.startup_warnings = startup
            .tail
            .lines()
            .filter_map(|line| line.strip_prefix("WARN: "))
            .map(str::to_owned)
            .collect();

        self.sound = startup.sound;
        self.info.service_dir = Some(service_dir);
        // Screenshots and app logs always live outside the isolated home, so
        // retention.artifacts alone decides whether they survive.
        self.info.screenshot_dir = make_temp_dir(&host.temp_dir, "agent-kwin-screenshots-")?;
        if !config.retention.artifacts {
            self.own(self.info.screenshot_dir.clone())?;
        }
        Ok(())
    }

    fn is_running(&mut self) -> bool {
        self.supervisor.as_mut().is_some_and(|child| self.registry.poll(child).is_none())
    }

    fn stop(&mut self) -> Stopped {
        if mem::replace(&mut self.stopped, true) {
            return Stopped::default();
        }
        // Apps lead their own groups. They go first: a surviving one would keep writing into the
        // isolated home and defeat its removal.
        self.apps.terminate();
        if let Some(mut child) = self.supervisor.take() {
            // Also reaches the descendants of a supervisor that is already dead.
            self.registry.terminate(&mut [&mut child], SESSION_STOP_GRACE, SESSION_STOP_GRACE);
        }
        let warnings = self.registry.remove_temp_paths(&mem::take(&mut self.owned_paths));
        let kept = KeptPaths {
            artifacts_dir: kept_dir(Some(&self.info.screenshot_dir), self.retention.artifacts),
            home_dir: kept_dir(self.info.home_dir.as_deref(), self.retention.home),
        };
        Stopped { kept, warnings }
    }
}

#[derive(Debug)]
pub struct LiveSession {
    info: RunningInfo,
    retention: Retention,
    apps: Apps,
    stopped: bool,
}

impl LiveSession {
    /// Disconnect: stop only the apps launched through this connection.
    fn stop(&mut self) -> Stopped {
        if mem::replace(&mut self.stopped, true) {
            return Stopped::default();
        }
        self.apps.terminate();
        // A no-op unless this connection asked for accessibility.
        self.apps.registry.release_accessibility(&self.info.dbus_address);
        let warnings = if self.retention.artifacts {
            Vec::new()
        } else {
            self.apps.registry.remove_temp_paths(slice::from_ref(&self.info.screenshot_dir))
        };
        let kept = KeptPaths {
            artifacts_dir: kept_dir(Some(&self.info.screenshot_dir), self.retention.artifacts),
            home_dir: None,
        };
        Stopped { kept, warnings }
    }
}

#[derive(Debug)]
struct LaunchedApp {
    app: App,
    child: Child,
}

/// The apps launched through one session, in launch order.
#[derive(Debug)]
struct Apps {
    registry: Arc<Registry>,
    launched: Vec<LaunchedApp>,
    /// Number of launch attempts, which names the log files.
    counter: usize,
}

impl Apps {
    fn new(registry: Arc<Registry>) -> Self {
        Self { registry, launched: Vec::new(), counter: 0 }
    }

    fn launch(&mut self, argv: &[String], vars: Vars, log_dir: &Path) -> Result<App> {
        let Some(program) = argv.first() else {
            return Err(Error::invalid("command is empty"));
        };
        let exec = Exec::new(program, argv, &vars)?;
        self.counter += 1;
        let name = Path::new(program).file_stem().unwrap_or_default().to_string_lossy();
        let log_path = log_dir.join(format!("app_{name}_{}.log", self.counter));
        let log = OpenOptions::new()
            .append(true)
            .create(true)
            .open(&log_path)
            .map_err(|error| process::os_error(&error, &log_path))?;
        let mut command = Command::new(program);
        command
            // An inherited stdin would be the MCP server's JSON-RPC transport, and a program
            // that reads it steals requests.
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        let child = self.registry.spawn_exec(&mut command, exec)?;
        let app = App { pid: child.pid(), command: argv.join(" "), log_path };
        let launched = LaunchedApp { app: app.clone(), child };
        // The kernel may reuse the pid of an app that was reaped; the pid names the newer one.
        match self.launched.iter_mut().find(|known| known.app.pid == app.pid) {
            Some(known) => *known = launched,
            None => self.launched.push(launched),
        }
        Ok(app)
    }

    fn entries(&mut self) -> Vec<AppEntry> {
        let registry = &self.registry;
        self.launched
            .iter_mut()
            .map(|LaunchedApp { app, child }| {
                let exit_code = registry.poll(child);
                AppEntry {
                    pid: app.pid,
                    command: app.command.clone(),
                    running: exit_code.is_none(),
                    exit_code: exit_code.map(i64::from),
                    log_path: app.log_path.display().to_string(),
                }
            })
            .collect()
    }

    fn read_log(&self, pid: i64, last_n_lines: i64) -> Result<AppLogResult> {
        let Some(LaunchedApp { app, .. }) = self.launched.iter().find(|known| known.app.pid == pid)
        else {
            let available: Vec<i64> = self.launched.iter().map(|known| known.app.pid).collect();
            return Err(Error::Invalid(format!(
                "No app with PID {pid}. Available PIDs: {available:?}"
            )));
        };
        let read = File::open(&app.log_path).and_then(|mut log| match last_n_lines {
            ..=0 => whole_log(&mut log),
            count => last_lines(&mut log, usize::try_from(count).unwrap_or(usize::MAX)),
        });
        let tail = match read {
            Ok(tail) => tail,
            Err(error) if error.kind() == io::ErrorKind::NotFound => LogTail::default(),
            Err(error) => return Err(process::os_error(&error, &app.log_path)),
        };
        Ok(AppLogResult {
            pid,
            log_path: app.log_path.display().to_string(),
            lines: tail.lines,
            truncated: tail.truncated,
            omitted_bytes: tail.omitted_bytes,
        })
    }

    /// Stop every app with its whole process group.
    fn terminate(&mut self) {
        let mut children: Vec<&mut Child> =
            self.launched.iter_mut().map(|launched| &mut launched.child).collect();
        self.registry.terminate(&mut children, TERM_GRACE, KILL_GRACE);
    }
}

/// The most bytes of a log that are returned as the whole log.
const MAX_WHOLE_LOG: u64 = 10_000_000;
/// The first read from the end of a log.
const LOG_WINDOW: u64 = 64 * 1024;

#[derive(Default)]
struct LogTail {
    lines: Vec<String>,
    truncated: bool,
    /// Bytes before `lines` that [`MAX_WHOLE_LOG`] left out.
    omitted_bytes: u64,
}

/// The last `count` lines, read from the end in windows that double until they hold them.
fn last_lines(log: &mut File, count: usize) -> io::Result<LogTail> {
    let length = log.metadata()?.len();
    let mut window = LOG_WINDOW;
    loop {
        let start = length.saturating_sub(window);
        let data = read_range(log, start, length)?;
        let text = String::from_utf8_lossy(&data);
        let lines = split_lines(&text);
        // The window can start inside a line, a line end or a character. That changes only its
        // first line, so the others are those of the whole log.
        if start == 0 || lines.len() > count {
            let skipped = lines.len().saturating_sub(count);
            return Ok(LogTail {
                lines: owned(&lines[skipped..]),
                truncated: skipped > 0,
                omitted_bytes: 0,
            });
        }
        window = window.saturating_mul(2);
    }
}

/// Every line, or those in the last [`MAX_WHOLE_LOG`] bytes.
fn whole_log(log: &mut File) -> io::Result<LogTail> {
    let length = log.metadata()?.len();
    let start = length.saturating_sub(MAX_WHOLE_LOG);
    let data = read_range(log, start, length)?;
    // Start at a whole line, unless that leaves out much more.
    let partial = if start == 0 {
        0
    } else {
        let mut head = data.iter().take(LOG_WINDOW as usize);
        head.position(|byte| *byte == b'\n').map_or(0, |end| end + 1)
    };
    Ok(LogTail {
        lines: owned(&split_lines(&String::from_utf8_lossy(&data[partial..]))),
        truncated: start > 0,
        omitted_bytes: if start == 0 { 0 } else { start + partial as u64 },
    })
}

fn read_range(log: &mut File, start: u64, end: u64) -> io::Result<Vec<u8>> {
    log.seek(SeekFrom::Start(start))?;
    let mut data = Vec::new();
    log.take(end - start).read_to_end(&mut data)?;
    Ok(data)
}

fn owned(lines: &[&str]) -> Vec<String> {
    lines.iter().map(ToString::to_string).collect()
}

/// Python's `str.splitlines()`: the log of a program that redraws a line with `\r` stays
/// readable.
fn split_lines(text: &str) -> Vec<&str> {
    let is_boundary = |char: char| {
        matches!(
            char,
            '\n' | '\r' | '\x0b' | '\x0c' | '\x1c'..='\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}'
        )
    };
    let mut lines = Vec::new();
    let mut rest = text;
    while let Some(end) = rest.find(is_boundary) {
        lines.push(&rest[..end]);
        let boundary = if rest[end..].starts_with("\r\n") {
            2
        } else {
            rest[end..].chars().next().map_or(0, char::len_utf8)
        };
        rest = &rest[end + boundary..];
    }
    if !rest.is_empty() {
        lines.push(rest);
    }
    lines
}

/// The path of a retained directory that survived the stop.
fn kept_dir(path: Option<&Path>, keep: bool) -> Option<String> {
    path.filter(|path| keep && path.is_dir()).map(|path| path.display().to_string())
}

/// The configured runtime directory, or the usual one when none is set.
pub(crate) fn runtime_dir(configured: Option<OsString>) -> PathBuf {
    configured
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| format!("/run/user/{}", getuid()).into(), PathBuf::from)
}

/// Create a directory only we can read and that outlives this process's handles to it.
fn make_temp_dir(parent: &Path, prefix: &str) -> Result<PathBuf> {
    let dir = tempfile::Builder::new()
        .prefix(prefix)
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    Ok(dir.keep())
}

/// Create the runtime directory of a session's services. The random end of its name is the id of
/// the session: nobody else has it while the directory exists.
fn make_service_dir(runtime_dir: &Path) -> Result<(PathBuf, String)> {
    let dir = tempfile::Builder::new()
        .prefix(SERVICE_DIR_PREFIX)
        .rand_bytes(3)
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(runtime_dir)?;
    let name = dir.path().file_name().unwrap_or_default().to_string_lossy();
    let id = name.strip_prefix(SERVICE_DIR_PREFIX).unwrap_or_default().to_owned();
    Ok((dir.keep(), id))
}

/// Seed the compositor's config dir with settings that keep sessions deterministic.
///
/// A wallet-enabled `kwalletrc` makes kwalletd open its popup when a client asks for the
/// wallet, and that window takes the focus from the app under automation.
fn write_deterministic_session_config(config_dir: &Path) -> Result<()> {
    fs::write(
        config_dir.join("kwalletrc"),
        "[Wallet]\nEnabled=false\nFirst Use=false\nLaunch Manager=false\n",
    )?;
    Ok(())
}

fn set(vars: &mut Vars, name: &str, value: impl Into<OsString>) {
    vars.insert(name.into(), value.into());
}

fn unset(vars: &mut Vars, name: &str) {
    vars.remove(OsStr::new(name));
}

/// Name the runtime directory also when the host's environment does not: Wayland needs it.
fn set_runtime_dir(vars: &mut Vars) {
    let dir = runtime_dir(vars.remove(OsStr::new(RUNTIME_DIR_VARIABLE)));
    set(vars, RUNTIME_DIR_VARIABLE, dir);
}

fn set_isolated_home(vars: &mut Vars, home: Option<&Path>) {
    let Some(home) = home else { return };
    set(vars, "HOME", home);
    set(vars, "XDG_CONFIG_HOME", home.join(".config"));
    set(vars, "XDG_DATA_HOME", home.join(".local/share"));
    set(vars, "XDG_CACHE_HOME", home.join(".cache"));
    set(vars, "XDG_STATE_HOME", home.join(".local/state"));
}

/// The environment of the supervisor, and through it of KWin and D-Bus activated services.
fn compositor_vars(
    mut vars: Vars,
    home: Option<&Path>,
    config_dir: &Path,
    service_dir: &Path,
    extra_env: &BTreeMap<String, String>,
) -> Vars {
    for (name, value) in [
        ("KDE_FULL_SESSION", "true"),
        ("KDE_SESSION_VERSION", "6"),
        ("XDG_SESSION_TYPE", "wayland"),
        ("XDG_CURRENT_DESKTOP", "KDE"),
        ("QT_LINUX_ACCESSIBILITY_ALWAYS_ON", "1"),
        ("QT_ACCESSIBILITY", "1"),
        // dbus-broker with --scope=user reuses the host's AT-SPI bus, breaking isolation.
        ("ATSPI_DBUS_IMPLEMENTATION", "dbus-daemon"),
        // Screenshots without portal authorization, and restricted Wayland protocols such as
        // plasma_window_management. Safe here: there is no user desktop to protect.
        ("KWIN_SCREENSHOT_NO_PERMISSION_CHECKS", "1"),
        ("KWIN_WAYLAND_NO_PERMISSION_CHECKS", "1"),
        // Pin the keymap to plain US: the EIS keyboard sends keycodes computed from a US table,
        // so a host layout such as ru,us would type "руддщ" for "hello". The first variable
        // makes KWin skip kxkbrc and locale1 and use XKB_DEFAULT_* alone.
        ("KWIN_XKB_DEFAULT_KEYMAP", "1"),
        ("XKB_DEFAULT_LAYOUT", "us"),
    ] {
        set(&mut vars, name, value);
    }
    for name in [
        // The host's display.
        "WAYLAND_DISPLAY",
        "WAYLAND_SOCKET",
        "DISPLAY",
        // Unset, these fall back to libxkbcommon's defaults.
        "XKB_DEFAULT_VARIANT",
        "XKB_DEFAULT_OPTIONS",
        "XKB_DEFAULT_RULES",
        "XKB_DEFAULT_MODEL",
    ] {
        unset(&mut vars, name);
    }
    set_runtime_dir(&mut vars);
    set_isolated_home(&mut vars, home);
    set(&mut vars, "XDG_CONFIG_HOME", config_dir);
    sound::set_vars(&mut vars, service_dir);
    // Last, so that it can replace values such as XKB_DEFAULT_LAYOUT.
    vars.extend(extra_env.iter().map(|(name, value)| (name.into(), value.into())));
    vars
}

fn set_wayland_display(vars: &mut Vars, info: &RunningInfo) {
    set(vars, "WAYLAND_DISPLAY", &info.wayland_socket);
    // A connected descriptor of this process, which no child gets. It would win over the name.
    unset(vars, "WAYLAND_SOCKET");
}

fn set_app_vars(vars: &mut Vars, info: &RunningInfo) {
    set_wayland_display(vars, info);
    set(vars, "QT_QPA_PLATFORM", "wayland");
    set(vars, "QT_LINUX_ACCESSIBILITY_ALWAYS_ON", "1");
    set(vars, "QT_ACCESSIBILITY", "1");
}

fn set_dbus_address(vars: &mut Vars, info: &RunningInfo) {
    if !info.dbus_address.is_empty() {
        set(vars, "DBUS_SESSION_BUS_ADDRESS", &info.dbus_address);
    }
}

/// A live session keeps the sound of its desktop.
fn set_sound_vars(vars: &mut Vars, info: &RunningInfo) {
    if let Some(dir) = &info.service_dir {
        sound::set_vars(vars, dir);
    }
}

fn virtual_app_vars(
    mut vars: Vars,
    info: &RunningInfo,
    extra_env: &BTreeMap<String, String>,
) -> Vars {
    set_app_vars(&mut vars, info);
    set_runtime_dir(&mut vars);
    set_isolated_home(&mut vars, info.home_dir.as_deref());
    // X11 apps would silently open on the user's real desktop instead of failing: the virtual
    // compositor starts no Xwayland. An explicit DISPLAY in extra_env still applies.
    unset(&mut vars, "DISPLAY");
    set_sound_vars(&mut vars, info);
    vars.extend(extra_env.iter().map(|(name, value)| (name.into(), value.into())));
    set_dbus_address(&mut vars, info);
    vars
}

fn live_app_vars(mut vars: Vars, info: &RunningInfo, extra_env: &BTreeMap<String, String>) -> Vars {
    set_app_vars(&mut vars, info);
    set_dbus_address(&mut vars, info);
    vars.extend(extra_env.iter().map(|(name, value)| (name.into(), value.into())));
    vars
}

/// The environment of the engine's own clients of the session.
fn session_vars(mut vars: Vars, info: &RunningInfo) -> Vars {
    set_dbus_address(&mut vars, info);
    set_wayland_display(&mut vars, info);
    set_runtime_dir(&mut vars);
    set_isolated_home(&mut vars, info.home_dir.as_deref());
    set(&mut vars, "QT_QPA_PLATFORM", "wayland");
    unset(&mut vars, "DISPLAY");
    set_sound_vars(&mut vars, info);
    vars
}

/// What the supervisor reported on stdout.
#[derive(Debug)]
struct Startup {
    dbus_address: String,
    sound: sound::Available,
    ready: bool,
    /// Every other line, bounded: `FAILED`, `WARN: ...` and stray output.
    tail: String,
}

/// Collects the handshake lines out of raw chunks.
#[derive(Default)]
struct Handshake {
    pending: Vec<u8>,
    dbus_address: String,
    sound: sound::Available,
    ready: bool,
    failed: bool,
    tail: Vec<u8>,
}

impl Handshake {
    fn push(&mut self, chunk: &[u8]) {
        self.pending.extend_from_slice(chunk);
        while !self.failed
            && let Some(end) = self.pending.iter().position(|byte| *byte == b'\n')
        {
            let line: Vec<u8> = self.pending.drain(..=end).collect();
            self.line(String::from_utf8_lossy(&line).trim());
        }
    }

    fn line(&mut self, line: &str) {
        if let Some(address) = line.strip_prefix("DBUS_SESSION_BUS_ADDRESS=") {
            self.dbus_address = address.to_owned();
        } else if let Some(sound) = sound::Available::parse(line) {
            self.sound = sound;
        } else if line == "READY" {
            self.ready = true;
        } else if !line.is_empty() {
            self.remember(line);
            self.failed = line == "FAILED";
        }
    }

    fn remember(&mut self, text: &str) {
        let room = MAX_STDOUT_TAIL.saturating_sub(self.tail.len());
        self.tail.extend(text.bytes().chain(*b"\n").take(room));
    }

    fn done(&self) -> bool {
        self.ready || self.failed
    }

    fn finish(mut self) -> Startup {
        if self.failed {
            self.ready = false;
        } else if !self.pending.is_empty() {
            // A partial line is a diagnostic too.
            let pending = mem::take(&mut self.pending);
            self.remember(&String::from_utf8_lossy(&pending));
        }
        Startup {
            dbus_address: self.dbus_address,
            sound: self.sound,
            ready: self.ready,
            tail: String::from_utf8_lossy(&self.tail).trim().to_owned(),
        }
    }
}

/// Read the supervisor's handshake with a hard deadline.
///
/// Never blocks on a line: a killed supervisor whose descendants hold the pipe open leaves it
/// without a newline and without an end. While waiting, fractional progress between steps 1 and
/// 2 serves as a heartbeat.
fn read_startup_output(registry: &Registry, child: &mut Child, total: Option<f64>) -> Startup {
    let mut handshake = Handshake::default();
    let Some(mut stdout) = child.stdout.take() else { return handshake.finish() };
    let started = Instant::now();
    let mut buffer = [0; 4096];
    while !handshake.done() {
        let elapsed = started.elapsed();
        let Some(remaining) = STARTUP_READ_TIMEOUT.checked_sub(elapsed) else { break };
        let readable = wait_readable(&stdout, remaining.min(Duration::from_millis(500)));
        let elapsed = started.elapsed().as_secs_f64();
        progress::report(
            1.0 + (elapsed / STARTUP_READ_TIMEOUT.as_secs_f64()).min(0.99),
            total,
            Some(&format!("Waiting for KWin ({elapsed:.0}s)")),
        );
        if !readable {
            // No complete line can arrive any more once the supervisor is gone.
            if registry.poll(child).is_some() {
                break;
            }
            continue;
        }
        match stdout.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => handshake.push(&buffer[..count]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    handshake.finish()
}

fn wait_readable(stdout: &ChildStdout, limit: Duration) -> bool {
    let limit = Timespec { tv_sec: 0, tv_nsec: limit.subsec_nanos().into() };
    let mut fds = [PollFd::new(stdout, PollFlags::IN)];
    // An interrupted poll is simply repeated by the caller.
    poll(&mut fds, Some(&limit)).is_ok_and(|ready| ready > 0)
}

fn wait_for_socket(registry: &Registry, child: &mut Child, socket: &Path) -> bool {
    let deadline = Instant::now() + SOCKET_TIMEOUT;
    while Instant::now() < deadline {
        if socket.exists() {
            return true;
        }
        if registry.poll(child).is_some() {
            return false;
        }
        thread::sleep(Duration::from_millis(200));
    }
    false
}

/// The end of what the session wrote to its stderr file, as far as it can be read.
fn read_stderr(file: &mut File) -> String {
    let mut data = Vec::new();
    let mut read = || {
        let skipped = file.seek(SeekFrom::End(0))?.saturating_sub(MAX_STDERR_TAIL);
        file.seek(SeekFrom::Start(skipped))?;
        // Bounded as well: a process that left the session's group may still be writing.
        file.take(MAX_STDERR_TAIL).read_to_end(&mut data)?;
        io::Result::Ok(skipped > 0)
    };
    // Diagnostics of a failure that is reported anyway; a read error must not mask it.
    let cut = read().unwrap_or(false);
    let text = String::from_utf8_lossy(&data);
    // A cut character at the start is no text. A cut line stays: it may hold everything there is.
    let text = text.trim_start_matches(char::REPLACEMENT_CHARACTER).trim();
    if cut { format!("[...]{text}") } else { text.to_owned() }
}

/// Captured stderr and stray stdout as an error suffix.
fn startup_diagnostics(stderr: &str, stdout: &str) -> String {
    let parts: Vec<String> = [("stderr", stderr), ("stdout", stdout)]
        .into_iter()
        .filter(|(_, text)| !text.is_empty())
        .map(|(name, text)| format!("{name}: {text}"))
        .collect();
    if parts.is_empty() { String::new() } else { format!(" {}", parts.join("; ")) }
}

/// One property call on `org.a11y.Bus`, bounded from connecting to the reply.
fn a11y_property<B: serde::Serialize + DynamicType>(
    dbus_address: &str,
    method: &str,
    body: &B,
) -> Result<Message> {
    let started = Instant::now();
    Bus::connect(dbus_address, A11Y_CALL_TIMEOUT)
        .and_then(|bus| {
            bus.call(
                A11Y_BUS_NAME,
                A11Y_BUS_PATH,
                "org.freedesktop.DBus.Properties",
                method,
                body,
                A11Y_CALL_TIMEOUT.saturating_sub(started.elapsed()),
            )
        })
        .map_err(|error| {
            Error::Runtime(match error {
                BusError::Timeout(_) => {
                    format!("org.a11y.Bus call timed out after {} s", A11Y_CALL_TIMEOUT.as_secs())
                }
                BusError::Remote { .. } => format!("org.a11y.Bus call failed: Error {error}"),
                BusError::Local(_) => format!("org.a11y.Bus call failed: {error}"),
            })
        })
}

/// The id of a session bus, which differs for every start of one.
fn bus_id(dbus_address: &str) -> Result<String> {
    let started = Instant::now();
    let id = Bus::connect(dbus_address, A11Y_CALL_TIMEOUT)
        .and_then(|bus| {
            bus.call(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "GetId",
                &(),
                A11Y_CALL_TIMEOUT.saturating_sub(started.elapsed()),
            )
        })
        .and_then(|reply| Ok(reply.body().deserialize::<String>()?))
        .map_err(|error| Error::Runtime(format!("org.freedesktop.DBus.GetId failed: {error}")))?;
    // It becomes part of a file name, and the bus may be that of a container.
    if id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        Ok(id)
    } else {
        Err(Error::Runtime(format!("the session bus has an invalid id: {}", repr_str(&id))))
    }
}

/// One session's need for a desktop's accessibility switch to be on.
///
/// The claims of all processes on one desktop share a lock file. Whoever turns the switch on marks
/// the file, and the last claim to go turns it off if there is a mark, so a client that was killed
/// leaves that to the others.
#[derive(Debug)]
pub struct AccessibilityClaim {
    dbus_address: String,
    /// `None` when there can be no lock file; the claim then only knows of itself.
    lock: Option<SharedLock>,
    switched_on: bool,
}

impl AccessibilityClaim {
    fn new(dbus_address: &str, runtime_dir: &Path) -> Result<Self> {
        let path = runtime_dir.join(format!("agent-kwin-a11y-{}.lock", bus_id(dbus_address)?));
        // Somebody has the lock alone only while turning the switch off.
        let deadline = Instant::now() + A11Y_CALL_TIMEOUT + Duration::from_secs(1);
        let lock = loop {
            match SharedLock::try_new(path.clone()) {
                Ok(None) if Instant::now() >= deadline => {
                    return Err(Error::runtime("another client is still switching it off"));
                }
                Ok(None) => thread::sleep(POLL_INTERVAL),
                Ok(lock) => break lock,
                Err(_) => break None,
            }
        };
        Ok(Self { dbus_address: dbus_address.to_owned(), lock, switched_on: false })
    }

    pub fn dbus_address(&self) -> &str {
        &self.dbus_address
    }

    pub fn switch_on(&mut self) -> Result<()> {
        // Recorded before the call and kept when it fails: a `Set` whose reply was lost may still
        // have applied, and switching off what was never on is harmless.
        self.switched_on = true;
        if let Some(lock) = &self.lock {
            // Without the mark (a full disk), only this claim can turn the switch off.
            let _ = lock.mark();
        }
        set_accessibility_enabled(&self.dbus_address, true)
    }

    pub fn release(self) {
        let last = match self.lock.map(SharedLock::into_exclusive) {
            // Another client still needs the switch.
            Some(None) => return,
            Some(last) => last,
            None => None,
        };
        if self.switched_on || last.as_ref().is_some_and(ExclusiveLock::is_marked) {
            // A bus that is gone or refuses the call leaves the switch as it is.
            let _ = set_accessibility_enabled(&self.dbus_address, false);
        }
        // `last` goes only now: whoever waits for the lock reads the switch next.
    }
}

/// Read `org.a11y.Status.IsEnabled` on the given session bus.
pub fn accessibility_enabled(dbus_address: &str) -> Result<bool> {
    let reply = a11y_property(dbus_address, "Get", &(A11Y_STATUS_INTERFACE, "IsEnabled"))?;
    reply.body().deserialize::<OwnedVariant>().and_then(bool::try_from).map_err(|error| {
        Error::Runtime(format!("org.a11y.Bus replied with an unreadable IsEnabled value: {error}"))
    })
}

/// Set `org.a11y.Status.IsEnabled` on the given session bus.
pub fn set_accessibility_enabled(dbus_address: &str, on: bool) -> Result<()> {
    let body = (A11Y_STATUS_INTERFACE, "IsEnabled", Variant::from(on));
    a11y_property(dbus_address, "Set", &body).map(drop)
}

/// Sessions run against a stand-in supervisor, a shell that prints the handshake and sleeps;
/// nothing starts KWin or a D-Bus daemon. Each test has its own registry and directories.
#[cfg(test)]
mod tests {
    use std::io::Write;

    use rustix::process::{Pid, Signal, kill_process, test_kill_process};
    use tempfile::TempDir;

    use super::*;

    const SOCKET_NAME: &str = "wayland-agent-kwin-unit";
    const READY: &str = "echo DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent; echo READY; ";

    struct Harness {
        host: Host,
        _root: TempDir,
    }

    impl Harness {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let (temp_dir, runtime_dir) = (root.path().join("tmp"), root.path().join("run"));
            fs::create_dir(&temp_dir).unwrap();
            fs::create_dir(&runtime_dir).unwrap();
            let registry = Arc::new(Registry::new());
            Self { host: Host { registry, temp_dir, runtime_dir }, _root: root }
        }

        fn start_script(
            &self,
            home: HomeMode,
            retention: Retention,
            script: &str,
        ) -> Result<VirtualSession> {
            let config = SessionConfig { home, retention, ..SessionConfig::default() };
            VirtualSession::start(&self.host, &config, 4.0, |socket, _| {
                fs::write(socket, "")?;
                let mut command = Command::new("sh");
                command.args(["-c", script]);
                Ok(command)
            })
        }

        fn start(&self, home: HomeMode, retention: Retention) -> VirtualSession {
            self.start_script(home, retention, &format!("{READY} exec sleep 60")).unwrap()
        }

        fn live(&self, retention: Retention) -> LiveSession {
            let screenshot_dir = self.host.temp_dir.join("live-artifacts");
            fs::create_dir(&screenshot_dir).unwrap();
            if !retention.artifacts {
                self.host.registry.register_temp_dir(&screenshot_dir).unwrap();
            }
            LiveSession {
                info: RunningInfo { screenshot_dir, ..RunningInfo::default() },
                retention,
                apps: Apps::new(Arc::clone(&self.host.registry)),
                stopped: false,
            }
        }

        fn temp_dirs(&self, prefix: &str) -> Vec<PathBuf> {
            let entries = fs::read_dir(&self.host.temp_dir).unwrap().flatten();
            entries
                .filter(|entry| entry.file_name().to_string_lossy().starts_with(prefix))
                .map(|entry| entry.path())
                .collect()
        }

        fn runtime_files(&self) -> usize {
            // dconf's own directory is shared with the host and stays.
            let entries = fs::read_dir(&self.host.runtime_dir).unwrap().flatten();
            entries.filter(|entry| entry.file_name() != "dconf").count()
        }
    }

    fn matrix() -> impl Iterator<Item = (HomeMode, Retention)> {
        [
            (HomeMode::Host, false, false),
            (HomeMode::Host, true, false),
            (HomeMode::Isolated, false, false),
            (HomeMode::Isolated, true, false),
            (HomeMode::Isolated, false, true),
            (HomeMode::Isolated, true, true),
        ]
        .into_iter()
        .map(|(mode, artifacts, home)| (mode, Retention { artifacts, home }))
    }

    fn assert_only_retained_dirs_exist(harness: &Harness, retention: Retention, context: &str) {
        for (prefix, kept) in [
            ("agent-kwin-screenshots-", retention.artifacts),
            ("agent-kwin-home-", retention.home),
            ("agent-kwin-config-", false),
        ] {
            assert_eq!(harness.temp_dirs(prefix).len(), usize::from(kept), "{context}: {prefix}");
        }
        assert_eq!(harness.runtime_files(), 0, "{context}");
        assert!(harness.host.registry.temp_paths().is_empty(), "{context}");
    }

    #[test]
    fn stop_keeps_exactly_the_retained_dirs() {
        for (home, retention) in matrix() {
            let context = format!("{home:?} {retention:?}");
            let harness = Harness::new();
            let mut session = harness.start(home, retention);
            let info = session.info.clone();
            assert_eq!(info.home_dir.is_some(), home == HomeMode::Isolated, "{context}");
            let frame = info.screenshot_dir.join("frame.png");
            fs::write(&frame, "png").unwrap();

            let kept = session.stop().kept;

            let path = |dir: &Path| dir.display().to_string();
            assert_eq!(
                kept.artifacts_dir,
                retention.artifacts.then(|| path(&info.screenshot_dir)),
                "{context}"
            );
            let kept_home = info.home_dir.as_deref().filter(|_| retention.home).map(path);
            assert_eq!(kept.home_dir, kept_home, "{context}");
            assert_eq!(frame.exists(), retention.artifacts, "{context}");
            assert_only_retained_dirs_exist(&harness, retention, &context);

            let again = session.stop().kept;
            assert_eq!((again.artifacts_dir, again.home_dir), (None, None), "{context}");
        }
    }

    #[test]
    fn the_exit_path_keeps_the_same_dirs_as_stop() {
        for (home, retention) in matrix() {
            let harness = Harness::new();
            let mut session = harness.start(home, retention);

            harness.host.registry.close();
            harness.host.registry.terminate_all();

            let context = format!("{home:?} {retention:?}");
            assert!(!session.is_running(), "{context}");
            assert_only_retained_dirs_exist(&harness, retention, &context);
        }
    }

    #[test]
    fn descendants_of_a_killed_supervisor_are_stopped() {
        for exit_path in [false, true] {
            let harness = Harness::new();
            let pid_file = harness.host.temp_dir.join("descendant");
            let script = format!("sleep 60 & echo $! > '{}'; {READY} wait", pid_file.display());
            let mut session =
                harness.start_script(HomeMode::Host, Retention::default(), &script).unwrap();
            let descendant: i32 = fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
            let descendant = Pid::from_raw(descendant).unwrap();
            let leader = Pid::from_raw(session.info.kwin_pid as i32).unwrap();
            kill_process(leader, Signal::KILL).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while session.is_running() {
                assert!(Instant::now() < deadline, "the supervisor did not die");
                thread::sleep(Duration::from_millis(20));
            }
            assert!(test_kill_process(descendant).is_ok());

            if exit_path {
                harness.host.registry.close();
                harness.host.registry.terminate_all();
            } else {
                session.stop();
            }

            assert!(!process::any_group_alive(&[leader]), "exit path: {exit_path}");
            assert_only_retained_dirs_exist(&harness, Retention::default(), "killed");
        }
    }

    #[test]
    fn a_failed_start_reports_diagnostics_and_leaves_nothing() {
        let harness = Harness::new();
        let script = "echo 'WARN: odd'; echo broken >&2; echo FAILED; exec sleep 60";
        let error =
            harness.start_script(HomeMode::Isolated, Retention::default(), script).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Session setup failed: did not receive READY signal. \
             stderr: broken; stdout: WARN: odd\nFAILED"
        );
        assert_only_retained_dirs_exist(&harness, Retention::default(), "failed");
    }

    #[test]
    fn a_failed_start_reports_only_the_end_of_a_long_stderr() {
        let harness = Harness::new();
        // With and without line breaks.
        for flood in ["yes 'flood é'", "yes 'flood é' | tr '\\n' ' '"] {
            let script = format!("{flood} | head -c 1000000 >&2; echo broken >&2; echo FAILED");
            let start = harness.start_script(HomeMode::Host, Retention::default(), &script);
            let error = start.unwrap_err().to_string();
            assert!(error.contains(" stderr: [...]"), "{error}");
            assert!(error.contains("flood é"), "{error}");
            assert!(error.ends_with("broken; stdout: FAILED"), "{error}");
            assert!((4000..4300).contains(&error.len()), "{}", error.len());
        }
    }

    #[test]
    fn a_failed_spawn_follows_retention_home() {
        for home in [false, true] {
            let harness = Harness::new();
            let retention = Retention { artifacts: false, home };
            let config =
                SessionConfig { home: HomeMode::Isolated, retention, ..SessionConfig::default() };
            let result = VirtualSession::start(&harness.host, &config, 4.0, |_, _| {
                Ok(Command::new("agent-kwin-no-such"))
            });
            assert!(result.is_err());
            assert_only_retained_dirs_exist(&harness, retention, "failed spawn");
        }
    }

    #[test]
    fn a_new_home_is_registered_for_removal_before_the_supervisor_starts() {
        for (home, prefix) in
            [(HomeMode::Host, "agent-kwin-config-"), (HomeMode::Isolated, "agent-kwin-home-")]
        {
            let harness = Harness::new();
            let config = SessionConfig { home, ..SessionConfig::default() };
            let mut registered = Vec::new();
            let result = VirtualSession::start(&harness.host, &config, 4.0, |_, _| {
                registered = harness.host.registry.temp_paths();
                assert_eq!(harness.temp_dirs(prefix).len(), 1, "{prefix}");
                assert!(registered.contains(&harness.temp_dirs(prefix)[0]), "{registered:?}");
                Ok(Command::new("agent-kwin-no-such"))
            });
            assert!(result.is_err());
            assert!(!registered.is_empty());
        }
    }

    #[test]
    fn socket_paths_of_the_services_fit_an_address() {
        let root = tempfile::tempdir().unwrap();
        let (dir, _) = make_service_dir(root.path()).unwrap();
        let name = dir.file_name().unwrap().len();
        // While ssh creates its control socket, named by 40 digits, it appends 17 characters.
        let ssh_control = format!("/gvfsd-sftp/{:057}", 0);
        for (runtime_dir, socket, limit) in [
            (78, "/at-spi/bus", 99),
            (78, "/pipewire-0-manager", 107),
            (78, "/gvfsd/socket-12345678", 107),
            ("/run/user/1000".len(), &*ssh_control, 107),
        ] {
            let length = runtime_dir + 1 + name + socket.len();
            assert!(length <= limit, "{socket}: {length}");
        }
    }

    #[test]
    fn homes_are_private_and_seeded() {
        let harness = Harness::new();
        let mut session = harness.start(HomeMode::Isolated, Retention::default());
        assert!(harness.temp_dirs("agent-kwin-config-").is_empty());
        let home = session.info.home_dir.clone().unwrap();
        assert_eq!(home.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        for subdir in [".config", ".local/share", ".local/state", ".cache"] {
            assert!(home.join(subdir).is_dir(), "{subdir}");
        }
        let wallet = fs::read_to_string(home.join(".config/kwalletrc")).unwrap();
        assert!(wallet.contains("Enabled=false"));
        session.stop();

        let mut session = harness.start(HomeMode::Host, Retention::default());
        let config_dirs = harness.temp_dirs("agent-kwin-config-");
        assert_eq!(config_dirs.len(), 1);
        let wallet = fs::read_to_string(config_dirs[0].join("kwalletrc")).unwrap();
        assert!(wallet.contains("Enabled=false"));
        session.stop();
    }

    fn vars(items: &[(&str, &str)]) -> Vars {
        items.iter().map(|(name, value)| (name.into(), value.into())).collect()
    }

    fn get<'a>(vars: &'a Vars, name: &str) -> Option<&'a str> {
        vars.get(OsStr::new(name)).and_then(|value| value.to_str())
    }

    #[test]
    fn the_compositor_ignores_the_hosts_display_config_and_keymap() {
        let host = vars(&[
            ("HOME", "/home/user"),
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("DISPLAY", ":0"),
            ("XDG_CONFIG_HOME", "/home/user/.config"),
            ("XKB_DEFAULT_LAYOUT", "ru,us"),
            ("XKB_DEFAULT_VARIANT", "dvorak"),
        ]);
        let extra = BTreeMap::from([("XKB_DEFAULT_LAYOUT".to_owned(), "de".to_owned())]);
        let env = compositor_vars(
            host.clone(),
            None,
            Path::new("/tmp/config"),
            Path::new("/run/s"),
            &BTreeMap::new(),
        );
        assert_eq!(get(&env, "HOME"), Some("/home/user"));
        assert_eq!(get(&env, "XDG_CONFIG_HOME"), Some("/tmp/config"));
        assert_eq!(get(&env, "XKB_DEFAULT_LAYOUT"), Some("us"));
        for name in ["WAYLAND_DISPLAY", "DISPLAY", "XKB_DEFAULT_VARIANT"] {
            assert_eq!(get(&env, name), None, "{name}");
        }

        let home = Path::new("/tmp/home");
        let env =
            compositor_vars(host, Some(home), &home.join(".config"), Path::new("/run/s"), &extra);
        assert_eq!(get(&env, "HOME"), Some("/tmp/home"));
        assert_eq!(get(&env, "XDG_CONFIG_HOME"), Some("/tmp/home/.config"));
        assert_eq!(get(&env, "XKB_DEFAULT_LAYOUT"), Some("de"));
    }

    #[test]
    fn apps_cannot_leave_a_virtual_session_by_accident() {
        let info = RunningInfo {
            dbus_address: "unix:path=/session".to_owned(),
            wayland_socket: SOCKET_NAME.to_owned(),
            ..RunningInfo::default()
        };
        let host = vars(&[("DISPLAY", ":0"), ("WAYLAND_DISPLAY", "wayland-0")]);
        let extra = BTreeMap::from([
            ("DBUS_SESSION_BUS_ADDRESS".to_owned(), "unix:path=/other".to_owned()),
            ("QT_QPA_PLATFORM".to_owned(), "offscreen".to_owned()),
        ]);

        let env = virtual_app_vars(host.clone(), &info, &extra);
        assert_eq!(get(&env, "DISPLAY"), None);
        assert_eq!(get(&env, "WAYLAND_DISPLAY"), Some(SOCKET_NAME));
        assert_eq!(get(&env, "DBUS_SESSION_BUS_ADDRESS"), Some("unix:path=/session"));
        assert_eq!(get(&env, "QT_QPA_PLATFORM"), Some("offscreen"));

        // An explicit display is a deliberate choice; the session bus is not negotiable.
        let displays = BTreeMap::from(
            [("DISPLAY", ":9"), ("WAYLAND_DISPLAY", "wayland-other")]
                .map(|(name, value)| (name.to_owned(), value.to_owned())),
        );
        let env = virtual_app_vars(host.clone(), &info, &displays);
        assert_eq!(get(&env, "DISPLAY"), Some(":9"));
        assert_eq!(get(&env, "WAYLAND_DISPLAY"), Some("wayland-other"));
        assert_eq!(get(&env, "DBUS_SESSION_BUS_ADDRESS"), Some("unix:path=/session"));

        // On the user's own desktop the caller decides.
        let env = live_app_vars(host, &info, &extra);
        assert_eq!(get(&env, "DISPLAY"), Some(":0"));
        assert_eq!(get(&env, "DBUS_SESSION_BUS_ADDRESS"), Some("unix:path=/other"));
    }

    /// What the compositor, an app of a virtual session and our own clients get from `host`.
    fn virtual_environments(host: &Vars) -> [Vars; 3] {
        let info = RunningInfo { wayland_socket: SOCKET_NAME.to_owned(), ..RunningInfo::default() };
        let extra = BTreeMap::new();
        [
            compositor_vars(host.clone(), None, Path::new("/c"), Path::new("/s"), &extra),
            virtual_app_vars(host.clone(), &info, &extra),
            session_vars(host.clone(), &info),
        ]
    }

    #[test]
    fn nothing_inherits_a_connected_wayland_socket() {
        let host = vars(&[("WAYLAND_SOCKET", "5")]);
        let info = RunningInfo::default();
        for env in virtual_environments(&host) {
            assert_eq!(get(&env, "WAYLAND_SOCKET"), None);
        }
        let live = live_app_vars(host, &info, &BTreeMap::new());
        assert_eq!(get(&live, "WAYLAND_SOCKET"), None);
    }

    #[test]
    fn the_session_is_told_the_runtime_directory() {
        let usual = format!("/run/user/{}", getuid());
        for (host, expected) in [
            (vars(&[]), &*usual),
            (vars(&[("XDG_RUNTIME_DIR", "")]), &*usual),
            (vars(&[("XDG_RUNTIME_DIR", "/run/mine")]), "/run/mine"),
        ] {
            for env in virtual_environments(&host) {
                assert_eq!(get(&env, "XDG_RUNTIME_DIR"), Some(expected));
            }
        }
    }

    #[test]
    fn a_missing_runtime_directory_is_named() {
        let harness = Harness::new();
        fs::remove_dir(&harness.host.runtime_dir).unwrap();
        let error = harness
            .start_script(HomeMode::Isolated, Retention::default(), "exit")
            .unwrap_err()
            .to_string();
        let dir = harness.host.runtime_dir.display();
        assert_eq!(
            error,
            format!(
                "No runtime directory: '{dir}' does not exist.\n\
                 Set XDG_RUNTIME_DIR to an existing directory that only you can access."
            )
        );
        assert!(harness.temp_dirs("agent-kwin-").is_empty());
    }

    #[test]
    fn the_wayland_socket_path_is_absolute() {
        for (display, expected) in
            [("wayland-1", "/run/user/7/wayland-1"), ("/elsewhere/socket", "/elsewhere/socket")]
        {
            let env = SessionEnv::new(vars(&[
                ("XDG_RUNTIME_DIR", "/run/user/7"),
                ("WAYLAND_DISPLAY", display),
            ]));
            assert_eq!(env.wayland_socket(), Path::new(expected));
        }
    }

    #[test]
    fn the_handshake_survives_split_and_partial_lines() {
        let mut handshake = Handshake::default();
        for chunk in ["DBUS_SESSION_BUS_ADDRESS=unix:path=/a,gu", "id=1\nWARN: x\nREA", "DY\nrest"]
        {
            assert!(!handshake.done());
            handshake.push(chunk.as_bytes());
        }
        assert!(handshake.done());
        let startup = handshake.finish();
        assert_eq!(startup.dbus_address, "unix:path=/a,guid=1");
        assert!(startup.ready);
        assert_eq!(startup.tail, "WARN: x\nrest");

        let mut handshake = Handshake::default();
        handshake.push(&[b'x'; 3 * MAX_STDOUT_TAIL]);
        assert_eq!(handshake.finish().tail.len(), MAX_STDOUT_TAIL);
    }

    #[test]
    fn live_stop_honours_retention() {
        for artifacts in [false, true] {
            let harness = Harness::new();
            let mut live = harness.live(Retention { artifacts, home: false });
            let dir = live.info.screenshot_dir.clone();

            let kept = live.stop().kept;

            assert_eq!(kept.artifacts_dir, artifacts.then(|| dir.display().to_string()));
            assert_eq!(dir.is_dir(), artifacts);
            assert!(harness.host.registry.temp_paths().is_empty());
            assert_eq!(live.stop().kept.artifacts_dir, None);
        }
    }

    #[test]
    fn apps_are_listed_in_launch_order_and_their_logs_tailed() {
        let harness = Harness::new();
        let mut session = Session::Live(harness.live(Retention::default()));
        let mut launch = |argv: &[&str]| {
            let argv: Vec<String> = argv.iter().map(ToString::to_string).collect();
            session.launch_app(&argv, &BTreeMap::new()).unwrap()
        };
        let printer = launch(&["sh", "-c", "echo a; echo b; echo c >&2; exit 3"]);
        let sleeper = launch(&["sleep", "60"]);
        let silent = launch(&["true"]);

        let deadline = Instant::now() + Duration::from_secs(10);
        let entries = loop {
            let entries = session.apps();
            if entries.iter().filter(|entry| entry.running).count() == 1 {
                break entries;
            }
            assert!(Instant::now() < deadline, "the apps did not exit");
            thread::sleep(Duration::from_millis(20));
        };
        let states: Vec<_> =
            entries.iter().map(|entry| (entry.pid, entry.running, entry.exit_code)).collect();
        assert_eq!(
            states,
            [
                (printer.pid, false, Some(3)),
                (sleeper.pid, true, None),
                (silent.pid, false, Some(0)),
            ]
        );
        assert_eq!(entries[0].command, printer.command);
        assert_eq!(entries[0].log_path, printer.log_path.display().to_string());

        for (last_n_lines, expected, truncated) in [
            (2, &["b", "c"][..], true),
            (3, &["a", "b", "c"][..], false),
            (0, &["a", "b", "c"][..], false),
        ] {
            let log = session.read_app_log(printer.pid, last_n_lines).unwrap();
            assert_eq!(log.lines, expected);
            assert_eq!(log.truncated, truncated);
        }
        assert!(session.read_app_log(silent.pid, 50).unwrap().lines.is_empty());
        assert_eq!(
            session.read_app_log(1, 50).unwrap_err().to_string(),
            format!(
                "No app with PID 1. Available PIDs: [{}, {}, {}]",
                printer.pid, sleeper.pid, silent.pid
            )
        );

        let screenshot_dir = session.info().screenshot_dir.clone();
        session.stop();
        assert!(session.apps().iter().all(|entry| !entry.running));
        assert!(!screenshot_dir.exists());
    }

    /// A session with one exited app, and the path of its log.
    fn logged_app(harness: &Harness) -> (Session, i64, PathBuf) {
        let mut session = Session::Live(harness.live(Retention::default()));
        let app = session.launch_app(&["true".to_owned()], &BTreeMap::new()).unwrap();
        (session, app.pid, app.log_path)
    }

    #[test]
    fn last_lines_are_read_from_the_end_of_a_log() {
        let harness = Harness::new();
        let (mut session, pid, path) = logged_app(&harness);
        // Far more than fits in memory; the file is sparse.
        let mut file = OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(8 << 40).unwrap();
        file.seek(SeekFrom::End(0)).unwrap();
        file.write_all(b"\none\ntwo\r\nthree").unwrap();

        let log = session.read_app_log(pid, 2).unwrap();

        assert_eq!(log.lines, ["two", "three"]);
        assert!(log.truncated);
        assert!(log.render().contains(" (last 2 lines)\n"), "{}", log.render());
    }

    #[test]
    fn last_lines_are_those_of_the_whole_log() {
        let harness = Harness::new();
        let (mut session, pid, path) = logged_app(&harness);
        // Every kind of line end, and characters and errors that a read may cut in two.
        let units: [&[u8]; 9] = [
            b"a\n",
            b"10%\r",
            b"\r\n",
            "é\u{2028}".as_bytes(),
            "\u{85}한".as_bytes(),
            b"\xff\xe2\x80",
            b"\xf0\xc2\x85",
            b"\x0b\x1c",
            b"\n\n",
        ];
        for (shift, end) in [(0, &b""[..]), (1, b"\n"), (2, b"\r"), (3, b"\r\n"), (4, b"\xe2")] {
            let mut data = vec![b'x'; shift];
            for index in 0..60_000 {
                data.extend_from_slice(units[(index * 7 + index / 9) % units.len()]);
            }
            data.extend_from_slice(end);
            fs::write(&path, &data).unwrap();
            let text = String::from_utf8_lossy(&data);
            let whole = split_lines(&text);
            for count in [1, 2, 3, 50, 20_000, whole.len() - 1, whole.len(), whole.len() + 1] {
                let log = session.read_app_log(pid, count as i64).unwrap();
                assert!(
                    log.lines == whole[whole.len().saturating_sub(count)..],
                    "{count} lines, shift {shift}"
                );
                assert_eq!(log.truncated, count < whole.len(), "{count} lines, shift {shift}");
            }
        }
    }

    #[test]
    fn a_whole_log_is_bounded_and_says_what_is_left_out() {
        let harness = Harness::new();
        let (mut session, pid, path) = logged_app(&harness);
        let line = "0123456789abcde\n";
        let limit = 10_000_000;
        fs::write(&path, line.repeat(limit / line.len())).unwrap();
        let log = session.read_app_log(pid, 0).unwrap();
        assert_eq!((log.lines.len(), log.truncated), (limit / line.len(), false));

        // The cut falls inside a line, which is left out as a whole.
        fs::write(&path, line.repeat(limit / line.len()) + "end\n").unwrap();
        let log = session.read_app_log(pid, 0).unwrap();
        assert!(log.truncated);
        assert_eq!(log.lines.len(), limit / line.len());
        assert_eq!(log.lines[0], line.trim_end());
        assert_eq!(log.lines.last().unwrap(), "end");
        let head = format!(" (last {} lines; the first 16 bytes are left out)\n", log.lines.len());
        assert!(log.render().contains(&head), "{}", &log.render()[..200]);

        // A line longer than the bound keeps its end.
        fs::write(&path, "x".repeat(limit + 5) + "\n").unwrap();
        let log = session.read_app_log(pid, 0).unwrap();
        assert_eq!((log.lines.len(), log.lines[0].len()), (1, limit - 1));
        assert!(log.render().contains("the first 6 bytes are left out"));
    }

    #[test]
    fn log_lines_split_like_python() {
        assert_eq!(split_lines("10%\r20%\r\nend\u{2028}x"), ["10%", "20%", "end", "x"]);
        assert_eq!(split_lines("a\n\nb\n"), ["a", "", "b"]);
        assert!(split_lines("").is_empty());
    }
}
