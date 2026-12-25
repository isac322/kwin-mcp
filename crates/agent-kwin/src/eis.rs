//! EIS client: input events sent straight to KWin over the ei protocol.
//!
//! KWin's private `org.kde.KWin.EIS.RemoteDesktop` D-Bus interface hands out the socket. This
//! bypasses the XDG RemoteDesktop portal, which requires user authorization.

use std::collections::BTreeMap;
use std::fs::File;
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use reis::handshake::EiHandshaker;
use reis::{Interface, Object, PendingRequestResult, ei};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::time::{ClockId, clock_gettime};

use crate::bus::{Bus, BusError};
use crate::error::{Error, Result};
use crate::layout::{Keymap, Layout};

const EIS_SERVICE: &str = "org.kde.KWin";
const EIS_PATH: &str = "/org/kde/KWin/EIS/RemoteDesktop";
const EIS_INTERFACE: &str = "org.kde.KWin.EIS.RemoteDesktop";
const DBUS_TIMEOUT: Duration = Duration::from_secs(25);

const LAYOUTS_PATH: &str = "/Layouts";
const LAYOUTS_INTERFACE: &str = "org.kde.KeyboardLayouts";
/// KWin answers from memory (measured: under 1 ms), and every typed character asks.
const LAYOUTS_TIMEOUT: Duration = Duration::from_secs(2);

/// `connectToEIS` capabilities: pointer, absolute pointer, keyboard, touch, scroll, button.
const CONNECT_CAPABILITIES: i32 = 0b11_1111;
/// The same capabilities as the seat advertises them.
const SEAT_INTERFACES: [&str; 6] = [
    ei::Pointer::NAME,
    ei::PointerAbsolute::NAME,
    ei::Keyboard::NAME,
    ei::Touchscreen::NAME,
    ei::Scroll::NAME,
    ei::Button::NAME,
];

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_POLL: Duration = Duration::from_millis(300);
/// How long `sync` and `close` wait for KWin to answer before giving up.
const SYNC_TIMEOUT: Duration = Duration::from_secs(1);
/// How long a sender waits for KWin to replace a removed or paused device. KWin removes the old
/// device, adds the replacement and resumes it inside one change (keyboard layout reconfigure,
/// output change); the measured gap was at most 3 ms, so 1 s leaves a wide margin on slow hosts
/// while a truly lost device still fails the tool call quickly.
const DEVICE_REPLACEMENT_TIMEOUT: Duration = Duration::from_secs(1);
/// Upper bound on consecutive reads per drain, so a flooding socket cannot spin forever.
const MAX_READ_ROUNDS: usize = 64;
/// First `ei_device` version whose server waits for the client's `ready` request.
const DEVICE_READY_VERSION: u32 = 3;

const CLOSED: &str = "KWin closed the EIS connection; input is unavailable";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Pointer,
    Keyboard,
    Touch,
}

impl Role {
    const ALL: [Self; 3] = [Self::Pointer, Self::Keyboard, Self::Touch];

    fn name(self) -> &'static str {
        match self {
            Self::Pointer => "pointer",
            Self::Keyboard => "keyboard",
            Self::Touch => "touch",
        }
    }
}

/// The events an input backend sends. Every sender emits one event and its frame.
pub trait InputClient: Send {
    /// Handle every event already available, without waiting.
    fn poll(&mut self);
    /// Whether KWin closed the connection, as of the last handled event.
    fn disconnected(&self) -> bool;
    /// The roles whose device was removed or paused since the last call.
    fn take_lost_roles(&mut self) -> Vec<Role>;
    /// Wait, bounded, until KWin has handled every request sent so far. Used before teardown,
    /// so the last releases are not dropped with the socket.
    /// Returns whether KWin has.
    fn sync(&mut self) -> bool;
    fn pointer_move_absolute(&mut self, x: f64, y: f64) -> Result<()>;
    /// Press or release a button. The release reaches the app even if KWin replaced the device
    /// since the press.
    fn pointer_button(&mut self, button: u32, pressed: bool) -> Result<()>;
    /// Scroll by a pixel delta.
    fn pointer_scroll(&mut self, dx: f64, dy: f64) -> Result<()>;
    /// Scroll by 120ths of a wheel detent.
    fn pointer_scroll_discrete(&mut self, dx: i32, dy: i32) -> Result<()>;
    fn pointer_scroll_stop(&mut self) -> Result<()>;
    /// Press or release a key, with the same promise as [`Self::pointer_button`].
    fn keyboard_key(&mut self, keycode: u32, pressed: bool) -> Result<()>;
    /// The modifiers KWin counts as held, as a mask of the keymap, as of the last handled event.
    /// `None` until it reports a change; KWin 6.3 never does.
    fn modifiers(&self) -> Option<u32>;
    /// The keyboard layout KWin reads the next key with.
    fn layout(&mut self) -> Result<Layout>;
    /// Start a new touch and return its ID.
    fn touch_down(&mut self, x: f64, y: f64) -> Result<u32>;
    fn touch_move(&mut self, touch_id: u32, x: f64, y: f64) -> Result<()>;
    fn touch_up(&mut self, touch_id: u32) -> Result<()>;
    /// Close the connection. Idempotent.
    fn close(&mut self);
}

