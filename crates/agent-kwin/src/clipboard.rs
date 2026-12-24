//! Native Wayland clipboard: reading, writing, the transient paste helper, and virtual typing.
//!
//! Everything speaks ext-data-control-v1, or zwlr-data-control-unstable-v1 on compositors that
//! only advertise that one (KWin 6.3). A Wayland selection lives in the process that offers it,
//! so owners are separate processes of this binary:
//!
//! - `__clipboard-owner` ([`owner_main`]) reads a text from stdin, owns it as the selection,
//!   writes one byte to stdout once the compositor confirmed it, and serves it until another
//!   copy replaces it.
//! - `__clipboard-paste` ([`paste_main`]) owns a text only for the length of one paste and then
//!   puts the previous selection back. [`PasteHelper`] is its parent side.
//!
//! # Paste helper protocol
//!
//! Commands on stdin:
//!
//! - `COPY <len>\n<len raw bytes>`: one per process. Snapshots every MIME type of the current
//!   selection within size, count and time bounds; if that fails nothing is changed. Then owns
//!   the text, marked as a secret for KDE clipboard managers, and prints `READY` after a
//!   compositor roundtrip. A failure before `READY` prints `ERR` and exits 2. If only the
//!   roundtrip timed out, the prior selection is restored and still served after the `ERR`.
//! - `ARM\n`: prints `ARMED`. The first text transfer that completes after it prints
//!   `TRANSFERRED`; earlier ones, reads of the secret marker and broken pipes never count, so a
//!   clipboard manager peeking at the text before `ARMED` cannot fake the paste.
//! - `RESTORE\n`: replaces the text with the snapshot, or clears the selection when there was
//!   none, and prints `RESTORED`. The helper then serves the snapshot until a later copy.
//! - `QUIT\n`: exits; while the text is owned it restores first, like stdin EOF.
//!
//! Framing errors are terminal: one `ERR protocol <why>`, the rest of stdin is discarded, and
//! stdin becomes /dev/null so a parent that still writes gets EPIPE. An owned text is restored
//! first. The exit code is then 2. Commands in the wrong phase print `ERR` and change nothing.
//!
//! `CANCELLED` means another client took the selection: the helper exits and never restores over
//! the newer copy. Stdin EOF, a phase deadline, a display error, SIGTERM and SIGINT all restore
//! an owned text, bounded in time. Only the signals also end a helper serving a snapshot.
//!
//! Exit codes: 0 done, 1 no compositor or no data-control, 2 a failure after that.
//!
//! Limits of the protocol: a transfer does not say who read it, so `TRANSFERRED` means that some
//! client read the text while armed. A copy that lands between our last event and `RESTORE`
//! cannot be detected. Payload bytes never reach argv, the environment, stdout or a file.

use std::collections::VecDeque;
use std::env;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{MemfdFlags, OFlags, fcntl_setfl, memfd_create};
use rustix::io::Errno;
use rustix::pipe::{PipeFlags, pipe_with};
use rustix::stdio::{dup2_stdin, dup2_stdout, stdin};
use signal_hook::consts::{SIGINT, SIGTERM};
use wayland_client::backend::protocol::Message;
use wayland_client::backend::{Backend, ObjectData, ObjectId, WaylandError};
use wayland_client::protocol::wl_display;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{
    Connection, Dispatch, DispatchError, EventQueue, Proxy, QueueHandle, delegate_noop,
    event_created_child,
};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_offer_v1::{self, ExtDataControlOfferV1},
    ext_data_control_source_v1::{self, ExtDataControlSourceV1},
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_offer_v1::{self, ZwlrDataControlOfferV1},
    zwlr_data_control_source_v1::{self, ZwlrDataControlSourceV1},
};

use crate::error::{Error, Result};
use crate::process;
use crate::session::SessionEnv;

const MIME_TEXT_UTF8: &str = "text/plain;charset=utf-8";
const MIME_TEXT: &str = "text/plain";
const MIME_KDE_HINT: &str = "x-kde-passwordManagerHint";
/// What a written text is offered as, in wl-copy's order.
const OWNER_MIMES: [&str; 5] = [MIME_TEXT_UTF8, MIME_TEXT, "TEXT", "STRING", "UTF8_STRING"];

/// Bound of one clipboard read or write, and of typing one text.
const OPERATION_TIMEOUT: Duration = Duration::from_secs(5);

const MAX_MIMES: usize = 32;
const MAX_MIME_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;
/// The longest text the paste helper accepts, in bytes.
pub const MAX_COPY_BYTES: usize = 1024 * 1024;
const MAX_INBUF_BYTES: usize = MAX_COPY_BYTES + 4096;
const MAX_HEADER_BYTES: usize = 64;
const CHUNK_BYTES: usize = 65536;

const CONNECT_ROUNDTRIP: Duration = Duration::from_millis(1500);
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(3);
const SET_ROUNDTRIP: Duration = Duration::from_secs(2);
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
const UNARMED_TIMEOUT: Duration = Duration::from_secs(60);
const ARMED_TIMEOUT: Duration = Duration::from_secs(120);
const IDLE_TIMEOUT: Duration = Duration::from_secs(3600);
/// Longest time the paste helper spends between `RESTORE` and `RESTORED`.
const RESTORE_ROUNDTRIP: Duration = Duration::from_secs(3);
/// Longest time the paste helper spends between its start and `READY`: two connect roundtrips,
/// the snapshot and the set_selection roundtrip. The parent waits longer than this.
pub const READY_BUDGET: Duration = Duration::from_secs(8);
/// Added to the helper's own bounds for process startup and pipe latency.
const PARENT_MARGIN: Duration = Duration::from_secs(2);

// -- Wayland plumbing -------------------------------------------------------------------------

/// Connect to the compositor of `env`.
pub(crate) fn connect(env: &SessionEnv) -> io::Result<Connection> {
    let stream = UnixStream::connect(env.wayland_socket())?;
    Connection::from_socket(stream).map_err(io::Error::other)
}

/// The C library's text for `error`, which Rust prints with the error number appended.
pub(crate) fn error_text(error: &io::Error) -> String {
    let mut text = error.to_string();
    if let Some(end) = text.rfind(" (os error ") {
        text.truncate(end);
    }
    text
}

fn timeout_until(deadline: Instant) -> Timespec {
    let left = deadline.saturating_duration_since(Instant::now());
    Timespec {
        tv_sec: i64::try_from(left.as_secs()).unwrap_or(i64::MAX),
        tv_nsec: left.subsec_nanos().into(),
    }
}

