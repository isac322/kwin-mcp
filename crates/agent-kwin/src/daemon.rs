//! The background process that keeps a session between one-shot commands, and its client.
//!
//! `session start` and `session connect` start the daemon, which inherits the caller's
//! environment and working directory and exits once its session is over. One connection carries
//! one request and one reply, each a line of JSON.

use std::env;
use std::fs::{self, DirBuilder, File};
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use rustix::fs::{FlockOperation, flock};
use rustix::process::geteuid;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::mcp::EngineThread;
use crate::models::{CloseConsent, WindowSelector};
use crate::process;
use crate::pyfmt::bare_field;
use crate::schema::{self, Call};

pub const DEFAULT_SESSION: &str = "default";

/// How often the daemon checks that its compositor is still there.
const WATCH_INTERVAL: Duration = Duration::from_secs(2);
/// How long a daemon waits for its first session: its starter may have been killed.
const START_GRACE: Duration = Duration::from_secs(30);
/// How long a client may take to read its reply.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long open connections may delay the exit once the session is over.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a daemon may take to report its [`Status`], which waits for no tool call.
const STATUS_TIMEOUT: Duration = Duration::from_secs(2);

/// The request for a [`Status`]; no tool has this name.
const STATUS_REQUEST: &str = "__status";

// -- Protocol ------------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
pub struct Request {
    pub tool: String,
    pub arguments: Map<String, Value>,
    #[serde(default)]
    pub consent: Consent,
    /// End the session that this request begins after so many seconds without a command.
    #[serde(default)]
    pub idle_timeout_s: Option<u64>,
}

/// What `session list` shows about one daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub kind: Kind,
    pub pid: u32,
    /// Since the session began, or since the daemon started while there is no session yet.
    pub running_s: u64,
    /// Since the last command ended; 0 while one runs.
    pub idle_s: u64,
    pub idle_timeout_s: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Starting,
    Virtual,
    Live,
}

/// What the user said, or can be asked, about `window_close` on a live desktop.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Consent {
    /// Nobody can be asked.
    #[default]
    Unsupported,
    /// The client can ask: answer with [`Reply::Confirm`] when consent is needed.
    Ask,
    Accepted,
    Declined,
    Cancelled,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Reply {
    Done {
        ok: bool,
        text: String,
        structured: Value,
    },
    /// Nothing was done yet: ask `question`, then repeat the call for `window_id`.
    Confirm {
        ok: bool,
        question: String,
        window_id: String,
    },
    Failed {
        ok: bool,
        error: String,
    },
}

impl Reply {
    fn failed(error: impl Into<String>) -> Self {
        Self::Failed { ok: false, error: error.into() }
    }
}

/// The text of `error` without the prefix that only MCP clients expect.
pub fn message(tool: &str, error: &Error) -> String {
    let text = error.to_string();
    match text.strip_prefix(&format!("Error executing tool {tool}: ")) {
        Some(stripped) => stripped.to_owned(),
        None => text,
    }
}

fn starts_session(tool: &str) -> bool {
    matches!(tool, "session_start" | "session_connect")
}

/// Run one request on the engine's thread.
fn call(engine: &mut Engine, request: &Request) -> Reply {
    try_call(engine, request).unwrap_or_else(|error| Reply::failed(message(&request.tool, &error)))
}

fn try_call(engine: &mut Engine, request: &Request) -> Result<Reply> {
    let mut call = schema::parse_call(&request.tool, &request.arguments)?;
    engine.gate(call.requires())?;
    let mut consent = CloseConsent::NotRequired;
    if let Call::WindowClose(params) = &mut call
        && let Some(target) = engine.close_target(&params.window)?
    {
        if target.closeable && engine.is_live() {
            consent = match request.consent {
                Consent::Ask => {
                    let question = format!(
                        "agent-kwin wants to close window {} ({}) on your desktop. \
                         Unsaved work in that window may be lost.",
                        target.window_id,
                        bare_field(&target.app_id)
                    );
                    return Ok(Reply::Confirm { ok: false, question, window_id: target.window_id });
                }
                Consent::Unsupported => CloseConsent::Unsupported,
                Consent::Accepted => CloseConsent::Accepted,
                Consent::Declined => CloseConsent::Declined,
                Consent::Cancelled => CloseConsent::Cancelled,
            };
        }
        // Close exactly the window the consent is about, not whatever matches by then.
        params.window = WindowSelector { id: Some(target.window_id), ..Default::default() };
    }
    let result = engine.execute(call, consent)?;
    Ok(Reply::Done { ok: true, text: result.render(), structured: result.structured() })
}