struct Region {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl Region {
    fn contains(&self, x: f64, y: f64) -> bool {
        let (left, top) = (f64::from(self.x), f64::from(self.y));
        x >= left
            && x < left + f64::from(self.width)
            && y >= top
            && y < top + f64::from(self.height)
    }
}

struct Device {
    proxy: ei::Device,
    pointer: Option<ei::PointerAbsolute>,
    button: Option<ei::Button>,
    scroll: Option<ei::Scroll>,
    keyboard: Option<ei::Keyboard>,
    /// The keymap KWin reads this keyboard's keys with, as the file and size it sent.
    keymap_file: Option<(File, u32)>,
    /// The parsed keymap, once a key depended on it.
    keymap: Option<Arc<Keymap>>,
    touchscreen: Option<ei::Touchscreen>,
    regions: Vec<Region>,
    /// KWin drops events of a device that was not resumed and then started.
    emulating: bool,
    /// The buttons and keys down on this device, as evdev codes.
    pressed: Vec<u32>,
    /// Axes (x, y) already stopped: only a new scroll makes another stop meaningful.
    scroll_stopped: (bool, bool),
}

impl Device {
    fn new(proxy: ei::Device) -> Self {
        Self {
            proxy,
            pointer: None,
            button: None,
            scroll: None,
            keyboard: None,
            keymap_file: None,
            keymap: None,
            touchscreen: None,
            regions: Vec::new(),
            emulating: false,
            pressed: Vec::new(),
            scroll_stopped: (false, false),
        }
    }

    fn add_interface(&mut self, object: Object) {
        match object.interface() {
            ei::PointerAbsolute::NAME => self.pointer = object.downcast(),
            ei::Button::NAME => self.button = object.downcast(),
            ei::Scroll::NAME => self.scroll = object.downcast(),
            ei::Keyboard::NAME => self.keyboard = object.downcast(),
            ei::Touchscreen::NAME => self.touchscreen = object.downcast(),
            _ => {}
        }
    }

    /// Whether the device can reach the point; the protocol forbids sending any other.
    fn reaches(&self, x: f64, y: f64) -> bool {
        self.regions.is_empty() || self.regions.iter().any(|region| region.contains(x, y))
    }

    fn keymap(&mut self) -> Result<Arc<Keymap>> {
        if let Some(keymap) = &self.keymap {
            return Ok(Arc::clone(keymap));
        }
        let Some((file, size)) = &self.keymap_file else {
            return Err(Error::runtime(
                "Cannot read the desktop's keyboard layout: KWin sent no keymap",
            ));
        };
        let mut text = vec![0; *size as usize];
        file.read_exact_at(&mut text, 0)?;
        let keymap = Arc::new(Keymap::parse(&text)?);
        self.keymap = Some(Arc::clone(&keymap));
        Ok(keymap)
    }

    fn resume_scroll(&mut self, x: bool, y: bool) {
        self.scroll_stopped.0 &= !x;
        self.scroll_stopped.1 &= !y;
    }
}

struct Touch {
    device: ei::Device,
    /// False when the contact never went down or was lifted for leaving the device's regions.
    down: bool,
}

/// The touch ID on the wire; libei counts from 1.
fn wire_touch_id(touch_id: u32) -> u32 {
    touch_id + 1
}

pub struct EisClient {
    context: Option<ei::Context>,
    handshaker: EiHandshaker<'static>,
    /// Set once the handshake is done.
    connection: Option<ei::Connection>,
    /// The bus that handed out the socket, and the cookie that disconnects it. KWin also ends
    /// the connection when this bus client goes away.
    remote: Option<(Bus, i32)>,
    /// Last serial KWin sent; requests echo it.
    serial: u32,
    /// Capabilities of the seat being announced that this client binds.
    seat_capabilities: u64,
    devices: Vec<Device>,
    /// The device filling each [`Role`]; one device may fill several.
    slots: [Option<ei::Device>; 3],
    /// When the role's device was removed or paused, until a resume.
    lost_at: [Option<Instant>; 3],
    lost_roles: Vec<Role>,
    /// The buttons and keys that were down on a device when KWin removed or paused it.
    orphaned: Vec<u32>,
    next_touch_id: u32,
    active_touches: BTreeMap<u32, Touch>,
    /// Touches whose device KWin removed while they were down.
    abandoned_touches: Vec<u32>,
    pending_sync: Option<ei::Callback>,
    disconnected: bool,
    /// The depressed modifiers KWin last reported.
    modifiers: Option<u32>,
    /// Whether the session's keyboard layout is pinned to US, so that no keymap is needed.
    us_layout: bool,
}

fn connect_to_eis(bus: &Bus) -> Result<(zbus::OwnedFd, i32), BusError> {
    let reply = bus.call(
        EIS_SERVICE,
        EIS_PATH,
        EIS_INTERFACE,
        "connectToEIS",
        &(CONNECT_CAPABILITIES,),
        DBUS_TIMEOUT,
    )?;
    let body = reply.body();
    let connection: (zbus::OwnedFd, i32) = body.deserialize()?;
    Ok(connection)
}

fn now_us() -> u64 {
    let now = clock_gettime(ClockId::Monotonic);
    now.tv_sec as u64 * 1_000_000 + now.tv_nsec as u64 / 1_000
}

impl EisClient {
    /// Connect to KWin's EIS and negotiate devices. `us_layout` says that the session's keyboard
    /// layout is pinned to US.
    pub fn new(dbus_address: &str, us_layout: bool) -> Result<Self> {
        let bus = Bus::connect(dbus_address, DBUS_TIMEOUT)
            .map_err(|error| Error::runtime(error.to_string()))?;
        // KWin only exposes the interface when it supports remote input; callers treat this
        // failure as "no input backend".
        let (fd, cookie) = connect_to_eis(&bus)
            .map_err(|error| Error::runtime(format!("KWin EIS interface unavailable: {error}")))?;
        let mut client = Self::over(UnixStream::from(OwnedFd::from(fd)), Some((bus, cookie)))?;
        client.us_layout = us_layout;
        Ok(client)
    }