/// Dispatch queued events; if there were none, flush and poll once, up to `deadline`.
///
/// Returns the ready flags of `others`, or an empty list when it did not poll.
fn poll_events<S: 'static>(
    queue: &mut EventQueue<S>,
    state: &mut S,
    others: &[(BorrowedFd<'_>, PollFlags)],
    deadline: Option<Instant>,
) -> Result<Vec<PollFlags>, DispatchError> {
    if queue.dispatch_pending(state)? > 0 {
        return Ok(Vec::new());
    }
    // A full socket is flushed by a later call, and the read below reports a dead one.
    let _ = queue.flush();
    let Some(guard) = queue.prepare_read() else { return Ok(Vec::new()) };
    let mut fds = vec![PollFd::from_borrowed_fd(guard.connection_fd(), PollFlags::IN)];
    fds.extend(others.iter().map(|(fd, flags)| PollFd::from_borrowed_fd(*fd, *flags)));
    match poll(&mut fds, deadline.map(timeout_until).as_ref()) {
        Ok(_) | Err(Errno::INTR) => {}
        Err(error) => return Err(WaylandError::Io(error.into()).into()),
    }
    let mut ready: Vec<PollFlags> = fds.iter().map(PollFd::revents).collect();
    drop(fds);
    if !ready.remove(0).is_empty() {
        match guard.read() {
            Ok(_) => {}
            Err(WaylandError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error.into()),
        }
        queue.dispatch_pending(state)?;
    }
    Ok(ready)
}

/// The callback of a `wl_display.sync`. It is set while events are read, so every earlier event
/// has been dispatched once the [`poll_events`] call that set it returns.
struct SyncDone(AtomicBool);

impl SyncDone {
    fn start(conn: &Connection) -> Arc<Self> {
        let done = Arc::new(Self(AtomicBool::new(false)));
        // This only fails on a dead connection, which the next read reports.
        let _ = conn.send_request(
            &conn.display(),
            wl_display::Request::Sync {},
            Some(Arc::clone(&done) as Arc<dyn ObjectData>),
        );
        done
    }

    fn is_done(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

impl ObjectData for SyncDone {
    fn event(
        self: Arc<Self>,
        _: &Backend,
        _: Message<ObjectId, OwnedFd>,
    ) -> Option<Arc<dyn ObjectData>> {
        self.0.store(true, Ordering::Relaxed);
        None
    }

    fn destroyed(&self, _: ObjectId) {}
}

fn expired(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

/// Wait until the compositor handled every request so far; false when `deadline` passed first.
pub(crate) fn roundtrip<S: 'static>(
    conn: &Connection,
    queue: &mut EventQueue<S>,
    state: &mut S,
    deadline: Option<Instant>,
) -> Result<bool, DispatchError> {
    let done = SyncDone::start(conn);
    while !done.is_done() {
        if expired(deadline) {
            return Ok(false);
        }
        poll_events(queue, state, &[], deadline)?;
    }
    Ok(true)
}

/// Whether the compositor of `env` has died; one that does not answer within `limit` has not.
///
/// Connecting alone does not tell: the socket of a killed compositor takes connections until the
/// last of its threads has ended.
pub(crate) fn compositor_is_gone(env: &SessionEnv, limit: Duration) -> bool {
    use io::ErrorKind::{ConnectionRefused, NotFound};
    match connect(env) {
        Ok(conn) => {
            let mut queue = conn.new_event_queue::<()>();
            roundtrip(&conn, &mut queue, &mut (), Some(Instant::now() + limit)).is_err()
        }
        Err(error) => matches!(error.kind(), ConnectionRefused | NotFound),
    }
}

/// Whether `fd` became ready before `deadline`.
fn wait_ready(fd: BorrowedFd<'_>, flags: PollFlags, deadline: Instant) -> bool {
    loop {
        let mut fds = [PollFd::from_borrowed_fd(fd, flags)];
        match poll(&mut fds, Some(&timeout_until(deadline))) {
            Ok(count) => return count > 0,
            Err(Errno::INTR) => {}
            Err(_) => return false,
        }
    }
}

// -- Data control ------------------------------------------------------------------------------

/// Which of our selections a source carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// The text this process was started for.
    Text,
    /// The prior selection, put back after a paste.
    Restored,
}

#[derive(Debug, Clone, PartialEq)]
enum Offer {
    Ext(ExtDataControlOfferV1),
    Wlr(ZwlrDataControlOfferV1),
}

impl Offer {
    fn receive(&self, mime: &str, fd: BorrowedFd<'_>) {
        match self {
            Self::Ext(offer) => offer.receive(mime.to_owned(), fd),
            Self::Wlr(offer) => offer.receive(mime.to_owned(), fd),
        }
    }

    fn destroy(&self) {
        match self {
            Self::Ext(offer) => offer.destroy(),
            Self::Wlr(offer) => offer.destroy(),
        }
    }
}

enum Source {
    Ext(ExtDataControlSourceV1),
    Wlr(ZwlrDataControlSourceV1),
}

impl Source {
    fn destroy(&self) {
        match self {
            Self::Ext(source) => source.destroy(),
            Self::Wlr(source) => source.destroy(),
        }
    }
}

/// The manager and the seat's device of the protocol the compositor supports.
enum Control {
    Ext(ExtDataControlManagerV1, ExtDataControlDeviceV1),
    Wlr(ZwlrDataControlManagerV1, ZwlrDataControlDeviceV1),
}

impl Control {
    /// Create a source with these MIME types and make it the selection.
    fn select<'a>(
        &self,
        qh: &QueueHandle<Events>,
        role: Role,
        mimes: impl Iterator<Item = &'a str>,
    ) -> Source {
        match self {
            Self::Ext(manager, device) => {
                let source = manager.create_data_source(qh, role);
                mimes.for_each(|mime| source.offer(mime.to_owned()));
                device.set_selection(Some(&source));
                Source::Ext(source)
            }
            Self::Wlr(manager, device) => {
                let source = manager.create_data_source(qh, role);
                mimes.for_each(|mime| source.offer(mime.to_owned()));
                device.set_selection(Some(&source));
                Source::Wlr(source)
            }
        }
    }

    fn clear_selection(&self) {
        match self {
            Self::Ext(_, device) => device.set_selection(None),
            Self::Wlr(_, device) => device.set_selection(None),
        }
    }
}

enum Event {
    Selection(Option<Offer>),
    PrimarySelection(Option<Offer>),
    Finished,
    Send { role: Role, mime: String, fd: OwnedFd },
    Cancelled(Role),
}

/// Dispatch state: collects what the compositor says for the owner of the connection.
#[derive(Default)]
struct Events {
    /// Name and interface of every global.
    globals: Vec<(u32, String)>,
    /// Live offers and their MIME types.
    offers: Vec<(Offer, Vec<String>)>,
    queue: VecDeque<Event>,
}

impl Events {
    fn add_mime(&mut self, offer: &Offer, mime: String) {
        if let Some((_, mimes)) = self.offers.iter_mut().find(|(known, _)| known == offer) {
            mimes.push(mime);
        }
    }

    fn mimes(&self, offer: &Offer) -> &[String] {
        self.offers.iter().find(|(known, _)| known == offer).map_or(&[], |(_, mimes)| mimes)
    }

    /// Destroy `offer` unless that already happened.
    fn discard(&mut self, offer: &Offer) {
        if let Some(index) = self.offers.iter().position(|(known, _)| known == offer) {
            self.offers.swap_remove(index).0.destroy();
        }
    }
}

impl Dispatch<WlRegistry, ()> for Events {
    fn event(
        state: &mut Self,
        _: &WlRegistry,
        event: wl_registry::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, .. } = event {
            state.globals.push((name, interface));
        }
    }
}

delegate_noop!(Events: ignore WlSeat);
delegate_noop!(Events: ignore ExtDataControlManagerV1);
delegate_noop!(Events: ignore ZwlrDataControlManagerV1);
delegate_noop!(Events: ignore ZwpVirtualKeyboardManagerV1);
delegate_noop!(Events: ignore ZwpVirtualKeyboardV1);

/// Both protocols have the same events under different type names.
macro_rules! dispatch_data_control {
    (
        $variant:ident,
        $device_mod:ident::$device:ident,
        $offer_mod:ident::$offer:ident,
        $source_mod:ident::$source:ident
    ) => {
        impl Dispatch<$device, ()> for Events {
            fn event(
                state: &mut Self,
                _: &$device,
                event: $device_mod::Event,
                (): &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                match event {
                    $device_mod::Event::DataOffer { id } => {
                        state.offers.push((Offer::$variant(id), Vec::new()));
                    }
                    $device_mod::Event::Selection { id } => {
                        state.queue.push_back(Event::Selection(id.map(Offer::$variant)));
                    }
                    $device_mod::Event::PrimarySelection { id } => {
                        state.queue.push_back(Event::PrimarySelection(id.map(Offer::$variant)));
                    }
                    $device_mod::Event::Finished => state.queue.push_back(Event::Finished),
                    _ => {}
                }
            }

            event_created_child!(Events, $device, [
                $device_mod::EVT_DATA_OFFER_OPCODE => ($offer, ()),
            ]);
        }

        impl Dispatch<$offer, ()> for Events {
            fn event(
                state: &mut Self,
                offer: &$offer,
                event: $offer_mod::Event,
                (): &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                if let $offer_mod::Event::Offer { mime_type } = event {
                    state.add_mime(&Offer::$variant(offer.clone()), mime_type);
                }
            }
        }

        impl Dispatch<$source, Role> for Events {
            fn event(
                state: &mut Self,
                _: &$source,
                event: $source_mod::Event,
                role: &Role,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                match event {
                    $source_mod::Event::Send { mime_type, fd } => {
                        state.queue.push_back(Event::Send { role: *role, mime: mime_type, fd });
                    }
                    $source_mod::Event::Cancelled => state.queue.push_back(Event::Cancelled(*role)),
                    _ => {}
                }
            }
        }
    };
}

dispatch_data_control!(
    Ext,
    ext_data_control_device_v1::ExtDataControlDeviceV1,
    ext_data_control_offer_v1::ExtDataControlOfferV1,
    ext_data_control_source_v1::ExtDataControlSourceV1
);
dispatch_data_control!(
    Wlr,
    zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
    zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
    zwlr_data_control_source_v1::ZwlrDataControlSourceV1
);

enum Missing {
    DataControl,
    Seat,
}

struct Client {
    conn: Connection,
    registry: WlRegistry,
    queue: EventQueue<Events>,
    events: Events,
}

impl Client {
    fn new(conn: Connection) -> Self {
        let queue = conn.new_event_queue();
        let registry = conn.display().get_registry(&queue.handle(), ());
        Self { conn, registry, queue, events: Events::default() }
    }