// -- Files ---------------------------------------------------------------------------------

struct Paths {
    dir: PathBuf,
    socket: PathBuf,
    lock: PathBuf,
    log: PathBuf,
}

impl Paths {
    fn new(session: &str) -> Self {
        let runtime_dir = env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty());
        let runtime_dir = runtime_dir.map_or_else(
            || PathBuf::from(format!("/run/user/{}", geteuid().as_raw())),
            PathBuf::from,
        );
        let dir = runtime_dir.join("agent-kwin");
        Self {
            socket: dir.join(format!("{session}.sock")),
            lock: dir.join(format!("{session}.lock")),
            log: dir.join(format!("{session}.log")),
            dir,
        }
    }

    /// Whoever can write to the directory can take over the session, so nobody else may.
    fn create_dir(&self) -> Result<()> {
        let failed = |error: io::Error| {
            Error::runtime(format!("Cannot create {}: {error}", self.dir.display()))
        };
        match DirBuilder::new().mode(0o700).create(&self.dir) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                return Err(failed(error));
            }
            _ => {}
        }
        let meta = fs::symlink_metadata(&self.dir).map_err(failed)?;
        if !meta.is_dir() || meta.uid() != geteuid().as_raw() || meta.mode() & 0o077 != 0 {
            return Err(Error::runtime(format!(
                "{} must be a directory that only you can access (mode 0700).",
                self.dir.display()
            )));
        }
        Ok(())
    }
}

/// Check a session name, which becomes a file name.
pub fn check_session_name(name: &str) -> std::result::Result<(), String> {
    let valid = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    if name.is_empty() || name.len() > 64 || name.starts_with('.') || !name.chars().all(valid) {
        return Err(format!(
            "invalid session name '{}': use 1 to 64 letters, digits, '-', '_' or '.', \
             not starting with '.'",
            name.escape_debug()
        ));
    }
    Ok(())
}

// -- Client --------------------------------------------------------------------------------

/// Every session with a daemon, by name. `None`: the daemon does not respond.
pub fn sessions() -> Result<Vec<(String, Option<Status>)>> {
    let dir = Paths::new(DEFAULT_SESSION).dir;
    let entries = match fs::read_dir(&dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries
            .map_err(|error| Error::runtime(format!("Cannot read {}: {error}", dir.display())))?,
    };
    let mut names = Vec::new();
    for entry in entries {
        let file = entry?.file_name();
        let name = file.to_str().and_then(|file| file.strip_suffix(".sock"));
        names.extend(name.filter(|name| check_session_name(name).is_ok()).map(str::to_owned));
    }
    names.sort_unstable();

    let mut sessions = Vec::new();
    for name in names {
        // Without a listener the socket is what a killed daemon left behind.
        let Some(stream) = connect(&Paths::new(&name))? else { continue };
        stream.set_read_timeout(Some(STATUS_TIMEOUT))?;
        let request = Request {
            tool: STATUS_REQUEST.into(),
            arguments: Map::new(),
            consent: Consent::Unsupported,
            idle_timeout_s: None,
        };
        match exchange(stream, &request) {
            Ok(Some(Reply::Done { structured, .. })) => {
                sessions.push((name, serde_json::from_value(structured).ok()));
            }
            // It ended just now.
            Ok(None) => {}
            Ok(Some(_)) | Err(_) => sessions.push((name, None)),
        }
    }
    Ok(sessions)
}

/// Run `request` in the daemon of `session`, starting one if the request begins a session.
pub fn request(session: &str, request: &Request) -> Result<Reply> {
    let paths = Paths::new(session);
    if starts_session(&request.tool) {
        return start(session, &paths, request);
    }
    match connect(&paths)? {
        Some(stream) => exchange(stream, request)?.ok_or_else(|| died(session, &paths)),
        // No daemon means no session, and an engine without one gives the right answer.
        None => Ok(call(&mut Engine::new(0)?, request)),
    }
}