    /// Negotiate over `socket`. Any failure drops the client, which disconnects `remote`.
    fn over(socket: UnixStream, remote: Option<(Bus, i32)>) -> Result<Self> {
        let mut client = Self {
            context: None,
            handshaker: EiHandshaker::new("agent-kwin", ei::handshake::ContextType::Sender),
            connection: None,
            remote,
            serial: 0,
            seat_capabilities: 0,
            devices: Vec::new(),
            slots: [None, None, None],
            lost_at: [None; 3],
            lost_roles: Vec::new(),
            orphaned: Vec::new(),
            next_touch_id: 0,
            active_touches: BTreeMap::new(),
            abandoned_touches: Vec::new(),
            pending_sync: None,
            disconnected: false,
            modifiers: None,
            us_layout: false,
        };
        let context = ei::Context::new(socket)
            .map_err(|error| Error::runtime(format!("EIS socket setup failed: {error}")))?;
        client.context = Some(context);
        client.negotiate()?;
        Ok(client)
    }

    /// Process handshake events until pointer and keyboard are usable.
    ///
    /// A device may only emulate once KWin has resumed it, so emulation starts when that event
    /// arrives, also for a device that is slower than this wait.
    fn negotiate(&mut self) -> Result<()> {
        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
        while Instant::now() < deadline {
            self.drain(HANDSHAKE_POLL);
            if self.disconnected {
                return Err(Error::runtime("EIS server disconnected during handshake"));
            }
            if self.is_emulating(Role::Pointer) && self.is_emulating(Role::Keyboard) {
                break;
            }
        }
        for role in [Role::Pointer, Role::Keyboard] {
            if self.slots[role as usize].is_none() {
                return Err(no_device(role));
            }
        }
        // Replacements during the handshake cannot have dropped held input.
        self.lost_roles.clear();
        Ok(())
    }

    fn position(&self, proxy: &ei::Device) -> Option<usize> {
        self.devices.iter().position(|device| device.proxy == *proxy)
    }

    fn slot_position(&self, role: Role) -> Option<usize> {
        self.slots[role as usize].as_ref().and_then(|proxy| self.position(proxy))
    }

    fn is_emulating(&self, role: Role) -> bool {
        self.slot_position(role).is_some_and(|index| self.devices[index].emulating)
    }

    /// Handle available events, waiting up to `timeout` for the first.
    ///
    /// KWin's replacement of a device may span several reads (the removal and the replacement
    /// arrive separately), so this reads again while the socket stays readable.
    fn drain(&mut self, timeout: Duration) {
        let mut wait = timeout;
        for _ in 0..MAX_READ_ROUNDS {
            if self.disconnected || !self.readable(wait) {
                return;
            }
            self.read_events();
            wait = Duration::ZERO;
        }
    }

    fn readable(&self, timeout: Duration) -> bool {
        let Some(context) = &self.context else { return false };
        // Every timeout here is at most a few seconds.
        let timeout =
            Timespec { tv_sec: timeout.as_secs() as i64, tv_nsec: timeout.subsec_nanos().into() };
        poll(&mut [PollFd::new(context, PollFlags::IN)], Some(&timeout))
            .is_ok_and(|ready| ready > 0)
    }

    fn read_events(&mut self) {
        let Some(context) = self.context.clone() else { return };
        if context.read().is_err() {
            self.disconnected = true;
        }
        while let Some(message) = context.pending_event() {
            match message {
                PendingRequestResult::Request(event) => self.handle_event(event),
                // An event that crossed this client's destruction of its object.
                PendingRequestResult::InvalidObject(_) => {}
                PendingRequestResult::ParseError(_) => {
                    self.disconnected = true;
                    return;
                }
            }
        }
    }

    fn handle_event(&mut self, event: ei::Event) {
        if self.connection.is_none() {
            match self.handshaker.handle_event(event) {
                Ok(Some(response)) => {
                    self.serial = response.serial;
                    self.connection = Some(response.connection);
                }
                Ok(None) => {}
                Err(_) => self.disconnected = true,
            }
            return;
        }
        match event {
            ei::Event::Connection(_, event) => match event {
                ei::connection::Event::Disconnected { .. } => self.disconnected = true,
                ei::connection::Event::Seat { .. } => self.seat_capabilities = 0,
                ei::connection::Event::Ping { ping } => {
                    ping.done(0);
                    self.flush();
                }
                _ => {}
            },
            ei::Event::Callback(callback, _) if self.pending_sync.as_ref() == Some(&callback) => {
                self.pending_sync = None;
            }
            ei::Event::Seat(seat, event) => match event {
                ei::seat::Event::Capability { mask, interface }
                    if SEAT_INTERFACES.contains(&interface.as_str()) =>
                {
                    self.seat_capabilities |= mask;
                }
                ei::seat::Event::Done => {
                    seat.bind(self.seat_capabilities);
                    self.flush();
                }
                ei::seat::Event::Device { device } => self.devices.push(Device::new(device)),
                _ => {}
            },
            ei::Event::Device(proxy, event) => self.handle_device_event(&proxy, event),
            ei::Event::Keyboard(proxy, event) => match event {
                ei::keyboard::Event::Keymap {
                    keymap_type: ei::keyboard::KeymapType::Xkb,
                    size,
                    keymap,
                } => {
                    let device = self
                        .devices
                        .iter_mut()
                        .find(|device| device.keyboard.as_ref() == Some(&proxy));
                    if let Some(device) = device {
                        device.keymap_file = Some((File::from(keymap), size));
                    }
                }
                ei::keyboard::Event::Modifiers { serial, depressed, .. } => {
                    self.serial = serial;
                    self.modifiers = Some(depressed);
                }
                _ => {}
            },
            _ => {}
        }
    }