    fn poll(
        &mut self,
        others: &[(BorrowedFd<'_>, PollFlags)],
        deadline: Option<Instant>,
    ) -> Result<Vec<PollFlags>, DispatchError> {
        poll_events(&mut self.queue, &mut self.events, others, deadline)
    }

    fn roundtrip(&mut self, deadline: Option<Instant>) -> Result<bool, DispatchError> {
        roundtrip(&self.conn, &mut self.queue, &mut self.events, deadline)
    }

    /// Bind version 1 of the first global with this interface.
    fn bind<I: Proxy + 'static>(&self) -> Option<I>
    where
        Events: Dispatch<I, ()>,
    {
        let wanted = I::interface().name;
        let (name, _) = self.events.globals.iter().find(|(_, interface)| interface == wanted)?;
        Some(self.registry.bind(*name, 1, &self.queue.handle(), ()))
    }

    /// Bind data control for the first seat; the globals must have arrived.
    fn control(&self) -> Result<Control, Missing> {
        let qh = self.queue.handle();
        let seat = || self.bind::<WlSeat>().ok_or(Missing::Seat);
        if let Some(manager) = self.bind::<ExtDataControlManagerV1>() {
            let device = manager.get_data_device(&seat()?, &qh, ());
            Ok(Control::Ext(manager, device))
        } else if let Some(manager) = self.bind::<ZwlrDataControlManagerV1>() {
            let device = manager.get_data_device(&seat()?, &qh, ());
            Ok(Control::Wlr(manager, device))
        } else {
            Err(Missing::DataControl)
        }
    }

    /// Fetch the globals and bind data control, for plain reads and writes.
    fn open(&mut self, deadline: Option<Instant>) -> Result<Control, String> {
        if !self.roundtrip(deadline).map_err(|error| error.to_string())? {
            return Err(timed_out());
        }
        self.control().map_err(|missing| {
            let global = match missing {
                Missing::DataControl => "ext_data_control_manager_v1",
                Missing::Seat => "seat",
            };
            format!(
                "The compositor does not seem to implement {global}, \
                 which is required for the clipboard to work\n"
            )
        })
    }
}

fn timed_out() -> String {
    format!("timed out after {} seconds", OPERATION_TIMEOUT.as_secs())
}

// -- Payloads ----------------------------------------------------------------------------------

/// Clipboard bytes that are zeroed when the last holder drops them.
struct Wiped(Vec<u8>);

impl Drop for Wiped {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

fn wipe(bytes: &mut [u8]) {
    bytes.fill(0);
    // Keeps the compiler from removing the fill of memory that is about to be freed.
    std::hint::black_box(bytes);
}

enum Progress {
    More,
    Complete,
    Broken,
}

/// One non-blocking write of a payload into a requester's pipe.
struct Transfer {
    fd: OwnedFd,
    data: Rc<Wiped>,
    offset: usize,
}

impl Transfer {
    fn new(fd: OwnedFd, data: Rc<Wiped>) -> Self {
        // If this fails the write merely blocks until the requester reads.
        let _ = fcntl_setfl(&fd, OFlags::NONBLOCK);
        Self { fd, data, offset: 0 }
    }

    /// Write one chunk; call it when the pipe is writable.
    fn step(&mut self) -> Progress {
        let rest = &self.data.0[self.offset..];
        match rustix::io::write(&self.fd, &rest[..rest.len().min(CHUNK_BYTES)]) {
            Ok(written) => {
                self.offset += written;
                if self.offset >= self.data.0.len() { Progress::Complete } else { Progress::More }
            }
            Err(Errno::AGAIN | Errno::INTR) => Progress::More,
            Err(_) => Progress::Broken,
        }
    }
}

// -- Reading -----------------------------------------------------------------------------------

/// The session clipboard as text, like `wl-paste --no-newline`.
pub fn read_text(env: &SessionEnv) -> Result<String> {
    let bytes = paste(env, Instant::now() + OPERATION_TIMEOUT)
        .map_err(|why| Error::Runtime(format!("Failed to read clipboard: {why}")))?;
    Ok(String::from_utf8(bytes)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()))
}

/// The error texts are wl-paste's, including their final newline.
fn paste(env: &SessionEnv, deadline: Instant) -> Result<Vec<u8>, String> {
    let conn = connect(env).map_err(|error| connection_error(env, &error))?;
    let mut client = Client::new(conn);
    client.open(Some(deadline))?;
    let offer = loop {
        match client.events.queue.pop_front() {
            Some(Event::Selection(Some(offer))) => break offer,
            Some(Event::Selection(None)) => return Err("Nothing is copied\n".to_owned()),
            Some(_) => {}
            None if Instant::now() >= deadline => return Err(timed_out()),
            None => {
                client.poll(&[], Some(deadline)).map_err(|error| error.to_string())?;
            }
        }
    };
    let Some(mime) = preferred_mime(client.events.mimes(&offer)) else {
        return Err("Nothing is copied\n".to_owned());
    };
    let (reader, writer) = pipe_with(PipeFlags::CLOEXEC).map_err(|error| error.to_string())?;
    offer.receive(mime, writer.as_fd());
    client.queue.flush().map_err(|error| error.to_string())?;
    // The end of the data is only seen once every copy of the write end is closed.
    drop(writer);

    let mut reader = File::from(reader);
    let mut bytes = Vec::new();
    let mut chunk = vec![0; CHUNK_BYTES];
    loop {
        if !wait_ready(reader.as_fd(), PollFlags::IN, deadline) {
            return Err(timed_out());
        }
        match reader.read(&mut chunk) {
            Ok(0) => return Ok(bytes),
            Ok(count) => bytes.extend_from_slice(&chunk[..count]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error_text(&error)),
        }
    }
}

/// wl-paste's explanation of a failed connection.
fn connection_error(env: &SessionEnv, error: &io::Error) -> String {
    let var = |name: &str| env.vars.get(OsStr::new(name)).map(|value| value.to_string_lossy());
    let mut text = format!("Failed to connect to a Wayland server: {}\n", error_text(error));
    let display = var("WAYLAND_DISPLAY");
    text += &match &display {
        Some(display) => format!("Note: WAYLAND_DISPLAY is set to {display}\n"),
        None => "Note: WAYLAND_DISPLAY is unset (falling back to wayland-0)\n".to_owned(),
    };
    let display = display.as_deref().unwrap_or("wayland-0");
    match var("XDG_RUNTIME_DIR") {
        Some(dir) => {
            text += &format!("Note: XDG_RUNTIME_DIR is set to {dir}\n");
            if !display.starts_with('/') {
                text += &format!(
                    "Please check whether {dir}/{display} socket exists and is accessible.\n"
                );
            }
        }
        None => text += "Note: XDG_RUNTIME_DIR is unset\n",
    }
    text
}

/// The type wl-paste asks for: UTF-8 text, plain text, any text, then whatever comes first.
fn preferred_mime(mimes: &[String]) -> Option<&str> {
    let exact = |wanted: &str| mimes.iter().find(|mime| *mime == wanted);
    exact(MIME_TEXT_UTF8)
        .or_else(|| exact(MIME_TEXT))
        .or_else(|| mimes.iter().find(|mime| is_text(mime)))
        .or_else(|| mimes.first())
        .map(String::as_str)
}

/// wl-clipboard's heuristic for textual types.
fn is_text(mime: &str) -> bool {
    mime.starts_with("text/")
        || ["TEXT", "STRING", "UTF8_STRING"].contains(&mime)
        || mime.contains("json")
        || mime.contains("application/vnd.ms-publisher")
        || ["script", "xml", "yaml", "csv", "ini", "pgp-keys"]
            .iter()
            .any(|suffix| mime.ends_with(suffix))
}

// -- Writing -----------------------------------------------------------------------------------

/// This binary running a hidden subcommand in the session's environment.
fn own_command(subcommand: &str, env: &SessionEnv) -> Command {
    let mut command = process::own_command(subcommand);
    command
        .env_clear()
        .envs(&env.vars)
        .stdout(Stdio::piped())
        // An owner outlives this process, so it must not hold on to our stderr.
        .stderr(Stdio::null());
    process::close_descriptors(&mut command);
    command
}

/// Collect the exit status of a child that ends on its own terms, whenever that is.
fn reap_later(mut child: Child) {
    // Without a thread it stays a zombie until this process ends.
    let _ = thread::Builder::new().spawn(move || child.wait());
}

/// Own the session clipboard with `text`. The owner is a process that outlives this one and
/// serves the text until something replaces it.
pub fn write_text(env: &SessionEnv, text: &str) -> Result<()> {
    let failed = |why: String| Error::Runtime(format!("Failed to set clipboard: {why}"));
    let deadline = Instant::now() + OPERATION_TIMEOUT;
    // A file instead of a pipe: handing over a large text can then never block on the child.
    let memfd = memfd_create("agent-kwin-clipboard", MemfdFlags::CLOEXEC)
        .map_err(|error| failed(error.to_string()))?;
    let mut file = File::from(memfd);
    file.write_all(text.as_bytes())
        .and_then(|()| file.rewind())
        .map_err(|error| failed(error.to_string()))?;
    let mut child = own_command("__clipboard-owner", env)
        .stdin(file)
        .spawn()
        .map_err(|error| failed(error.to_string()))?;
    let mut stdout = child.stdout.take().expect("stdout is piped");

    if !wait_ready(stdout.as_fd(), PollFlags::IN, deadline) {
        // Both only fail when the owner is gone already.
        let _ = child.kill();
        let _ = child.wait();
        return Err(failed(format!(
            "wl-copy did not confirm the selection within {}s",
            OPERATION_TIMEOUT.as_secs()
        )));
    }
    if stdout.read(&mut [0]).is_ok_and(|count| count == 1) {
        reap_later(child);
        return Ok(());
    }
    // It exited without a confirmation; with status 0 a newer copy already replaced the text.
    let status = child.wait()?;
    if status.success() {
        return Ok(());
    }
    let code = status.code().unwrap_or_else(|| -status.signal().unwrap_or_default());
    Err(failed(format!("wl-copy exited with status {code}")))
}

/// Entry point of `agent-kwin __clipboard-owner`: own the text on stdin until it is replaced.
pub fn owner_main(args: &[String]) -> i32 {
    if !args.is_empty() {
        eprintln!("usage: agent-kwin __clipboard-owner < text");
        return 1;
    }
    match own_stdin() {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("agent-kwin-clipboard: {}", why.trim_end());
            1
        }
    }
}

fn own_stdin() -> Result<(), String> {
    // Leave the caller's process group and directory: this process outlives the caller. setsid
    // fails only for a group leader, which is detached already.
    let _ = rustix::process::setsid();
    let _ = env::set_current_dir("/");
    let mut text = Vec::new();
    io::stdin().lock().read_to_end(&mut text).map_err(|error| error.to_string())?;
    let text = Rc::new(Wiped(text));

    // No deadlines: the caller kills an owner that does not confirm in time.
    let conn = Connection::connect_to_env().map_err(|error| error.to_string())?;
    let mut client = Client::new(conn);
    let control = client.open(None)?;
    control.select(&client.queue.handle(), Role::Text, OWNER_MIMES.into_iter());
    let confirmed = SyncDone::start(&client.conn);
    let mut announced = false;
    let mut cancelled = false;
    let mut transfers: Vec<Transfer> = Vec::new();
    loop {
        while let Some(event) = client.events.queue.pop_front() {
            match event {
                Event::Send { mime, fd, .. } => {
                    let data = if mime == MIME_KDE_HINT {
                        Rc::new(Wiped(b"public".to_vec()))
                    } else {
                        Rc::clone(&text)
                    };
                    transfers.push(Transfer::new(fd, data));
                }
                Event::Cancelled(_) => cancelled = true,
                Event::Selection(Some(offer)) | Event::PrimarySelection(Some(offer)) => {
                    client.events.discard(&offer);
                }
                Event::Selection(None) | Event::PrimarySelection(None) | Event::Finished => {}
            }
        }
        // Whoever asked before the replacement still gets the whole text.
        if cancelled && transfers.is_empty() {
            return Ok(());
        }
        if confirmed.is_done() && !announced && !cancelled {
            announced = true;
            announce().map_err(|error| error.to_string())?;
        }
        let waits: Vec<_> =
            transfers.iter().map(|transfer| (transfer.fd.as_fd(), PollFlags::OUT)).collect();
        let ready = poll_events(&mut client.queue, &mut client.events, &waits, None)
            .map_err(|error| error.to_string())?;
        drop(waits);
        let mut ready = ready.into_iter();
        transfers.retain_mut(|transfer| {
            ready.next().is_none_or(|flags| flags.is_empty())
                || matches!(transfer.step(), Progress::More)
        });
    }
}

/// Tell the parent that the selection is set, then let go of its pipe and the text's file.
fn announce() -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    let null = File::options().read(true).write(true).open("/dev/null")?;
    dup2_stdout(&null)?;
    dup2_stdin(&null)?;
    Ok(())
}