fn start(session: &str, paths: &Paths, request: &Request) -> Result<Reply> {
    paths.create_dir()?;
    // Held until the answer: of two clients that start the same session at once, the second
    // finds the first one's session, or starts its own daemon if the first one failed.
    let lock =
        File::options().create(true).truncate(false).write(true).mode(0o600).open(&paths.lock)?;
    rustix::io::retry_on_intr(|| flock(&lock, FlockOperation::LockExclusive))
        .map_err(io::Error::from)?;

    // A daemon whose session just ended closes the connection instead of answering.
    if let Some(stream) = connect(paths)?
        && let Some(reply) = exchange(stream, request)?
    {
        return Ok(reply);
    }
    spawn(session, paths)?;
    let stream = connect(paths)?.ok_or_else(|| died(session, paths))?;
    exchange(stream, request)?.ok_or_else(|| died(session, paths))
}

/// Start the daemon with the listening socket as its stdin. The socket exists before the
/// process does, so a client can connect at once and there is no readiness to wait for.
fn spawn(session: &str, paths: &Paths) -> Result<()> {
    // Under the lock nobody else binds, and a daemon that ends removes its own socket before
    // it closes any connection: what is left here belongs to a daemon that was killed.
    match fs::remove_file(&paths.socket) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    let log =
        File::options().create(true).truncate(true).write(true).mode(0o600).open(&paths.log)?;
    let listener = UnixListener::bind(&paths.socket).map_err(|error| {
        Error::runtime(format!("Cannot listen on {}: {error}", paths.socket.display()))
    })?;
    // The command owns this process's copy of the socket and drops it with this statement.
    // A copy left open would make connections to a dead daemon hang.
    let spawned = process::close_descriptors(&mut process::own_command("__daemon"))
        .arg(session)
        .stdin(OwnedFd::from(listener))
        .stdout(Stdio::null())
        .stderr(log)
        .spawn();
    if let Err(error) = spawned {
        let _ = fs::remove_file(&paths.socket);
        return Err(Error::runtime(format!("Cannot start the session daemon: {error}")));
    }
    Ok(())
}

/// Connect to the daemon; `None` when there is none, including a socket left by a dead one.
fn connect(paths: &Paths) -> Result<Option<UnixStream>> {
    use io::ErrorKind::{ConnectionRefused, NotFound};
    let stream = match UnixStream::connect(&paths.socket) {
        Ok(stream) => stream,
        Err(error) if matches!(error.kind(), NotFound | ConnectionRefused) => return Ok(None),
        Err(error) => {
            return Err(Error::runtime(format!(
                "Cannot connect to {}: {error}",
                paths.socket.display()
            )));
        }
    };
    let peer = rustix::net::sockopt::socket_peercred(&stream).map_err(io::Error::from)?;
    if peer.uid != geteuid() {
        return Err(Error::runtime(format!("{} belongs to another user.", paths.socket.display())));
    }
    Ok(Some(stream))
}