    /// Track devices the same way during the handshake and later, when KWin replaces one (a new
    /// keyboard on each layout reconfigure, a new pointer/touch device on each output change).
    fn handle_device_event(&mut self, proxy: &ei::Device, event: ei::device::Event) {
        let Some(index) = self.position(proxy) else { return };
        match event {
            ei::device::Event::Interface { object } => self.devices[index].add_interface(object),
            ei::device::Event::Region { offset_x, offset_y, width, hight, .. } => {
                let region = Region { x: offset_x, y: offset_y, width, height: hight };
                self.devices[index].regions.push(region);
            }
            ei::device::Event::Done => {
                self.fill_slots(index);
                if proxy.version() >= DEVICE_READY_VERSION {
                    proxy.ready();
                    self.flush();
                }
            }
            ei::device::Event::Resumed { serial } => {
                self.serial = serial;
                self.resume(index);
            }
            ei::device::Event::Paused { serial } => {
                self.serial = serial;
                // The slot stays filled until KWin resumes or removes the device.
                self.lose(index);
            }
            ei::device::Event::Destroyed { serial } => {
                self.serial = serial;
                self.lose(index);
                self.remove(index);
            }
            _ => {}
        }
    }

    fn fill_slots(&mut self, index: usize) {
        let device = &self.devices[index];
        for (role, capable) in [
            (Role::Pointer, device.pointer.is_some()),
            (Role::Keyboard, device.keyboard.is_some()),
            (Role::Touch, device.touchscreen.is_some()),
        ] {
            let slot = &mut self.slots[role as usize];
            if capable && slot.is_none() {
                *slot = Some(device.proxy.clone());
            }
        }
    }

    /// The roles a device fills; none for one this client never took, e.g. the relative pointer.
    fn roles(&self, index: usize) -> impl Iterator<Item = Role> + use<> {
        let proxy = &self.devices[index].proxy;
        let filled = Role::ALL.map(|role| self.slots[role as usize].as_ref() == Some(proxy));
        Role::ALL.into_iter().filter(move |role| filled[*role as usize])
    }

    fn resume(&mut self, index: usize) {
        let mut taken = false;
        for role in self.roles(index) {
            taken = true;
            self.lost_at[role as usize] = None;
        }
        let device = &mut self.devices[index];
        if taken && !device.emulating {
            device.proxy.start_emulating(self.serial, 0);
            device.emulating = true;
            self.flush();
        }
    }

    fn lose(&mut self, index: usize) {
        let now = Instant::now();
        for role in self.roles(index) {
            self.lost_at[role as usize].get_or_insert(now);
            if !self.lost_roles.contains(&role) {
                self.lost_roles.push(role);
            }
        }
        let device = &mut self.devices[index];
        device.emulating = false;
        self.orphaned.append(&mut device.pressed);
    }

    fn remove(&mut self, index: usize) {
        let proxy = self.devices.remove(index).proxy;
        for slot in &mut self.slots {
            if slot.as_ref() == Some(&proxy) {
                *slot = None;
            }
        }
        let abandoned = &mut self.abandoned_touches;
        self.active_touches.retain(|&touch_id, touch| {
            let kept = touch.device != proxy;
            if !kept {
                abandoned.push(touch_id);
            }
            kept
        });
    }

    /// The index of the usable device for `role`, waiting briefly for a replacement.
    fn live_device(&mut self, role: Role) -> Result<usize> {
        self.drain(Duration::ZERO);
        loop {
            if self.disconnected {
                return Err(Error::runtime(CLOSED));
            }
            // Without a dedicated touch device, touches go through the pointer.
            let touch = Role::Touch as usize;
            let no_touch = self.slots[touch].is_none() && self.lost_at[touch].is_none();
            let slot = if role == Role::Touch && no_touch { Role::Pointer } else { role };
            let Some(lost_at) = self.lost_at[slot as usize] else {
                return self.slot_position(slot).ok_or_else(|| no_device(slot));
            };
            let remaining =
                (lost_at + DEVICE_REPLACEMENT_TIMEOUT).saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(Error::runtime(format!(
                    "KWin removed the EIS {} device and no usable replacement arrived within {} s",
                    slot.name(),
                    DEVICE_REPLACEMENT_TIMEOUT.as_secs(),
                )));
            }
            self.drain(remaining);
        }
    }