// -- Paste helper: parent side -----------------------------------------------------------------

/// An event line of the paste helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteEvent {
    Ready,
    Armed,
    Transferred,
    Cancelled,
    Restored,
    Err,
}

impl PasteEvent {
    fn parse(line: &[u8]) -> Option<Self> {
        match line.split(|byte| *byte == b' ').next()? {
            b"READY" => Some(Self::Ready),
            b"ARMED" => Some(Self::Armed),
            b"TRANSFERRED" => Some(Self::Transferred),
            b"CANCELLED" => Some(Self::Cancelled),
            b"RESTORED" => Some(Self::Restored),
            b"ERR" => Some(Self::Err),
            _ => None,
        }
    }
}

/// Drives one paste helper process.
///
/// The helper is never signalled: once it serves a restored selection, killing it would drop
/// the user's previous clipboard. [`Self::release`] only restores and closes its stdin.
pub struct PasteHelper {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    buffer: Vec<u8>,
    eof: bool,
    /// True between READY and RESTORED, CANCELLED or exit: the text is the current selection and
    /// the prior one only lives in the helper.
    owns_text: bool,
    /// Set by RESTORED (prior selection back) or CANCELLED (a newer copy replaced ours), the
    /// only outcomes that leave the clipboard correct.
    settled: bool,
}

impl PasteHelper {
    pub fn spawn(env: &SessionEnv) -> Result<Self> {
        let mut child = own_command("__clipboard-paste", env).stdin(Stdio::piped()).spawn()?;
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        // Writes go through send(), bounded by the caller's deadline.
        fcntl_setfl(&stdin, OFlags::NONBLOCK).map_err(io::Error::from)?;
        Ok(Self {
            child,
            stdin,
            stdout,
            buffer: Vec::new(),
            eof: false,
            owns_text: false,
            settled: false,
        })
    }

    /// Write `data` to the helper; false when it is gone or `deadline` passed.
    pub fn send(&mut self, data: &[u8], deadline: Instant) -> bool {
        let mut rest = data;
        while !rest.is_empty() {
            if !wait_ready(self.stdin.as_fd(), PollFlags::OUT, deadline) {
                return false;
            }
            match rustix::io::write(&self.stdin, rest) {
                Ok(written) => rest = &rest[written..],
                Err(Errno::AGAIN | Errno::INTR) => {}
                Err(_) => return false,
            }
        }
        true
    }

    /// The next event, or `None` on timeout or helper exit.
    pub fn next_event(&mut self, timeout: Duration) -> Option<PasteEvent> {
        let deadline = Instant::now() + timeout;
        loop {
            let Some(line) = self.read_line(deadline) else {
                if self.eof {
                    self.owns_text = false;
                }
                return None;
            };
            let Some(event) = PasteEvent::parse(&line) else { continue };
            match event {
                PasteEvent::Ready => self.owns_text = true,
                PasteEvent::Restored | PasteEvent::Cancelled => {
                    self.owns_text = false;
                    self.settled = true;
                }
                PasteEvent::Armed | PasteEvent::Transferred | PasteEvent::Err => {}
            }
            return Some(event);
        }
    }

    fn read_line(&mut self, deadline: Instant) -> Option<Vec<u8>> {
        loop {
            if let Some(end) = self.buffer.iter().position(|byte| *byte == b'\n') {
                let mut line: Vec<u8> = self.buffer.drain(..=end).collect();
                line.pop();
                return Some(line);
            }
            if self.eof || !wait_ready(self.stdout.as_fd(), PollFlags::IN, deadline) {
                return None;
            }
            let mut chunk = [0; 4096];
            match self.stdout.read(&mut chunk) {
                Ok(0) => self.eof = true,
                Ok(count) => self.buffer.extend_from_slice(&chunk[..count]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return None,
            }
        }
    }

    /// Put the prior selection back if needed and detach from the helper.
    ///
    /// False when the helper owned the text and neither RESTORED nor CANCELLED was confirmed.
    pub fn release(mut self) -> bool {
        if self.owns_text {
            let deadline = Instant::now() + RESTORE_ROUNDTRIP + PARENT_MARGIN;
            // A failed send may mean the helper already exited after CANCELLED; still read what
            // it reported before judging.
            self.send(b"RESTORE\n", deadline);
            while self.owns_text {
                let left = deadline.saturating_duration_since(Instant::now());
                if matches!(self.next_event(left), None | Some(PasteEvent::Err)) {
                    break;
                }
            }
        }
        let settled = self.settled || (!self.owns_text && !self.eof);
        // EOF tells a helper that still owns the text to restore on its own; one serving the
        // restored selection keeps running until replaced.
        drop(self.stdin);
        drop(self.stdout);
        reap_later(self.child);
        settled
    }
}

// -- Paste helper: command framing -------------------------------------------------------------

/// One command line. Unknown and malformed ones are errors.
#[derive(Debug, PartialEq, Eq)]
enum Header {
    Blank,
    Copy(usize),
    Arm,
    Restore,
    Quit,
}

impl Header {
    /// Parse the line at the start of `buffer`, if it is complete, and return the length it takes.
    fn read(buffer: &[u8]) -> Result<Option<(Self, usize)>, &'static str> {
        let window = &buffer[..buffer.len().min(MAX_HEADER_BYTES + 1)];
        let Some(end) = window.iter().position(|byte| *byte == b'\n') else {
            return if buffer.len() > MAX_HEADER_BYTES {
                Err("command line too long")
            } else {
                Ok(None)
            };
        };
        let mut words =
            window[..end].split(u8::is_ascii_whitespace).filter(|word| !word.is_empty());
        let header = match words.next().map(<[u8]>::to_ascii_uppercase).as_deref() {
            None => Self::Blank,
            Some(b"COPY") => match (words.next(), words.next()) {
                (Some(digits), None) if digits.iter().all(u8::is_ascii_digit) => {
                    let length: Option<usize> =
                        str::from_utf8(digits).ok().and_then(|text| text.parse().ok());
                    // Digits that do not parse overflow, so they are out of bounds as well.
                    match length {
                        Some(length) if length <= MAX_COPY_BYTES => Self::Copy(length),
                        _ => return Err("copy length out of bounds"),
                    }
                }
                _ => return Err("bad copy length"),
            },
            Some(b"ARM") => Self::Arm,
            Some(b"RESTORE") => Self::Restore,
            Some(b"QUIT") => Self::Quit,
            Some(_) => return Err("unknown command"),
        };
        Ok(Some((header, end + 1)))
    }
}