/// Send `request` and wait for the reply; `None` when the daemon ended without one.
fn exchange(mut stream: UnixStream, request: &Request) -> Result<Option<Reply>> {
    use io::ErrorKind::{BrokenPipe, ConnectionReset};
    let mut line = encode(request);
    let result = stream.write_all(line.as_bytes()).and_then(|()| {
        line.clear();
        BufReader::new(stream).read_line(&mut line)
    });
    match result {
        // A line without its end was cut off by the daemon's death.
        Ok(_) if !line.ends_with('\n') => Ok(None),
        Ok(_) => serde_json::from_str(&line).map(Some).map_err(|error| {
            Error::runtime(format!("The session daemon sent an invalid reply: {error}"))
        }),
        Err(error) if matches!(error.kind(), BrokenPipe | ConnectionReset) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// One protocol line, with its end.
fn encode(message: &impl Serialize) -> String {
    let mut line = serde_json::to_string(message).expect("protocol messages have string keys");
    line.push('\n');
    line
}

fn died(session: &str, paths: &Paths) -> Error {
    let mut text = format!("The daemon of session '{session}' ended before it answered.");
    if let Ok(log) = fs::read(&paths.log)
        && let Some(last) = String::from_utf8_lossy(&log).trim_end().lines().last()
    {
        text.push_str(&format!(" Last line of {}: {last}", paths.log.display()));
    }
    text.push_str("\nRun 'agent-kwin session start' to begin a new session.");
    Error::runtime(text)
}

// -- Daemon --------------------------------------------------------------------------------

/// `agent-kwin __daemon NAME`, with the listening socket as stdin.
pub fn main(args: &[String]) -> i32 {
    let [session] = args else {
        eprintln!("usage: agent-kwin __daemon NAME");
        return 2;
    };
    serve(session).unwrap_or_else(|error| {
        eprintln!("agent-kwin daemon: {error}");
        1
    })
}

fn serve(session: &str) -> io::Result<i32> {
    let (sender, signals) = unbounded_channel();
    let mut received = Signals::new([SIGTERM, SIGHUP, SIGINT])?;
    thread::Builder::new().spawn(move || {
        for signal in received.forever() {
            if sender.send(signal).is_err() {
                break;
            }
        }
    })?;

    // A session of its own: no controlling terminal, so neither Ctrl-C nor closing the
    // caller's terminal reaches the daemon.
    rustix::process::setsid()?;
    let listener = UnixListener::from(rustix::stdio::stdin().try_clone_to_owned()?);
    // Applications inherit stdin; they must not get the socket.
    rustix::stdio::dup2_stdin(File::open("/dev/null")?)?;
    listener.set_nonblocking(true)?;

    let paths = Paths::new(session);
    let daemon = Arc::new(Daemon {
        engine: EngineThread::spawn(0)?,
        socket: file_id(&paths.socket),
        paths,
        activity: Arc::new(Mutex::new(Activity::new())),
        retired: AtomicBool::new(false),
    });
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    runtime.block_on(run(daemon, listener, signals))
}

struct Daemon {
    engine: EngineThread,
    paths: Paths,
    /// The socket file of this daemon, to tell it from one that a later daemon put in its place.
    socket: Option<(u64, u64)>,
    activity: Arc<Mutex<Activity>>,
    retired: AtomicBool,
}

/// What the daemon knows without asking the engine, which may be busy with a long call.
struct Activity {
    born: Instant,
    /// The session, once there is one; it stays set when the session is over.
    session: Option<Held>,
    /// Requests that wait for the engine or run on it.
    calls: usize,
    last_call: Instant,
}

struct Held {
    kind: Kind,
    since: Instant,
    idle_timeout: Option<Duration>,
}

impl Activity {
    fn new() -> Self {
        let now = Instant::now();
        Self { born: now, session: None, calls: 0, last_call: now }
    }

    fn idle(&self) -> Duration {
        if self.calls > 0 { Duration::ZERO } else { self.last_call.elapsed() }
    }

    fn idle_timeout(&self) -> Option<Duration> {
        self.session.as_ref()?.idle_timeout
    }

    fn expired(&self) -> bool {
        self.idle_timeout().is_some_and(|limit| self.idle() >= limit)
    }

    fn status(&self) -> Status {
        let (kind, since) = match &self.session {
            Some(held) => (held.kind, held.since),
            None => (Kind::Starting, self.born),
        };
        Status {
            kind,
            pid: std::process::id(),
            running_s: since.elapsed().as_secs(),
            idle_s: self.idle().as_secs(),
            idle_timeout_s: self.idle_timeout().map(|limit| limit.as_secs()),
        }
    }
}

fn lock(activity: &Mutex<Activity>) -> MutexGuard<'_, Activity> {
    activity.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What one request led to.
struct Outcome {
    /// `None`: close the connection without an answer.
    reply: Option<Reply>,
    /// The session is over, or never came to be, and the daemon with it.
    ended: bool,
}

async fn run(
    daemon: Arc<Daemon>,
    listener: UnixListener,
    mut signals: UnboundedReceiver<i32>,
) -> io::Result<i32> {
    let listener = tokio::net::UnixListener::from_std(listener)?;
    let mut clients = JoinSet::new();
    let code = {
        let mut watch = pin!(daemon.watch());
        loop {
            tokio::select! {
                Some(signal) = signals.recv() => break 128 + signal,
                () = &mut watch => break 0,
                // A client task that panicked says nothing about the session.
                Some(ended) = clients.join_next() => if ended.unwrap_or(false) { break 0 },
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => {
                        clients.spawn(serve_client(Arc::clone(&daemon), stream));
                    }
                    Err(error) => {
                        // Out of file descriptors, most likely: do not spin on it.
                        eprintln!("agent-kwin daemon: accept failed: {error}");
                        sleep(Duration::from_millis(100)).await;
                    }
                },
            }
        }
    };

    daemon.retire();
    drop(listener);
    let stopping = Arc::clone(&daemon);
    // Blocking but bounded. It also stops the session if a signal ended the loop.
    if let Err(error) = tokio::task::spawn_blocking(move || stopping.engine.shutdown()).await {
        eprintln!("agent-kwin daemon: cleanup failed: {error}");
    }
    // Every call is over now; let the answers reach the clients.
    let _ = timeout(DRAIN_TIMEOUT, async { while clients.join_next().await.is_some() {} }).await;
    Ok(code)
}

/// What identifies the file at `path`, whatever later gets that name.
fn file_id(path: &Path) -> Option<(u64, u64)> {
    fs::symlink_metadata(path).ok().map(|file| (file.dev(), file.ino()))
}

impl Daemon {
    /// Remove the socket, so that the next `session start` begins a new daemon. Only once: a
    /// second removal could hit the socket of that new daemon.
    fn retire(&self) {
        let own = self.socket.is_some() && self.socket == file_id(&self.paths.socket);
        if own && !self.retired.swap(true, Ordering::SeqCst) {
            let _ = fs::remove_file(&self.paths.socket);
            let _ = fs::remove_file(&self.paths.log);
        }
    }

    /// Return once the compositor is gone, nobody used the session for its idle timeout, or no
    /// session was ever started.
    async fn watch(&self) {
        loop {
            sleep(WATCH_INTERVAL).await;
            let running = self.engine.run(|engine| engine.is_running()).await;
            let activity = lock(&self.activity);
            let expected = activity.session.is_some() || activity.born.elapsed() > START_GRACE;
            if (expected && !matches!(running, Ok(true))) || activity.expired() {
                return;
            }
        }
    }
}

/// Answer one client; returns whether the daemon is done.
async fn serve_client(daemon: Arc<Daemon>, stream: tokio::net::UnixStream) -> bool {
    if !stream.peer_cred().is_ok_and(|peer| peer.uid() == geteuid().as_raw()) {
        return false;
    }
    let (read, mut write) = stream.into_split();
    let mut lines = tokio::io::BufReader::new(read).lines();
    let Ok(Some(line)) = lines.next_line().await else { return false };
    let immediate = match serde_json::from_str::<Request>(&line) {
        Ok(request) if request.tool == STATUS_REQUEST => {
            let status = lock(&daemon.activity).status();
            let structured = serde_json::to_value(status).expect("a status is plain data");
            Err(Reply::Done { ok: true, text: String::new(), structured })
        }
        Ok(request) => Ok(request),
        Err(error) => Err(Reply::failed(format!("Invalid request: {error}"))),
    };
    let request = match immediate {
        Ok(request) => request,
        Err(reply) => {
            let _ = timeout(WRITE_TIMEOUT, write.write_all(encode(&reply).as_bytes())).await;
            return false;
        }
    };

    lock(&daemon.activity).calls += 1;
    let abandoned = Arc::new(AtomicBool::new(false));
    let mut call = pin!(daemon.engine.run({
        let abandoned = Arc::clone(&abandoned);
        let activity = Arc::clone(&daemon.activity);
        move |engine| answer(engine, &request, &abandoned, &activity)
    }));
    let finished = tokio::select! {
        outcome = &mut call => Some(outcome),
        // The client sends nothing more, so this is its end. A call still waiting for the
        // engine is dropped; one that runs is finished, so that it releases what it pressed.
        _ = lines.next_line() => None,
    };
    let outcome = match finished {
        Some(outcome) => outcome,
        None => {
            abandoned.store(true, Ordering::SeqCst);
            call.await
        }
    };
    {
        let mut activity = lock(&daemon.activity);
        activity.calls -= 1;
        activity.last_call = Instant::now();
    }
    // Shutting down: a closed connection makes a waiting `session start` begin a new daemon
    // and tells every other client that this one ended.
    let outcome = outcome.unwrap_or(Outcome { reply: None, ended: true });

    if outcome.ended {
        // Before the answer: the client's next command must not find this daemon.
        daemon.retire();
    }
    if let Some(reply) = outcome.reply {
        // A client that is gone or does not read loses its answer, nothing else.
        let _ = timeout(WRITE_TIMEOUT, write.write_all(encode(&reply).as_bytes())).await;
    }
    outcome.ended
}

/// Handle one request, on the engine's thread.
fn answer(
    engine: &mut Engine,
    request: &Request,
    abandoned: &AtomicBool,
    activity: &Mutex<Activity>,
) -> Outcome {
    let starts = starts_session(&request.tool);
    let had_session = lock(activity).session.is_some();
    let over = starts && had_session && !engine.blocks_start();
    let reply = if abandoned.load(Ordering::SeqCst) || over {
        // A second session belongs in a new daemon, with the environment of its own caller.
        None
    } else {
        Some(call(engine, request))
    };
    let running = engine.is_running();
    if running && !had_session {
        lock(activity).session = Some(Held {
            kind: if engine.is_live() { Kind::Live } else { Kind::Virtual },
            since: Instant::now(),
            idle_timeout: request.idle_timeout_s.map(Duration::from_secs),
        });
    }
    // Another command can arrive before the one that starts the session. It must not end the
    // daemon under it.
    let ended = over || (!running && (starts || had_session));
    Outcome { reply, ended }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn paths_in(dir: &std::path::Path) -> Paths {
        Paths {
            dir: dir.join("agent-kwin"),
            socket: dir.join("s.sock"),
            lock: dir.join("s.lock"),
            log: dir.join("s.log"),
        }
    }

    #[test]
    fn session_names_cannot_leave_the_directory() {
        for name in ["default", "ci-1", "a.b_C"] {
            assert_eq!(check_session_name(name), Ok(()), "{name}");
        }
        for name in ["", ".", "..", ".hidden", "a/b", "../x", "a b", "a\n", "é", &"x".repeat(65)] {
            assert!(check_session_name(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn a_missing_or_stale_socket_means_no_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        assert!(connect(&paths).unwrap().is_none());

        let listener = UnixListener::bind(&paths.socket).unwrap();
        assert!(connect(&paths).unwrap().is_some());
        drop(listener);
        assert!(paths.socket.exists());
        assert!(connect(&paths).unwrap().is_none());
    }

    #[test]
    fn a_directory_open_to_others_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        paths.create_dir().unwrap();
        paths.create_dir().unwrap();
        fs::set_permissions(&paths.dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(paths.create_dir().is_err());
    }

    #[test]
    fn a_daemon_that_dies_mid_call_gives_no_reply() {
        let request = Request {
            tool: "session_info".into(),
            arguments: Map::new(),
            consent: Consent::Unsupported,
            idle_timeout_s: None,
        };
        for partial in ["", r#"{"ok":false,"err"#] {
            let (client, mut server) = UnixStream::pair().unwrap();
            let peer = thread::spawn(move || {
                let mut line = String::new();
                BufReader::new(server.try_clone().unwrap()).read_line(&mut line).unwrap();
                server.write_all(partial.as_bytes()).unwrap();
                line
            });
            assert_eq!(exchange(client, &request).unwrap(), None, "{partial:?}");
            assert!(peer.join().unwrap().contains("session_info"));
        }
    }

    #[test]
    fn only_an_unused_session_expires() {
        let mut activity = Activity::new();
        let past = Instant::now() - Duration::from_secs(60);
        activity.last_call = past;
        assert!(!activity.expired(), "no session yet");
        activity.session = Some(Held { kind: Kind::Virtual, since: past, idle_timeout: None });
        assert!(!activity.expired(), "no timeout");
        activity.session.as_mut().unwrap().idle_timeout = Some(Duration::from_secs(60));
        assert!(activity.expired());
        assert_eq!((activity.status().idle_s, activity.status().running_s), (60, 60));
        activity.calls = 1;
        assert!(!activity.expired(), "a call runs");
        assert_eq!(activity.status().idle_s, 0);
    }

    #[test]
    fn replies_keep_their_kind_on_the_wire() {
        let done =
            Reply::Done { ok: true, text: "a\nb".into(), structured: json!({"b": 1, "a": null}) };
        let confirm =
            Reply::Confirm { ok: false, question: "Close?".into(), window_id: "{1}".into() };
        for reply in [done, confirm, Reply::failed("No session running.")] {
            let line = encode(&reply);
            assert_eq!(line.matches('\n').count(), 1);
            assert_eq!(serde_json::from_str::<Reply>(&line).unwrap(), reply);
        }
    }
}