    /// The index of the active layout in the keymap.
    ///
    /// The EIS modifiers event names it too, but KWin 6.3 does not send that event and no version
    /// sends it on connect.
    fn active_group(&self, group_count: usize) -> Result<usize> {
        let unknown = |reason: String| {
            Error::runtime(format!(
                "Cannot tell which of the desktop's {group_count} keyboard layouts is active: {reason}"
            ))
        };
        let Some((bus, _)) = &self.remote else {
            return Err(unknown("KWin's D-Bus connection is closed".to_owned()));
        };
        let reply = bus
            .call(EIS_SERVICE, LAYOUTS_PATH, LAYOUTS_INTERFACE, "getLayout", &(), LAYOUTS_TIMEOUT)
            .map_err(|error| unknown(error.to_string()))?;
        let group: u32 = reply.body().deserialize().map_err(|error| unknown(error.to_string()))?;
        Some(group as usize)
            .filter(|group| *group < group_count)
            .ok_or_else(|| unknown(format!("KWin reported number {group}")))
    }

    /// Run `emit` on the device and frame what it sent; it returns whether it sent anything.
    fn emit(&mut self, index: usize, emit: impl FnOnce(&mut Device) -> bool) {
        let device = &mut self.devices[index];
        if device.emulating && emit(device) {
            device.proxy.frame(self.serial, now_us());
        }
        self.flush();
    }

    fn send(&mut self, role: Role, emit: impl FnOnce(&mut Device) -> bool) -> Result<()> {
        let index = self.live_device(role)?;
        self.emit(index, emit);
        Ok(())
    }

    /// Press or release a button or key with `emit`.
    ///
    /// KWin keeps a control down when it replaces the device, but libeis 1.6 drops a release from
    /// a device that did not press the control. A press first makes the release count. KWin absorbs
    /// that press, since the control is already down, so the app does not see it.
    fn send_state(
        &mut self,
        role: Role,
        code: u32,
        pressed: bool,
        emit: impl Fn(&Device, bool) -> bool,
    ) -> Result<()> {
        let index = self.live_device(role)?;
        let orphaned = self.orphaned.contains(&code);
        self.orphaned.retain(|other| *other != code);
        if orphaned && !pressed {
            self.emit(index, |device| emit(device, true));
        }
        let down = &mut self.devices[index].pressed;
        down.retain(|other| *other != code);
        if pressed {
            down.push(code);
        }
        self.emit(index, |device| emit(device, pressed));
        Ok(())
    }

    fn flush(&mut self) {
        if let Some(context) = &self.context
            && context.flush().is_err()
        {
            self.disconnected = true;
        }
    }

    /// Handle pending events, then return the touch's device index and whether it is down.
    fn live_touch(&mut self, touch_id: u32) -> Result<(usize, bool)> {
        self.drain(Duration::ZERO);
        if self.disconnected {
            return Err(Error::runtime(CLOSED));
        }
        if let Some(touch) = self.active_touches.get(&touch_id)
            && let Some(index) = self.position(&touch.device)
        {
            return Ok((index, touch.down));
        }
        if self.abandoned_touches.contains(&touch_id) {
            return Err(Error::runtime(format!(
                "KWin removed the EIS touch device while touch {touch_id} was down"
            )));
        }
        Err(Error::invalid(format!("No active touch with ID {touch_id}")))
    }

    fn lift(&mut self, index: usize, touch_id: u32, down: bool) {
        self.emit(index, |device| {
            let Some(touchscreen) = device.touchscreen.as_ref().filter(|_| down) else {
                return false;
            };
            touchscreen.up(wire_touch_id(touch_id));
            true
        });
    }
}

fn no_device(role: Role) -> Error {
    Error::runtime(format!("No {} device available from EIS", role.name()))
}

impl InputClient for EisClient {
    fn poll(&mut self) {
        self.drain(Duration::ZERO);
    }

    fn disconnected(&self) -> bool {
        self.disconnected
    }

    fn take_lost_roles(&mut self) -> Vec<Role> {
        std::mem::take(&mut self.lost_roles)
    }

    fn sync(&mut self) -> bool {
        let Some(connection) = &self.connection else { return false };
        self.pending_sync = Some(connection.sync(ei::Callback::VERSION));
        self.flush();
        let deadline = Instant::now() + SYNC_TIMEOUT;
        while self.pending_sync.is_some() && !self.disconnected {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            self.drain(remaining);
        }
        !self.disconnected
    }

    fn pointer_move_absolute(&mut self, x: f64, y: f64) -> Result<()> {
        self.send(Role::Pointer, |device| {
            let reachable = device.reaches(x, y);
            let Some(pointer) = device.pointer.as_ref().filter(|_| reachable) else {
                return false;
            };
            pointer.motion_absolute(x as f32, y as f32);
            true
        })
    }

    fn pointer_button(&mut self, button: u32, pressed: bool) -> Result<()> {
        self.send_state(Role::Pointer, button, pressed, |device, pressed| {
            let Some(proxy) = &device.button else { return false };
            let state = if pressed {
                ei::button::ButtonState::Press
            } else {
                ei::button::ButtonState::Released
            };
            proxy.button(button, state);
            true
        })
    }

    fn pointer_scroll(&mut self, dx: f64, dy: f64) -> Result<()> {
        self.send(Role::Pointer, |device| {
            let Some(scroll) = &device.scroll else { return false };
            scroll.scroll(dx as f32, dy as f32);
            device.resume_scroll(dx != 0.0, dy != 0.0);
            true
        })
    }

    fn pointer_scroll_discrete(&mut self, dx: i32, dy: i32) -> Result<()> {
        self.send(Role::Pointer, |device| {
            let Some(scroll) = &device.scroll else { return false };
            scroll.scroll_discrete(dx, dy);
            device.resume_scroll(dx != 0, dy != 0);
            true
        })
    }