enum Request {
    Copy(Wiped),
    Arm,
    Restore,
    Quit,
}

/// The stdin of the paste helper, cut into commands.
#[derive(Default)]
struct Framing {
    buffer: Vec<u8>,
    /// The first byte whose line has not been validated yet.
    scanned: usize,
    /// The payload length of a consumed COPY header.
    copy_length: Option<usize>,
}

impl Framing {
    /// Buffer input and validate its complete command lines without consuming them, so that a
    /// bad header is rejected on arrival, even while the helper is still connecting. A COPY
    /// header ends the scan: what follows it is payload.
    fn push(&mut self, chunk: &[u8]) -> Result<(), &'static str> {
        self.buffer.extend_from_slice(chunk);
        if self.buffer.len() > MAX_INBUF_BYTES {
            return Err("stdin input exceeds bound");
        }
        if self.copy_length.is_some() {
            return Ok(());
        }
        while let Some((header, length)) = Header::read(&self.buffer[self.scanned..])? {
            if matches!(header, Header::Copy(_)) {
                break;
            }
            self.scanned += length;
        }
        Ok(())
    }

    /// The next complete command.
    fn next(&mut self) -> Result<Option<Request>, &'static str> {
        loop {
            if let Some(length) = self.copy_length {
                if self.buffer.len() < length {
                    return Ok(None);
                }
                let payload = Wiped(self.buffer[..length].to_vec());
                self.consume(length);
                self.copy_length = None;
                return Ok(Some(Request::Copy(payload)));
            }
            let Some((header, length)) = Header::read(&self.buffer)? else { return Ok(None) };
            self.consume(length);
            match header {
                Header::Blank => {}
                Header::Copy(length) => self.copy_length = Some(length),
                Header::Arm => return Ok(Some(Request::Arm)),
                Header::Restore => return Ok(Some(Request::Restore)),
                Header::Quit => return Ok(Some(Request::Quit)),
            }
        }
    }

    fn consume(&mut self, length: usize) {
        wipe(&mut self.buffer[..length]);
        self.buffer.drain(..length);
        // The drain moved the tail down and left its old copy behind the new end.
        wipe_spare(&mut self.buffer, length);
        self.scanned = self.scanned.saturating_sub(length);
    }

    fn clear(&mut self) {
        wipe(&mut self.buffer);
        *self = Self::default();
    }
}

impl Drop for Framing {
    fn drop(&mut self) {
        wipe(&mut self.buffer);
    }
}

/// Zero the `length` bytes right after the end of `buffer`, which it held until just now.
fn wipe_spare(buffer: &mut Vec<u8>, length: usize) {
    let end = buffer.len();
    buffer.resize(end + length, 0);
    std::hint::black_box(&mut buffer[end..]);
    buffer.truncate(end);
}

// -- Paste helper: process ---------------------------------------------------------------------

/// Why a wait ended early.
enum Stop {
    /// The current operation failed.
    Abort(String),
    /// SIGTERM or SIGINT.
    Terminate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Setting,
    Unarmed,
    Armed,
    Restoring,
    RestoreOwned,
}

impl Phase {
    /// Whether the text is, or may be, the current selection.
    fn owns_text(self) -> bool {
        matches!(self, Self::Setting | Self::Unarmed | Self::Armed | Self::Restoring)
    }
}

/// What a wait of the paste helper listens to, besides Wayland, stdin and signals.
#[derive(Clone, Copy)]
enum Watch<'a> {
    Nothing,
    Pipe(BorrowedFd<'a>),
    /// Pipes of clients that are reading from us; only the main loop serves them.
    Sends,
}

type Payloads = Vec<(String, Rc<Wiped>)>;

/// A source that owns, or is about to own, the selection.
struct OwnedSource {
    proxy: Source,
    payloads: Payloads,
}

struct PendingSend {
    transfer: Transfer,
    role: Role,
    /// Whether its completion can be the requested paste.
    is_paste: bool,
    deadline: Instant,
    writable: bool,
}

struct Paster {
    client: Client,
    /// Set once connected, before any command runs.
    control: Option<Control>,
    signals: UnixStream,
    terminating: bool,
    framing: Framing,
    stdin_open: bool,
    protocol_failed: bool,
    device_finished: bool,
    /// The current selection's offer, and how often the selection changed.
    selection: Option<Offer>,
    generation: u64,
    phase: Phase,
    /// `None` while serving a restored selection, which has no expiry.
    phase_deadline: Option<Instant>,
    copied: bool,
    set_cancelled: bool,
    transferred: bool,
    prior: Payloads,
    text: Option<OwnedSource>,
    restored: Option<OwnedSource>,
    sends: Vec<PendingSend>,
    exit_code: i32,
    done: bool,
}

/// Entry point of `agent-kwin __clipboard-paste`; see the module documentation.
pub fn paste_main() -> i32 {
    // The helper may outlive its parent. This fails only for a group leader, which is detached
    // already.
    let _ = rustix::process::setsid();
    let signals = match signal_stream() {
        Ok(signals) => signals,
        Err(error) => {
            say(&format!("ERR {error}"));
            return 1;
        }
    };
    match Connection::connect_to_env() {
        Ok(conn) => Paster::new(Client::new(conn), signals).run(),
        Err(_) => {
            say("ERR wl_display_connect failed (WAYLAND_DISPLAY unset?)");
            1
        }
    }
}

/// A stream that becomes readable on SIGTERM and SIGINT.
fn signal_stream() -> io::Result<UnixStream> {
    let (reader, writer) = UnixStream::pair()?;
    signal_hook::low_level::pipe::register(SIGTERM, writer.try_clone()?)?;
    signal_hook::low_level::pipe::register(SIGINT, writer)?;
    Ok(reader)
}

fn say(line: &str) {
    let mut stdout = io::stdout().lock();
    // The parent may be gone; the helper carries on regardless.
    let _ = writeln!(stdout, "{line}").and_then(|()| stdout.flush());
}

fn diagnose(message: &str) {
    let _ = writeln!(io::stderr(), "agent-kwin-clipboard: {message}");
}

impl Paster {
    fn new(client: Client, signals: UnixStream) -> Self {
        Self {
            client,
            control: None,
            signals,
            terminating: false,
            framing: Framing::default(),
            stdin_open: true,
            protocol_failed: false,
            device_finished: false,
            selection: None,
            generation: 0,
            phase: Phase::Idle,
            phase_deadline: Some(Instant::now() + IDLE_TIMEOUT),
            copied: false,
            set_cancelled: false,
            transferred: false,
            prior: Vec::new(),
            text: None,
            restored: None,
            sends: Vec::new(),
            exit_code: 0,
            done: false,
        }
    }

    fn run(mut self) -> i32 {
        match self.connect() {
            Ok(()) => {}
            Err(Stop::Terminate) => return 1,
            Err(Stop::Abort(why)) => {
                // A protocol error already printed its ERR and set the exit code.
                if !self.protocol_failed {
                    self.fail(&why);
                    self.exit_code = 1;
                }
                return self.exit_code;
            }
        }
        match self.serve() {
            Ok(()) => {}
            Err(Stop::Terminate) => {
                if self.phase.owns_text() {
                    // A second signal ends even the restore.
                    let _ = self.abort_owned(false);
                }
                if !self.protocol_failed {
                    self.exit_code = 0;
                }
            }
            Err(Stop::Abort(why)) => {
                if !self.protocol_failed {
                    self.fail(&why);
                }
                self.exit_code = 2;
            }
        }
        self.exit_code
    }

    fn connect(&mut self) -> Result<(), Stop> {
        let abort = |why: &str| Stop::Abort(why.to_owned());
        if !self.roundtrip(CONNECT_ROUNDTRIP)? {
            return Err(abort("registry roundtrip timed out"));
        }
        self.control = Some(self.client.control().map_err(|missing| match missing {
            Missing::DataControl => abort("compositor lacks ext/zwlr data-control protocol"),
            Missing::Seat => abort("no wl_seat global"),
        })?);
        if !self.roundtrip(CONNECT_ROUNDTRIP)? {
            return Err(abort("device roundtrip timed out"));
        }
        Ok(())
    }

    fn serve(&mut self) -> Result<(), Stop> {
        while !self.done {
            self.service_sends();
            self.run_commands()?;
            if self.done {
                break;
            }
            let late = expired(self.phase_deadline);
            if self.phase == Phase::Idle && (!self.stdin_open || late) {
                break; // Nothing is owned: the parent is gone or never sent COPY.
            }
            if self.phase.owns_text() && !self.stdin_open {
                self.abort_owned(true)?;
                continue;
            }
            if matches!(self.phase, Phase::Unarmed | Phase::Armed) && late {
                diagnose("phase deadline reached");
                self.abort_owned(true)?;
                continue;
            }
            let deadline =
                self.sends.iter().map(|send| send.deadline).chain(self.phase_deadline).min();
            match self.pump(deadline, Watch::Sends) {
                Ok(_) => {}
                Err(Stop::Abort(why)) if self.phase.owns_text() => {
                    diagnose(&format!("display error: {why}"));
                    self.abort_owned(true)?;
                }
                Err(stop) => return Err(stop),
            }
        }
        Ok(())
    }

    fn fail(&self, why: &str) {
        say(&format!("ERR {why}"));
    }

    // -- Waiting --

    fn check_alive(&self) -> Result<(), Stop> {
        if self.device_finished {
            return Err(Stop::Abort("data-control device finished".to_owned()));
        }
        // A framing error found while draining stdin is terminal before READY: stop waiting
        // instead of sitting out the deadline.
        if self.protocol_failed && self.phase == Phase::Idle {
            return Err(Stop::Abort("stdin protocol error".to_owned()));
        }
        Ok(())
    }

    /// Wait once, up to `deadline`, and handle what arrived. Stdin is only buffered; commands
    /// run in the main loop. Returns whether the watched pipe is readable.
    fn pump(&mut self, deadline: Option<Instant>, watch: Watch<'_>) -> Result<bool, Stop> {
        self.check_alive()?;
        if self.terminating {
            self.terminating = false;
            return Err(Stop::Terminate);
        }
        let mut fds = vec![(self.signals.as_fd(), PollFlags::IN)];
        if self.stdin_open {
            fds.push((stdin(), PollFlags::IN));
        }
        let watched = fds.len();
        match watch {
            Watch::Nothing => {}
            Watch::Pipe(fd) => fds.push((fd, PollFlags::IN)),
            Watch::Sends => {
                fds.extend(self.sends.iter().map(|send| (send.transfer.fd.as_fd(), PollFlags::OUT)))
            }
        }
        let ready = poll_events(&mut self.client.queue, &mut self.client.events, &fds, deadline)
            .map_err(|error| Stop::Abort(format!("display dispatch failed ({error})")))?;
        drop(fds);
        let is_ready = |slot: usize| ready.get(slot).is_some_and(|flags| !flags.is_empty());

        if matches!(watch, Watch::Sends) {
            for (index, send) in self.sends.iter_mut().enumerate() {
                send.writable = is_ready(watched + index);
            }
        }
        if is_ready(0) {
            self.terminating = true;
            // The bytes only wake the poll; the flag carries the signal.
            let _ = (&self.signals).read(&mut [0; 64]);
        }
        if self.stdin_open && is_ready(1) {
            self.read_stdin();
        }
        while let Some(event) = self.client.events.queue.pop_front() {
            self.handle(event);
        }
        self.check_alive()?;
        Ok(matches!(watch, Watch::Pipe(_)) && is_ready(watched))
    }

    /// A compositor roundtrip; false on timeout.
    fn roundtrip(&mut self, timeout: Duration) -> Result<bool, Stop> {
        let deadline = Instant::now() + timeout;
        let done = SyncDone::start(&self.client.conn);
        while !done.is_done() {
            if Instant::now() >= deadline {
                return Ok(false);
            }
            self.pump(Some(deadline), Watch::Nothing)?;
        }
        Ok(true)
    }

    fn read_stdin(&mut self) {
        let mut chunk = [0u8; CHUNK_BYTES];
        match rustix::io::read(stdin(), &mut chunk[..]) {
            Ok(0) => self.stdin_open = false,
            Ok(count) => {
                if let Err(why) = self.framing.push(&chunk[..count]) {
                    self.protocol_error(why);
                }
                wipe(&mut chunk[..count]);
            }
            Err(Errno::INTR | Errno::AGAIN) => {}
            Err(_) => self.stdin_open = false,
        }
    }

    /// A framing error: nothing after it can be told apart from payload, so stop reading.
    fn protocol_error(&mut self, why: &str) {
        self.protocol_failed = true;
        self.framing.clear();
        if self.stdin_open {
            self.stdin_open = false;
            if let Ok(null) = File::open("/dev/null") {
                // Closes the pipe, so a parent that is still writing gets EPIPE.
                let _ = dup2_stdin(&null);
            }
        }
        self.fail(&format!("protocol {why}"));
        self.exit_code = 2;
        if self.phase == Phase::Idle {
            self.done = true;
        }
    }

    // -- Wayland events --

    fn handle(&mut self, event: Event) {
        match event {
            Event::Selection(offer) => {
                self.generation += 1;
                if let Some(old) = std::mem::replace(&mut self.selection, offer)
                    && self.selection.as_ref() != Some(&old)
                {
                    self.client.events.discard(&old);
                }
            }
            Event::PrimarySelection(Some(offer)) => self.client.events.discard(&offer),
            Event::PrimarySelection(None) => {}
            Event::Finished => self.device_finished = true,
            Event::Send { role, mime, fd } => {
                let source = match role {
                    Role::Text => &self.text,
                    Role::Restored => &self.restored,
                };
                // A retired source has nothing to serve: dropping the pipe ends the request.
                let Some(source) = source else { return };
                let Some((_, data)) = source.payloads.iter().find(|(known, _)| *known == mime)
                else {
                    return;
                };
                self.sends.push(PendingSend {
                    transfer: Transfer::new(fd, Rc::clone(data)),
                    role,
                    is_paste: role == Role::Text && mime != MIME_KDE_HINT,
                    deadline: Instant::now() + SEND_TIMEOUT,
                    writable: false,
                });
            }
            Event::Cancelled(role) => self.handle_cancelled(role),
        }
    }

    /// Another client, or our own restore, took the selection from this source.
    fn handle_cancelled(&mut self, role: Role) {
        if !self.retire(role) {
            return;
        }
        if role == Role::Text {
            match self.phase {
                // Our own swap.
                Phase::Restoring => return,
                // A lost race, reported after the roundtrip.
                Phase::Setting => {
                    self.set_cancelled = true;
                    return;
                }
                _ => {}
            }
        }
        // Never restore over the new copy.
        say("CANCELLED");
        self.done = true;
    }

    /// Destroy a source and its pending sends; false when that already happened.
    fn retire(&mut self, role: Role) -> bool {
        let source = match role {
            Role::Text => self.text.take(),
            Role::Restored => self.restored.take(),
        };
        let Some(source) = source else { return false };
        self.sends.retain(|send| send.role != role);
        source.proxy.destroy();
        true
    }

    fn service_sends(&mut self) {
        let now = Instant::now();
        let mut pasted = false;
        self.sends.retain_mut(|send| {
            if !std::mem::take(&mut send.writable) {
                return now < send.deadline;
            }
            match send.transfer.step() {
                Progress::More => true,
                Progress::Complete => {
                    pasted |= send.is_paste;
                    false
                }
                Progress::Broken => false,
            }
        });
        if pasted && self.phase == Phase::Armed && !self.transferred {
            self.transferred = true;
            say("TRANSFERRED");
        }
    }

    // -- Snapshot --

    /// Every MIME type of the current selection, or nothing changed and an abort.
    fn snapshot(&mut self) -> Result<Payloads, Stop> {
        let deadline = Instant::now() + SNAPSHOT_TIMEOUT;
        let Some(offer) = self.selection.clone() else { return Ok(Vec::new()) };
        let mimes = self.client.events.mimes(&offer).to_vec();
        if mimes.len() > MAX_MIMES {
            return Err(Stop::Abort("too many mimes".to_owned()));
        }
        let payloads = self.receive_all(&offer, mimes, deadline);
        self.client.events.discard(&offer);
        if self.selection.as_ref() == Some(&offer) {
            self.selection = None;
        }
        payloads
    }

    fn receive_all(
        &mut self,
        offer: &Offer,
        mimes: Vec<String>,
        deadline: Instant,
    ) -> Result<Payloads, Stop> {
        let generation = self.generation;
        let mut payloads = Vec::with_capacity(mimes.len());
        let mut total = 0;
        for mime in mimes {
            let data = self.receive(offer, &mime, generation, deadline)?;
            total += data.0.len();
            if total > MAX_TOTAL_BYTES {
                return Err(Stop::Abort("total size cap exceeded".to_owned()));
            }
            payloads.push((mime, Rc::new(data)));
        }
        Ok(payloads)
    }