    fn pointer_scroll_stop(&mut self) -> Result<()> {
        self.send(Role::Pointer, |device| {
            let (x, y) = (!device.scroll_stopped.0, !device.scroll_stopped.1);
            let Some(scroll) = device.scroll.as_ref().filter(|_| x || y) else { return false };
            scroll.scroll_stop(x.into(), y.into(), 0);
            device.scroll_stopped = (true, true);
            true
        })
    }

    fn keyboard_key(&mut self, keycode: u32, pressed: bool) -> Result<()> {
        self.send_state(Role::Keyboard, keycode, pressed, |device, pressed| {
            let Some(keyboard) = &device.keyboard else { return false };
            let state = if pressed {
                ei::keyboard::KeyState::Press
            } else {
                ei::keyboard::KeyState::Released
            };
            keyboard.key(keycode, state);
            true
        })
    }

    fn modifiers(&self) -> Option<u32> {
        self.modifiers
    }

    fn layout(&mut self) -> Result<Layout> {
        if self.us_layout {
            return Ok(Layout::Us);
        }
        loop {
            let index = self.live_device(Role::Keyboard)?;
            let device = &mut self.devices[index];
            let proxy = device.proxy.clone();
            let keymap = device.keymap()?;
            let group = match keymap.group_count() {
                1 => 0,
                count => self.active_group(count)?,
            };
            // A reconfigure during the query replaces the device: the group is then an index into
            // the new keymap.
            self.drain(Duration::ZERO);
            if self.slots[Role::Keyboard as usize].as_ref() == Some(&proxy) {
                return Ok(Layout::Desktop { keymap, group });
            }
        }
    }

    fn touch_down(&mut self, x: f64, y: f64) -> Result<u32> {
        let index = self.live_device(Role::Touch)?;
        if self.devices[index].touchscreen.is_none() {
            return Err(Error::runtime("Failed to create touch object"));
        }
        let touch_id = self.next_touch_id;
        self.next_touch_id += 1;
        let mut down = false;
        self.emit(index, |device| {
            let reachable = device.reaches(x, y);
            if let Some(touchscreen) = device.touchscreen.as_ref().filter(|_| reachable) {
                touchscreen.down(wire_touch_id(touch_id), x as f32, y as f32);
                down = true;
            }
            down
        });
        let device = self.devices[index].proxy.clone();
        self.active_touches.insert(touch_id, Touch { device, down });
        Ok(touch_id)
    }

    fn touch_move(&mut self, touch_id: u32, x: f64, y: f64) -> Result<()> {
        let (index, down) = self.live_touch(touch_id)?;
        if !self.devices[index].reaches(x, y) {
            // A contact that leaves the device's regions is lifted, as libei does.
            self.lift(index, touch_id, down);
            if let Some(touch) = self.active_touches.get_mut(&touch_id) {
                touch.down = false;
            }
            return Ok(());
        }
        self.emit(index, |device| {
            let Some(touchscreen) = device.touchscreen.as_ref().filter(|_| down) else {
                return false;
            };
            touchscreen.motion(wire_touch_id(touch_id), x as f32, y as f32);
            true
        });
        Ok(())
    }

    fn touch_up(&mut self, touch_id: u32) -> Result<()> {
        let (index, down) = self.live_touch(touch_id)?;
        self.active_touches.remove(&touch_id);
        self.lift(index, touch_id, down);
        Ok(())
    }

    fn close(&mut self) {
        // Handle events already delivered so no request targets a removed device.
        self.drain(Duration::ZERO);
        let touches = std::mem::take(&mut self.active_touches);
        if !self.disconnected {
            for (touch_id, touch) in touches {
                if let Some(index) = self.position(&touch.device) {
                    self.lift(index, touch_id, touch.down);
                }
            }
            for device in self.devices.iter().filter(|device| device.emulating) {
                device.proxy.stop_emulating(self.serial);
            }
            if let Some(connection) = &self.connection {
                connection.disconnect();
            }
            self.flush();
        }
        self.devices.clear();
        self.slots = [None, None, None];
        self.connection = None;
        // Close the socket before KWin drops the connection, so no message hits a closed one.
        self.context = None;
        if let Some((bus, cookie)) = self.remote.take() {
            // Best effort: KWin also cleans up when the bus client disappears. The exit waits for
            // this call, so a KWin that hangs must not hold it for long.
            let _ = bus.call(
                EIS_SERVICE,
                EIS_PATH,
                EIS_INTERFACE,
                "disconnect",
                &(cookie,),
                SYNC_TIMEOUT,
            );
        }
    }
}

impl Drop for EisClient {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
    use std::thread;

    use reis::eis;
    use reis::handshake::EisHandshaker;

    use super::*;

    enum Command {
        ReplaceKeyboard,
        ReplacePointer,
        Modifiers(u32),
        Disconnect,
    }

    /// A scripted KWin: one seat, an absolute pointer with touch on a 1280x800 output, and a
    /// keyboard. It logs every request a compositor acts on.
    struct FakeKwin {
        commands: Sender<Command>,
        done: Receiver<()>,
        log: Receiver<String>,
    }

    impl FakeKwin {
        fn start() -> (Self, UnixStream) {
            let (client, server) = UnixStream::pair().unwrap();
            let (commands, command_queue) = channel();
            let (acknowledge, done) = channel();
            let (log_sender, log) = channel();
            thread::spawn(move || serve(server, &command_queue, &acknowledge, &log_sender));
            (Self { commands, done, log }, client)
        }