    fn receive(
        &mut self,
        offer: &Offer,
        mime: &str,
        generation: u64,
        deadline: Instant,
    ) -> Result<Wiped, Stop> {
        let abort = |why: String| Err(Stop::Abort(why));
        let (reader, writer) = match pipe_with(PipeFlags::CLOEXEC) {
            Ok(pipe) => pipe,
            Err(error) => return abort(format!("pipe: {error}")),
        };
        offer.receive(mime, writer.as_fd());
        drop(writer);
        let mut data = Wiped(Vec::new());
        let mut chunk = vec![0u8; CHUNK_BYTES];
        loop {
            if data.0.len() > MAX_MIME_BYTES {
                return abort("mime exceeds size cap".to_owned());
            }
            let ready = self.pump(Some(deadline), Watch::Pipe(reader.as_fd()))?;
            if self.generation != generation {
                return abort("selection changed".to_owned());
            }
            if !ready {
                if Instant::now() >= deadline {
                    return abort("read timed out".to_owned());
                }
                continue;
            }
            match rustix::io::read(&reader, &mut chunk[..]) {
                Ok(0) => return Ok(data),
                Ok(count) => data.0.extend_from_slice(&chunk[..count]),
                Err(Errno::INTR) => {}
                Err(error) => return abort(format!("read error: {error}")),
            }
        }
    }

    // -- Commands --

    fn run_commands(&mut self) -> Result<(), Stop> {
        while !self.done && !self.protocol_failed {
            match self.framing.next() {
                Ok(None) => break,
                Ok(Some(Request::Copy(payload))) => self.copy(payload)?,
                Ok(Some(Request::Arm)) => self.arm(),
                Ok(Some(Request::Restore)) => self.restore()?,
                Ok(Some(Request::Quit)) => self.quit()?,
                Err(why) => self.protocol_error(why),
            }
        }
        Ok(())
    }

    /// A failure before READY ends the helper.
    fn fail_before_ready(&mut self, why: &str) {
        if !self.protocol_failed {
            self.fail(why);
        }
        self.exit_code = 2;
        self.done = true;
    }

    fn select(&self, role: Role, payloads: Payloads) -> OwnedSource {
        let control = self.control.as_ref().expect("connected before any command runs");
        let mimes = payloads.iter().map(|(mime, _)| mime.as_str());
        let proxy = control.select(&self.client.queue.handle(), role, mimes);
        OwnedSource { proxy, payloads }
    }

    fn copy(&mut self, payload: Wiped) -> Result<(), Stop> {
        if self.phase != Phase::Idle || self.copied {
            self.fail("busy");
            return Ok(());
        }
        self.copied = true;
        match self.snapshot() {
            Ok(prior) => self.prior = prior,
            Err(Stop::Abort(why)) => {
                if !self.protocol_failed {
                    self.fail(&format!("snapshot {why}"));
                }
                self.fail_before_ready("snapshot failed");
                return Ok(());
            }
            Err(stop) => return Err(stop),
        }
        if !self.stdin_open {
            // The parent gave up before READY.
            self.fail_before_ready("stdin closed before set_selection");
            return Ok(());
        }

        let payload = Rc::new(payload);
        let payloads = vec![
            (MIME_TEXT_UTF8.to_owned(), Rc::clone(&payload)),
            (MIME_TEXT.to_owned(), payload),
            (MIME_KDE_HINT.to_owned(), Rc::new(Wiped(b"secret".to_vec()))),
        ];
        self.phase = Phase::Setting;
        self.text = Some(self.select(Role::Text, payloads));
        let confirmed = match self.roundtrip(SET_ROUNDTRIP) {
            Ok(confirmed) => confirmed,
            Err(Stop::Abort(why)) => {
                self.retire(Role::Text);
                self.phase = Phase::Idle;
                self.fail_before_ready(&format!("copy {why}"));
                return Ok(());
            }
            Err(stop) => return Err(stop),
        };
        if self.set_cancelled {
            // Replaced before READY: never restore over the new copy.
            self.phase = Phase::Idle;
            self.fail_before_ready("selection replaced during set");
            return Ok(());
        }
        if !confirmed {
            // The request may have landed, so restore now. Without READY the parent does not
            // paste and cannot report success.
            let restored = self.install_prior()?;
            if self.done {
                return Ok(());
            }
            if restored && self.restored.is_some() {
                // The prior clipboard is ours to serve now, so report the failure and stay.
                self.fail("set_selection roundtrip timed out; prior clipboard restored");
                self.exit_code = 2;
            } else {
                self.fail_before_ready("set_selection roundtrip timed out");
            }
            return Ok(());
        }
        self.phase = Phase::Unarmed;
        self.phase_deadline = Some(Instant::now() + UNARMED_TIMEOUT);
        say("READY");
        Ok(())
    }

    fn arm(&mut self) {
        match self.phase {
            Phase::Unarmed => {
                self.phase = Phase::Armed;
                self.phase_deadline = Some(Instant::now() + ARMED_TIMEOUT);
                say("ARMED");
            }
            Phase::Armed => say("ARMED"),
            _ => self.fail("cannot arm now"),
        }
    }

    fn restore(&mut self) -> Result<(), Stop> {
        match self.phase {
            Phase::RestoreOwned => say("RESTORED"),
            Phase::Unarmed | Phase::Armed => {
                let restored = self.install_prior()?;
                if self.done {
                    return Ok(()); // Replaced meanwhile; CANCELLED is printed.
                }
                if restored {
                    say("RESTORED");
                    // An empty prior selection leaves nothing to serve.
                    self.done = self.restored.is_none();
                } else {
                    self.fail("restore failed");
                    self.exit_code = 2;
                    self.done = true;
                }
            }
            _ => self.fail("nothing to restore"),
        }
        Ok(())
    }

    fn quit(&mut self) -> Result<(), Stop> {
        if self.phase == Phase::RestoreOwned {
            // Persisting the restored selection matters more than exiting.
            self.stdin_open = false;
            return Ok(());
        }
        if matches!(self.phase, Phase::Unarmed | Phase::Armed) && self.install_prior()? {
            say("RESTORED");
            if self.restored.is_some() {
                self.stdin_open = false;
                return Ok(());
            }
        }
        self.done = true;
        // A framing error found meanwhile stays a failure.
        if !self.protocol_failed {
            self.exit_code = 0;
        }
        Ok(())
    }

    /// Swap the text for the prior selection. True once the compositor confirmed it. The text is
    /// released on every path.
    fn install_prior(&mut self) -> Result<bool, Stop> {
        self.phase = Phase::Restoring;
        // The text's source stays until the swap is confirmed, so that the selection is replaced
        // once and never empty in between.
        self.sends.retain(|send| send.role != Role::Text);
        let prior = std::mem::take(&mut self.prior);
        if prior.is_empty() {
            self.control.as_ref().expect("connected before any command runs").clear_selection();
        } else {
            self.restored = Some(self.select(Role::Restored, prior));
        }
        let outcome = self.roundtrip(RESTORE_ROUNDTRIP);
        self.retire(Role::Text);
        if matches!(outcome, Ok(true)) {
            self.phase = Phase::RestoreOwned;
            self.phase_deadline = None;
        } else {
            self.retire(Role::Restored);
            self.phase = Phase::Idle;
        }
        match outcome {
            Err(Stop::Abort(_)) => Ok(false),
            outcome => outcome,
        }
    }

    /// The parent vanished, a deadline passed or a signal came while the text is owned.
    fn abort_owned(&mut self, persist: bool) -> Result<(), Stop> {
        diagnose("abort while selection owned; best-effort restore");
        if self.install_prior()? {
            say("RESTORED");
            if persist && self.restored.is_some() {
                return Ok(()); // Keep serving the restored data without the parent.
            }
        } else {
            diagnose("best-effort restore failed");
            self.exit_code = 2;
        }
        self.done = true;
        Ok(())
    }
}

// -- Virtual keyboard --------------------------------------------------------------------------

/// Evdev codes of the printable section of a PC keyboard. Some apps fall back to a key's physical
/// meaning, so text never goes on Escape, Backspace, Tab, Enter or a modifier.
const TEXT_KEYCODES: [u32; 48] = [
    2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 30, 31,
    32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 57,
];
/// Texts from this size on go to the clipboard, as they did when one had to fit an argument of
/// wtype. Typing them key by key could not finish in time either.
const MAX_TYPED_BYTES: usize = 128 * 1024;
const KEY_DELAY: Duration = Duration::from_millis(2);
const KEYMAP_FORMAT_XKB_V1: u32 = 1;
const KEY_RELEASED: u32 = 0;
const KEY_PRESSED: u32 = 1;

/// Type `text` through `zwp_virtual_keyboard_manager_v1`, like wtype.
///
/// False when that is not possible, e.g. on KWin, which lacks the protocol. An error means that
/// time ran out, possibly in the middle of the text, so typing it another way would duplicate it.
pub fn virtual_keyboard_type(env: &SessionEnv, text: &str) -> Result<bool> {
    if text.len() >= MAX_TYPED_BYTES {
        return Ok(false);
    }
    let deadline = Instant::now() + OPERATION_TIMEOUT;
    let Ok(conn) = connect(env) else { return Ok(false) };
    let mut client = Client::new(conn);
    let finished = match client.roundtrip(Some(deadline)) {
        Ok(true) => {
            let (Some(manager), Some(seat)) =
                (client.bind::<ZwpVirtualKeyboardManagerV1>(), client.bind::<WlSeat>())
            else {
                return Ok(false);
            };
            let keyboard = manager.create_virtual_keyboard(&seat, &client.queue.handle(), ());
            type_text(&mut client, &keyboard, text, deadline)?
        }
        Ok(false) => Some(false),
        Err(_) => None,
    };
    match finished {
        Some(true) => Ok(true),
        Some(false) => {
            Err(Error::Runtime(format!("Typing through the virtual keyboard {}", timed_out())))
        }
        None => Ok(false),
    }
}

/// `Some(false)` when `deadline` passed, `None` when the compositor refused.
fn type_text(
    client: &mut Client,
    keyboard: &ZwpVirtualKeyboardV1,
    text: &str,
    deadline: Instant,
) -> Result<Option<bool>> {
    let mut symbols: Vec<char> = Vec::new();
    let mut keymap_page = None;
    for symbol in text.chars() {
        if !symbols.contains(&symbol) {
            symbols.push(symbol);
        }
    }
    for symbol in text.chars() {
        let Some(index) = symbols.iter().position(|known| *known == symbol) else { continue };
        let page = index / TEXT_KEYCODES.len();
        // The map only changes between complete key presses, never while a key is held.
        if keymap_page != Some(page) {
            keymap_page = Some(page);
            let first = page * TEXT_KEYCODES.len();
            let last = symbols.len().min(first + TEXT_KEYCODES.len());
            let keymap = keymap(&symbols[first..last]);
            let memfd =
                memfd_create("agent-kwin-keymap", MemfdFlags::CLOEXEC).map_err(io::Error::from)?;
            let mut file = File::from(memfd);
            file.write_all(keymap.as_bytes())?;
            // A page has at most 48 short lines.
            keyboard.keymap(KEYMAP_FORMAT_XKB_V1, file.as_fd(), keymap.len() as u32);
            match client.roundtrip(Some(deadline)) {
                Ok(true) => {}
                Ok(false) => return Ok(Some(false)),
                Err(_) => return Ok(None),
            }
        }
        let keycode = TEXT_KEYCODES[index % TEXT_KEYCODES.len()];
        for state in [KEY_PRESSED, KEY_RELEASED] {
            keyboard.key(0, keycode, state);
            match client.roundtrip(Some(deadline)) {
                Ok(true) => thread::sleep(KEY_DELAY),
                Ok(false) => return Ok(Some(false)),
                Err(_) => return Ok(None),
            }
        }
    }
    Ok(Some(true))
}

/// An XKB keymap with one symbol per text key, NUL-terminated as the protocol wants it.
fn keymap(symbols: &[char]) -> String {
    // X keycodes are evdev codes plus 8.
    let keys = || TEXT_KEYCODES.iter().map(|code| code + 8).zip(symbols);
    let codes: String = keys().map(|(code, _)| format!("<K{code}> = {code};\n")).collect();
    let map: String = keys()
        .map(|(code, symbol)| format!("key <K{code}> {{[ {} ]}};\n", keysym_name(*symbol)))
        .collect();
    format!(
        "xkb_keymap {{\n\
         xkb_keycodes \"(unnamed)\" {{\nminimum = 8;\nmaximum = 255;\n{codes}}};\n\
         xkb_types \"(unnamed)\" {{ include \"complete\" }};\n\
         xkb_compatibility \"(unnamed)\" {{ include \"complete\" }};\n\
         xkb_symbols \"(unnamed)\" {{\n{map}}};\n\
         }};\n\0"
    )
}

fn keysym_name(symbol: char) -> String {
    match symbol {
        '\n' => "Return".to_owned(),
        '\t' => "Tab".to_owned(),
        '\u{1b}' => "Escape".to_owned(),
        // XKB resolves this form to the named keysym where one exists.
        _ if !symbol.is_control() => format!("U{:04X}", u32::from(symbol)),
        _ => "NoSymbol".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commands(framing: &mut Framing) -> Result<Vec<String>, &'static str> {
        let mut seen = Vec::new();
        while let Some(request) = framing.next()? {
            seen.push(match request {
                Request::Copy(payload) => format!("COPY {}", String::from_utf8_lossy(&payload.0)),
                Request::Arm => "ARM".to_owned(),
                Request::Restore => "RESTORE".to_owned(),
                Request::Quit => "QUIT".to_owned(),
            });
        }
        Ok(seen)
    }

    #[test]
    fn only_a_dead_compositor_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("wayland-test");
        let vars = [
            ("XDG_RUNTIME_DIR", dir.path().as_os_str()),
            ("WAYLAND_DISPLAY", "wayland-test".as_ref()),
        ];
        let env = SessionEnv::new(vars.map(|(name, value)| (name.into(), value.into())).into());
        assert!(compositor_is_gone(&env, Duration::ZERO), "no socket");

        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert!(!compositor_is_gone(&env, Duration::from_millis(50)), "busy");

        let dying = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(listener);
        });
        assert!(compositor_is_gone(&env, Duration::from_secs(60)), "accepts, then dies");
        dying.join().unwrap();
        assert!(compositor_is_gone(&env, Duration::ZERO), "refuses");
    }

    #[test]
    fn frames_survive_any_chunking() {
        let input = b"\n arm \nCOPY 12\nARM\nQUIT\n\0\xff\nRESTORE\ncopy 0\nQUIT\n";
        let expected = ["ARM", "COPY ARM\nQUIT\n\0\u{fffd}\n", "RESTORE", "COPY ", "QUIT"];
        for size in [1, 2, 7, input.len()] {
            let mut framing = Framing::default();
            let mut seen = Vec::new();
            for chunk in input.chunks(size) {
                framing.push(chunk).unwrap();
                seen.extend(commands(&mut framing).unwrap());
            }
            assert_eq!(seen, expected, "chunks of {size}");
            assert!(framing.buffer.is_empty());
        }
    }

    #[test]
    fn bad_headers_are_rejected_on_arrival() {
        let oversized = format!("COPY {}\n", MAX_COPY_BYTES + 1);
        let long = "A".repeat(MAX_HEADER_BYTES + 1);
        for (input, why) in [
            (oversized.as_str(), "copy length out of bounds"),
            ("COPY 99999999999999999999999999\n", "copy length out of bounds"),
            ("COPY 12x\nRESTORE\nARM\n", "bad copy length"),
            ("COPY -3\nabc", "bad copy length"),
            ("COPY\nabc", "bad copy length"),
            ("COPY 1 2\nabc", "bad copy length"),
            ("hunter2-45\nARM\n", "unknown command"),
            ("ARM\nBOGUS\n", "unknown command"),
            (long.as_str(), "command line too long"),
        ] {
            assert_eq!(Framing::default().push(input.as_bytes()), Err(why), "{input:?}");
        }
    }

    #[test]
    fn a_bad_line_after_a_payload_waits_for_the_copy() {
        let mut framing = Framing::default();
        framing.push(b"COPY 3\nabcBOGUS\n").unwrap();
        assert!(matches!(framing.next(), Ok(Some(Request::Copy(payload))) if payload.0 == b"abc"));
        assert_eq!(framing.next().err(), Some("unknown command"));
    }

    #[test]
    fn input_is_bounded_and_the_largest_copy_fits() {
        let mut framing = Framing::default();
        framing.push(format!("COPY {MAX_COPY_BYTES}\n").as_bytes()).unwrap();
        framing.push(&vec![b'x'; MAX_COPY_BYTES]).unwrap();
        assert!(
            matches!(framing.next(), Ok(Some(Request::Copy(p))) if p.0.len() == MAX_COPY_BYTES)
        );

        framing.push(b"COPY 1048576\n").unwrap();
        assert_eq!(framing.push(&vec![b'x'; MAX_INBUF_BYTES]), Err("stdin input exceeds bound"));
    }

    #[test]
    fn mime_preference_is_that_of_wl_paste() {
        for (offered, expected) in [
            (&["image/png", "STRING", MIME_TEXT, MIME_TEXT_UTF8][..], Some(MIME_TEXT_UTF8)),
            (&["text/html", MIME_TEXT], Some(MIME_TEXT)),
            (&["image/png", "application/json", "text/html"], Some("application/json")),
            (&["image/png", "image/svg+xml"], Some("image/svg+xml")),
            (&["image/png", "image/bmp"], Some("image/png")),
            (&[], None),
        ] {
            let offered: Vec<String> = offered.iter().map(ToString::to_string).collect();
            assert_eq!(preferred_mime(&offered), expected, "{offered:?}");
        }
    }

    #[test]
    fn keymap_gives_each_symbol_its_own_text_key() {
        let keymap = keymap(&['é', '\n', '😀']);
        for line in ["key <K10> {[ U00E9 ]};", "key <K11> {[ Return ]};", "key <K12> {[ U1F600 ]};"]
        {
            assert!(keymap.contains(line), "{line} not in {keymap}");
        }
        assert!(keymap.ends_with("};\n\0"));
    }
}