        fn run(&self, command: Command) {
            self.commands.send(command).unwrap();
            self.done.recv_timeout(Duration::from_secs(5)).unwrap();
        }

        fn take_log(&self, client: &mut EisClient) -> Vec<String> {
            client.sync();
            self.log.try_iter().collect()
        }
    }

    fn add_keyboard(seat: &eis::Seat) -> (eis::Device, eis::Keyboard) {
        let keyboard = seat.device(3);
        keyboard.device_type(eis::device::DeviceType::Virtual);
        let keys = keyboard.interface::<eis::Keyboard>(1);
        keyboard.done();
        keyboard.resumed(2);
        (keyboard, keys)
    }

    fn add_pointer(seat: &eis::Seat) -> eis::Device {
        let pointer = seat.device(3);
        pointer.device_type(eis::device::DeviceType::Virtual);
        pointer.region(0, 0, 1280, 800, 1.0);
        pointer.interface::<eis::PointerAbsolute>(1);
        pointer.interface::<eis::Button>(1);
        pointer.interface::<eis::Scroll>(1);
        pointer.interface::<eis::Touchscreen>(1);
        pointer.done();
        pointer.resumed(2);
        pointer
    }

    fn serve(
        socket: UnixStream,
        commands: &Receiver<Command>,
        acknowledge: &Sender<()>,
        log: &Sender<String>,
    ) {
        let context = eis::Context::new(socket).unwrap();
        let mut handshaker = EisHandshaker::new(&context, 1);
        let mut connection: Option<eis::Connection> = None;
        let mut keyboard: Option<(eis::Seat, (eis::Device, eis::Keyboard))> = None;
        let mut pointer: Option<(eis::Seat, eis::Device)> = None;
        loop {
            match commands.try_recv() {
                Ok(Command::ReplaceKeyboard) => {
                    let (seat, (old, _)) = keyboard.take().unwrap();
                    old.destroyed(3);
                    let new = add_keyboard(&seat);
                    keyboard = Some((seat, new));
                    context.flush().unwrap();
                    acknowledge.send(()).unwrap();
                }
                Ok(Command::ReplacePointer) => {
                    let (seat, old) = pointer.take().unwrap();
                    old.destroyed(3);
                    let new = add_pointer(&seat);
                    pointer = Some((seat, new));
                    context.flush().unwrap();
                    acknowledge.send(()).unwrap();
                }
                Ok(Command::Modifiers(depressed)) => {
                    let (_, (_, keys)) = keyboard.as_ref().unwrap();
                    keys.modifiers(4, depressed, 16, 0, 0);
                    context.flush().unwrap();
                    acknowledge.send(()).unwrap();
                }
                Ok(Command::Disconnect) => {
                    connection.as_ref().unwrap().disconnected(
                        3,
                        eis::connection::DisconnectReason::Disconnected,
                        None,
                    );
                    context.flush().unwrap();
                    acknowledge.send(()).unwrap();
                    return;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => return,
            }
            let pause = Timespec { tv_sec: 0, tv_nsec: 2_000_000 };
            let _ = poll(&mut [PollFd::new(&context, PollFlags::IN)], Some(&pause));
            if context.read().is_err() {
                return;
            }
            while let Some(PendingRequestResult::Request(request)) = context.pending_request() {
                if connection.is_none() {
                    if let Some(response) = handshaker.handle_request(request).unwrap() {
                        let seat = response.connection.seat(1);
                        seat.capability(1, "ei_pointer_absolute");
                        seat.capability(2, "ei_button");
                        seat.capability(4, "ei_scroll");
                        seat.capability(8, "ei_touchscreen");
                        seat.capability(16, "ei_keyboard");
                        seat.capability(32, "ei_text");
                        seat.done();
                        connection = Some(response.connection);
                    }
                    continue;
                }
                let line = match request {
                    eis::Request::Connection(_, eis::connection::Request::Sync { callback }) => {
                        callback.done(0);
                        continue;
                    }
                    eis::Request::Seat(seat, eis::seat::Request::Bind { capabilities }) => {
                        pointer = Some((seat.clone(), add_pointer(&seat)));
                        let device = add_keyboard(&seat);
                        keyboard = Some((seat, device));
                        format!("bind {capabilities}")
                    }
                    eis::Request::Device(_, request) => match request {
                        eis::device::Request::Ready => "ready".to_owned(),
                        eis::device::Request::StartEmulating { sequence, .. } => {
                            format!("start {sequence}")
                        }
                        eis::device::Request::StopEmulating { .. } => "stop".to_owned(),
                        eis::device::Request::Frame { .. } => "frame".to_owned(),
                        other => format!("{other:?}"),
                    },
                    eis::Request::PointerAbsolute(_, request) => format!("{request:?}"),
                    eis::Request::Button(_, request) => format!("{request:?}"),
                    eis::Request::Scroll(_, request) => format!("{request:?}"),
                    eis::Request::Keyboard(_, request) => format!("{request:?}"),
                    eis::Request::Touchscreen(_, request) => format!("{request:?}"),
                    other => format!("{other:?}"),
                };
                let _ = log.send(line);
            }
            let _ = context.flush();
        }
    }

    fn connected() -> (FakeKwin, EisClient) {
        let (kwin, socket) = FakeKwin::start();
        let mut client = EisClient::over(socket, None).unwrap();
        // Both devices are acknowledged before they are started; text is never bound.
        let handshake = kwin.take_log(&mut client);
        assert_eq!(handshake, ["bind 31", "ready", "start 0", "ready", "start 0"]);
        (kwin, client)
    }

    #[test]
    fn every_event_is_framed_and_scroll_stops_once_per_axis() {
        let (kwin, mut client) = connected();
        client.pointer_move_absolute(5.0, 6.0).unwrap();
        client.pointer_button(0x110, true).unwrap();
        client.pointer_scroll(0.0, 45.0).unwrap();
        client.pointer_scroll_stop().unwrap();
        client.pointer_scroll_discrete(0, 240).unwrap();
        client.pointer_scroll_stop().unwrap();
        client.pointer_scroll_stop().unwrap();
        client.keyboard_key(30, true).unwrap();
        assert_eq!(
            kwin.take_log(&mut client),
            [
                "MotionAbsolute { x: 5.0, y: 6.0 }",
                "frame",
                "Button { button: 272, state: Press }",
                "frame",
                "Scroll { x: 0.0, y: 45.0 }",
                "frame",
                "ScrollStop { x: 1, y: 1, is_cancel: 0 }",
                "frame",
                "ScrollDiscrete { x: 0, y: 240 }",
                "frame",
                "ScrollStop { x: 0, y: 1, is_cancel: 0 }",
                "frame",
                "Key { key: 30, state: Press }",
                "frame",
            ]
        );
    }

    #[test]
    fn points_outside_the_regions_are_not_sent_and_lift_a_touch() {
        let (kwin, mut client) = connected();
        client.pointer_move_absolute(1280.0, 10.0).unwrap();
        let touch = client.touch_down(1.0, 2.0).unwrap();
        client.touch_move(touch, 3.0, 4.0).unwrap();
        client.touch_move(touch, 3.0, 800.0).unwrap();
        client.touch_up(touch).unwrap();
        assert_eq!(
            kwin.take_log(&mut client),
            [
                "Down { touchid: 1, x: 1.0, y: 2.0 }",
                "frame",
                "Motion { touchid: 1, x: 3.0, y: 4.0 }",
                "frame",
                "Up { touchid: 1 }",
                "frame",
            ]
        );
        assert_eq!(
            client.touch_up(touch),
            Err(Error::invalid(format!("No active touch with ID {touch}")))
        );
    }

    #[test]
    fn a_replaced_device_is_reported_once_and_takes_over() {
        let (kwin, mut client) = connected();
        assert!(client.take_lost_roles().is_empty());
        kwin.run(Command::ReplaceKeyboard);
        client.poll();
        assert_eq!(client.take_lost_roles(), [Role::Keyboard]);
        assert!(client.take_lost_roles().is_empty());
        client.keyboard_key(42, false).unwrap();
        assert_eq!(
            kwin.take_log(&mut client),
            ["ready", "start 0", "Key { key: 42, state: Released }", "frame"]
        );
    }

    #[test]
    fn a_control_pressed_on_a_replaced_device_is_pressed_again_before_its_release() {
        let (kwin, mut client) = connected();
        client.pointer_button(0x110, true).unwrap();
        client.keyboard_key(42, true).unwrap();
        kwin.take_log(&mut client);
        kwin.run(Command::ReplacePointer);
        kwin.run(Command::ReplaceKeyboard);
        client.pointer_button(0x110, false).unwrap();
        client.keyboard_key(42, false).unwrap();
        let press = "Button { button: 272, state: Press }";
        let release = "Button { button: 272, state: Released }";
        let mut log = kwin.take_log(&mut client);
        log.retain(|line| !["ready", "start 0", "frame"].contains(&line.as_str()));
        let key_press = "Key { key: 42, state: Press }";
        let key_release = "Key { key: 42, state: Released }";
        assert_eq!(log, [press, release, key_press, key_release]);

        // The next press and release are on one device again.
        client.pointer_button(0x110, true).unwrap();
        client.pointer_button(0x110, false).unwrap();
        assert_eq!(kwin.take_log(&mut client), [press, "frame", release, "frame"]);
    }

    #[test]
    fn the_modifiers_are_the_last_reported_ones() {
        let (kwin, mut client) = connected();
        assert_eq!(client.modifiers(), None);
        for depressed in [5, 4, 0] {
            kwin.run(Command::Modifiers(depressed));
            client.sync();
            assert_eq!(client.modifiers(), Some(depressed));
        }
    }

    #[test]
    fn polling_an_idle_connection_does_not_wait() {
        let (kwin, mut client) = connected();
        let started = Instant::now();
        for _ in 0..200 {
            client.poll();
        }
        // Even a wait of 5 ms per poll would take a second.
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
        assert!(!client.disconnected());
        assert!(client.take_lost_roles().is_empty());
        assert!(kwin.take_log(&mut client).is_empty());
    }

    #[test]
    fn a_closed_connection_fails_every_sender() {
        let (kwin, mut client) = connected();
        kwin.run(Command::Disconnect);
        client.poll();
        assert!(client.disconnected());
        assert_eq!(client.keyboard_key(42, true), Err(Error::runtime(CLOSED)));
        assert_eq!(client.touch_down(1.0, 1.0), Err(Error::runtime(CLOSED)));
    }

    #[test]
    fn a_server_that_hangs_up_fails_the_handshake() {
        let (socket, server) = UnixStream::pair().unwrap();
        drop(server);
        let error = EisClient::over(socket, None).err();
        assert_eq!(error, Some(Error::runtime("EIS server disconnected during handshake")));
    }
}
