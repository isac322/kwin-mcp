//! The compositor's globals as text, line for line what `wayland-info` (wayland-utils 1.3.0)
//! prints, including its details for the interfaces it knows.
//!
//! wayland-info collects most details in lists it prepends to, so they print newest first.

use std::fmt::{self, Formatter};
use std::fs::{self, File};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use wayland_client::backend::ObjectId;
use wayland_client::protocol::{
    wl_keyboard::{self, WlKeyboard},
    wl_output::{self, WlOutput},
    wl_registry::{self, WlRegistry},
    wl_seat::{self, WlSeat},
    wl_shm::{self, WlShm},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, delegate_noop, event_created_child,
};
use wayland_protocols::wp::color_management::v1::client::{
    wp_color_management_output_v1::WpColorManagementOutputV1,
    wp_color_manager_v1::{self, WpColorManagerV1},
    wp_image_description_info_v1::{self, WpImageDescriptionInfoV1},
    wp_image_description_v1::{self, WpImageDescriptionV1},
};
use wayland_protocols::wp::color_representation::v1::client::wp_color_representation_manager_v1::{
    self, WpColorRepresentationManagerV1,
};
use wayland_protocols::wp::drm_lease::v1::client::{
    wp_drm_lease_connector_v1::{self, WpDrmLeaseConnectorV1},
    wp_drm_lease_device_v1::{self, WpDrmLeaseDeviceV1},
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_dmabuf_feedback_v1::{self, ZwpLinuxDmabufFeedbackV1},
    zwp_linux_dmabuf_v1::{self, ZwpLinuxDmabufV1},
};
use wayland_protocols::wp::presentation_time::client::wp_presentation::{self, WpPresentation};
use wayland_protocols::wp::tablet::zv2::client::{
    zwp_tablet_manager_v2::ZwpTabletManagerV2,
    zwp_tablet_pad_dial_v2::ZwpTabletPadDialV2,
    zwp_tablet_pad_group_v2::{self, ZwpTabletPadGroupV2},
    zwp_tablet_pad_ring_v2::ZwpTabletPadRingV2,
    zwp_tablet_pad_strip_v2::ZwpTabletPadStripV2,
    zwp_tablet_pad_v2::{self, ZwpTabletPadV2},
    zwp_tablet_seat_v2::{self, ZwpTabletSeatV2},
    zwp_tablet_tool_v2::{self, ZwpTabletToolV2},
    zwp_tablet_v2::{self, ZwpTabletV2},
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};

use crate::clipboard::{connect, error_text, roundtrip};
use crate::error::{Error, Result};
use crate::models::{WaylandGlobal, WaylandGlobals};
use crate::session::SessionEnv;

const TIMEOUT: Duration = Duration::from_secs(10);

static GLOBAL_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"interface: '([^']+)',\s*version:\s*(\d+),\s*name:\s*(\d+)").expect("valid regex")
});

/// The lines containing `filter`, and the globals those lines announce.
pub fn list(env: &SessionEnv, filter: &str) -> Result<WaylandGlobals> {
    let infos = query(env).map_err(|why| Error::Runtime(format!("wayland-info failed: {why}")))?;
    let text = infos.to_string();
    let lines: Vec<String> =
        text.lines().filter(|line| line.contains(filter)).map(str::to_owned).collect();
    let globals = lines
        .iter()
        .filter_map(|line| {
            let fields = GLOBAL_LINE.captures(line)?;
            Some(WaylandGlobal {
                interface: fields[1].to_owned(),
                version: fields[2].parse().ok()?,
                name: fields[3].parse().ok()?,
            })
        })
        .collect();
    Ok(WaylandGlobals { filter: filter.to_owned(), lines, globals })
}

fn query(env: &SessionEnv) -> Result<Infos, String> {
    let deadline = Instant::now() + TIMEOUT;
    let conn = connect(env)
        .map_err(|error| format!("failed to create display: {}\n", error_text(&error)))?;
    let mut queue = conn.new_event_queue();
    conn.display().get_registry(&queue.handle(), ());
    let mut infos = Infos { pending: true, ..Infos::default() };
    // Details of details need further roundtrips, e.g. a seat's keyboard and its repeat rate.
    while std::mem::take(&mut infos.pending) {
        if !roundtrip(&conn, &mut queue, &mut infos, Some(deadline))
            .map_err(|error| error.to_string())?
        {
            return Err(format!("timed out after {} seconds", TIMEOUT.as_secs()));
        }
    }
    Ok(infos)
}

// -- Collected details -------------------------------------------------------------------------

struct Global {
    interface: String,
    version: u32,
    name: u32,
}

struct Seat {
    global: u32,
    version: u32,
    proxy: WlSeat,
    name: Option<String>,
    capabilities: u32,
    repeat_rate: i32,
    repeat_delay: i32,
}

struct Mode {
    flags: u32,
    width: i32,
    height: i32,
    refresh: i32,
}

struct Output {
    global: u32,
    proxy: WlOutput,
    name: Option<String>,
    description: Option<String>,
    position: (i32, i32),
    physical_size: (i32, i32),
    scale: i32,
    subpixel: u32,
    transform: u32,
    make: String,
    model: String,
    modes: Vec<Mode>,
}

#[derive(Default)]
struct XdgOutput {
    manager: u32,
    output: usize,
    name: Option<String>,
    description: Option<String>,
    position: (i32, i32),
    size: (i32, i32),
}

#[derive(Default)]
struct Tranche {
    device: u64,
    flags: u32,
    /// Indices into the format table.
    formats: Vec<u16>,
}

#[derive(Default)]
struct Dmabuf {
    global: u32,
    version: u32,
    /// Formats and modifiers announced by versions before 4.
    formats: Vec<(u32, u64)>,
    /// Entries of a u32 format, u32 padding and u64 modifier; `None` when unreadable.
    table: Option<Vec<u8>>,
    main_device: u64,
    current: Tranche,
    tranches: Vec<Tranche>,
}

/// An object the compositor created, as a child of another one.
struct Node<T> {
    id: ObjectId,
    parent: ObjectId,
    info: T,
}

#[derive(Default)]
struct Tablet {
    name: Option<String>,
    vendor: u32,
    product: u32,
    bus: u32,
    paths: Vec<String>,
}

#[derive(Default)]
struct Tool {
    kind: u32,
    serial: u64,
    wacom_id: u64,
    /// Bit n is set for capability n.
    capabilities: u32,
}

#[derive(Default)]
struct Pad {
    buttons: u32,
    paths: Vec<String>,
}

#[derive(Default)]
struct PadGroup {
    modes: u32,
    strips: usize,
    rings: usize,
    dials: usize,
    buttons: Vec<i32>,
}

struct TabletSeat {
    manager: u32,
    seat: usize,
    id: ObjectId,
}

struct LeaseDevice {
    global: u32,
    id: ObjectId,
    path: Option<String>,
}

#[derive(Default)]
struct LeaseConnector {
    id: u32,
    name: Option<String>,
    description: Option<String>,
}

#[derive(Default)]
struct Color {
    global: u32,
    intents: Vec<u32>,
    features: Vec<u32>,
    transfer_functions: Vec<u32>,
    primaries: Vec<u32>,
}

#[derive(Default)]
struct ColorOutput {
    manager: u32,
    output: usize,
    failed: bool,
    identity: u32,
    icc_size: Option<u32>,
    /// Red, green, blue and white, x and y each, in millionths.
    primaries: [i32; 8],
    named_primaries: Option<u32>,
    transfer_power: Option<u32>,
    named_transfer: Option<u32>,
    /// Minimum in 1/10000 cd/m², maximum and reference in cd/m².
    luminances: (u32, u32, u32),
    target_primaries: [i32; 8],
    target_luminance: (u32, u32),
    target_max_cll: Option<u32>,
    target_max_fall: Option<u32>,
}

#[derive(Default)]
struct ColorRepresentation {
    global: u32,
    alpha_modes: Vec<u32>,
    coefficients_and_ranges: Vec<(u32, u32)>,
}

/// Everything learned so far. Lists are in arrival order.
#[derive(Default)]
struct Infos {
    globals: Vec<Global>,
    /// A request was made whose answers are still to come.
    pending: bool,
    seats: Vec<Seat>,
    outputs: Vec<Output>,
    /// The global that announced the format, and the format.
    shm_formats: Vec<(u32, u32)>,
    /// The global and its clock id.
    presentations: Vec<(u32, i32)>,
    dmabufs: Vec<Dmabuf>,
    xdg_output_manager: Option<(u32, ZxdgOutputManagerV1)>,
    xdg_outputs: Vec<XdgOutput>,
    tablet_manager: Option<(u32, ZwpTabletManagerV2)>,
    tablet_seats: Vec<TabletSeat>,
    tablets: Vec<Node<Tablet>>,
    tools: Vec<Node<Tool>>,
    pads: Vec<Node<Pad>>,
    pad_groups: Vec<Node<PadGroup>>,
    lease_devices: Vec<LeaseDevice>,
    lease_connectors: Vec<Node<LeaseConnector>>,
    color_manager: Option<(u32, WpColorManagerV1)>,
    colors: Vec<Color>,
    color_outputs: Vec<ColorOutput>,
    color_representations: Vec<ColorRepresentation>,
}

fn add_child<T: Default>(nodes: &mut Vec<Node<T>>, parent: &impl Proxy, child: &impl Proxy) {
    nodes.push(Node { id: child.id(), parent: parent.id(), info: T::default() });
}

/// The details of the object an event is for.
fn info_of<'a, T>(nodes: &'a mut [Node<T>], object: &impl Proxy) -> Option<&'a mut T> {
    let id = object.id();
    nodes.iter_mut().find(|node| node.id == id).map(|node| &mut node.info)
}

/// The children of `parent`, newest first.
fn children<'a, T>(
    nodes: &'a [Node<T>],
    parent: &'a ObjectId,
) -> impl Iterator<Item = &'a Node<T>> {
    nodes.iter().rev().filter(move |node| node.parent == *parent)
}

impl Infos {
    fn add_xdg_output(&mut self, output: usize, qh: &QueueHandle<Self>) {
        let Some((global, manager)) = &self.xdg_output_manager else { return };
        manager.get_xdg_output(&self.outputs[output].proxy, qh, self.xdg_outputs.len());
        self.xdg_outputs.push(XdgOutput { manager: *global, output, ..XdgOutput::default() });
        self.pending = true;
    }

    fn add_color_output(&mut self, output: usize, qh: &QueueHandle<Self>) {
        let Some((global, manager)) = &self.color_manager else { return };
        manager
            .get_output(&self.outputs[output].proxy, qh, ())
            .get_image_description(qh, self.color_outputs.len());
        self.color_outputs.push(ColorOutput { manager: *global, output, ..ColorOutput::default() });
        self.pending = true;
    }

    fn add_tablet_seat(&mut self, seat: usize, qh: &QueueHandle<Self>) {
        let Some((global, manager)) = &self.tablet_manager else { return };
        let id = manager.get_tablet_seat(&self.seats[seat].proxy, qh, ()).id();
        self.tablet_seats.push(TabletSeat { manager: *global, seat, id });
        self.pending = true;
    }

    /// Bind a new global if its interface has details to print.
    fn add_global(
        &mut self,
        registry: &WlRegistry,
        name: u32,
        interface: &str,
        version: u32,
        qh: &QueueHandle<Self>,
    ) {
        match interface {
            "wl_seat" => {
                let index = self.seats.len();
                self.seats.push(Seat {
                    global: name,
                    version,
                    proxy: registry.bind(name, version.min(4), qh, index),
                    name: None,
                    capabilities: 0,
                    repeat_rate: -1,
                    repeat_delay: -1,
                });
                self.add_tablet_seat(index, qh);
            }
            "wl_shm" => {
                registry.bind::<WlShm, _, _>(name, 1, qh, name);
            }
            "wl_output" => {
                let index = self.outputs.len();
                self.outputs.push(Output {
                    global: name,
                    proxy: registry.bind(name, version.min(4), qh, index),
                    name: None,
                    description: None,
                    position: (0, 0),
                    physical_size: (0, 0),
                    scale: 1,
                    subpixel: 0,
                    transform: 0,
                    make: String::new(),
                    model: String::new(),
                    modes: Vec::new(),
                });
                self.add_xdg_output(index, qh);
                self.add_color_output(index, qh);
            }
            "zwp_linux_dmabuf_v1" => {
                let index = self.dmabufs.len();
                let dmabuf: ZwpLinuxDmabufV1 = registry.bind(name, version.min(4), qh, index);
                if version >= 4 {
                    dmabuf.get_default_feedback(qh, index);
                }
                self.dmabufs.push(Dmabuf { global: name, version, ..Dmabuf::default() });
            }
            "wp_presentation" => {
                registry.bind::<WpPresentation, _, _>(name, 1, qh, self.presentations.len());
                self.presentations.push((name, -1));
            }
            "zwp_tablet_manager_v2" => {
                self.tablet_manager = Some((name, registry.bind(name, 1, qh, ())));
                for seat in (0..self.seats.len()).rev() {
                    self.add_tablet_seat(seat, qh);
                }
            }
            "zxdg_output_manager_v1" => {
                self.xdg_output_manager = Some((name, registry.bind(name, version.min(2), qh, ())));
                for output in (0..self.outputs.len()).rev() {
                    self.add_xdg_output(output, qh);
                }
            }
            "wp_drm_lease_device_v1" => {
                let index = self.lease_devices.len();
                let id = registry.bind::<WpDrmLeaseDeviceV1, _, _>(name, 1, qh, index).id();
                self.lease_devices.push(LeaseDevice { global: name, id, path: None });
            }
            "wp_color_manager_v1" => {
                let manager = registry.bind(name, 1, qh, self.colors.len());
                self.color_manager = Some((name, manager));
                self.colors.push(Color { global: name, ..Color::default() });
                for output in (0..self.outputs.len()).rev() {
                    self.add_color_output(output, qh);
                }
            }
            "wp_color_representation_manager_v1" => {
                let index = self.color_representations.len();
                registry.bind::<WpColorRepresentationManagerV1, _, _>(name, 1, qh, index);
                self.color_representations
                    .push(ColorRepresentation { global: name, ..ColorRepresentation::default() });
            }
            _ => return,
        }
        self.pending = true;
    }
}

// -- Events ------------------------------------------------------------------------------------

macro_rules! on_event {
    (
        $proxy:ty, $data:ty,
        |$state:pat_param, $object:pat_param, $event:pat_param, $index:pat_param, $qh:pat_param|
        $body:block
        $(creates $children:tt)?
    ) => {
        impl Dispatch<$proxy, $data> for Infos {
            fn event(
                $state: &mut Self,
                $object: &$proxy,
                $event: <$proxy as Proxy>::Event,
                $index: &$data,
                _: &Connection,
                $qh: &QueueHandle<Self>,
            ) $body

            $(event_created_child!(Infos, $proxy, $children);)?
        }
    };
}

delegate_noop!(Infos: ignore ZxdgOutputManagerV1);
delegate_noop!(Infos: ignore WpColorManagementOutputV1);
delegate_noop!(Infos: ignore ZwpTabletManagerV2);
delegate_noop!(Infos: ignore ZwpTabletPadRingV2);
delegate_noop!(Infos: ignore ZwpTabletPadStripV2);
delegate_noop!(Infos: ignore ZwpTabletPadDialV2);

on_event!(WlRegistry, (), |state, registry, event, (), qh| {
    if let wl_registry::Event::Global { name, interface, version } = event {
        state.add_global(registry, name, &interface, version, qh);
        state.globals.push(Global { interface, version, name });
    }
});

on_event!(WlShm, u32, |state, _, event, global, _| {
    if let wl_shm::Event::Format { format } = event {
        state.shm_formats.push((*global, format.into()));
    }
});

on_event!(WlSeat, usize, |state, proxy, event, index, qh| {
    let seat = &mut state.seats[*index];
    match event {
        wl_seat::Event::Capabilities { capabilities } => {
            seat.capabilities = capabilities.into();
            // Only a keyboard of version 4 tells its repeat settings.
            if seat.version >= 4 && seat.capabilities & 2 != 0 {
                proxy.get_keyboard(qh, *index);
                state.pending = true;
            }
        }
        wl_seat::Event::Name { name } => seat.name = Some(name),
        _ => {}
    }
});

on_event!(WlKeyboard, usize, |state, _, event, index, _| {
    if let wl_keyboard::Event::RepeatInfo { rate, delay } = event {
        let seat = &mut state.seats[*index];
        seat.repeat_rate = rate;
        seat.repeat_delay = delay;
    }
});

on_event!(WlOutput, usize, |state, _, event, index, _| {
    let output = &mut state.outputs[*index];
    match event {
        wl_output::Event::Geometry {
            x,
            y,
            physical_width,
            physical_height,
            subpixel,
            make,
            model,
            transform,
        } => {
            output.position = (x, y);
            output.physical_size = (physical_width, physical_height);
            output.subpixel = subpixel.into();
            output.transform = transform.into();
            output.make = make;
            output.model = model;
        }
        wl_output::Event::Mode { flags, width, height, refresh } => {
            output.modes.push(Mode { flags: flags.into(), width, height, refresh });
        }
        wl_output::Event::Scale { factor } => output.scale = factor,
        wl_output::Event::Name { name } => output.name = Some(name),
        wl_output::Event::Description { description } => output.description = Some(description),
        _ => {}
    }
});

on_event!(ZxdgOutputV1, usize, |state, _, event, index, _| {
    let output = &mut state.xdg_outputs[*index];
    match event {
        zxdg_output_v1::Event::LogicalPosition { x, y } => output.position = (x, y),
        zxdg_output_v1::Event::LogicalSize { width, height } => output.size = (width, height),
        zxdg_output_v1::Event::Name { name } => output.name = Some(name),
        zxdg_output_v1::Event::Description { description } => {
            output.description = Some(description);
        }
        _ => {}
    }
});

on_event!(WpPresentation, usize, |state, _, event, index, _| {
    if let wp_presentation::Event::ClockId { clk_id } = event {
        state.presentations[*index].1 = clk_id.cast_signed();
    }
});

on_event!(ZwpLinuxDmabufV1, usize, |state, _, event, index, _| {
    let dmabuf = &mut state.dmabufs[*index];
    match event {
        // Version 3 repeats every format in its modifier events.
        zwp_linux_dmabuf_v1::Event::Format { format } if dmabuf.version <= 2 => {
            dmabuf.formats.push((format, 0));
        }
        zwp_linux_dmabuf_v1::Event::Modifier { format, modifier_hi, modifier_lo } => {
            dmabuf.formats.push((format, join(modifier_hi, modifier_lo)));
        }
        _ => {}
    }
});

on_event!(ZwpLinuxDmabufFeedbackV1, usize, |state, _, event, index, _| {
    use zwp_linux_dmabuf_feedback_v1::Event;
    let dmabuf = &mut state.dmabufs[*index];
    match event {
        Event::FormatTable { fd, size } => {
            let mut table = vec![0; size as usize];
            dmabuf.table = File::from(fd).read_exact_at(&mut table, 0).ok().map(|()| table);
        }
        Event::MainDevice { device } => dmabuf.main_device = device_id(&device),
        Event::TrancheDone => {
            let tranche = std::mem::take(&mut dmabuf.current);
            dmabuf.tranches.push(tranche);
        }
        Event::TrancheTargetDevice { device } => dmabuf.current.device = device_id(&device),
        Event::TrancheFormats { indices } => {
            dmabuf.current.formats = indices
                .as_chunks::<2>()
                .0
                .iter()
                .map(|index| u16::from_ne_bytes([index[0], index[1]]))
                .collect();
        }
        Event::TrancheFlags { flags } => dmabuf.current.flags = flags.into(),
        _ => {}
    }
});

on_event!(ZwpTabletSeatV2, (), |state, seat, event, (), _| {
    match event {
        zwp_tablet_seat_v2::Event::TabletAdded { id } => add_child(&mut state.tablets, seat, &id),
        zwp_tablet_seat_v2::Event::ToolAdded { id } => add_child(&mut state.tools, seat, &id),
        zwp_tablet_seat_v2::Event::PadAdded { id } => add_child(&mut state.pads, seat, &id),
        _ => {}
    }
} creates [
    zwp_tablet_seat_v2::EVT_TABLET_ADDED_OPCODE => (ZwpTabletV2, ()),
    zwp_tablet_seat_v2::EVT_TOOL_ADDED_OPCODE => (ZwpTabletToolV2, ()),
    zwp_tablet_seat_v2::EVT_PAD_ADDED_OPCODE => (ZwpTabletPadV2, ()),
]);

on_event!(ZwpTabletV2, (), |state, proxy, event, (), _| {
    let Some(tablet) = info_of(&mut state.tablets, proxy) else { return };
    match event {
        zwp_tablet_v2::Event::Name { name } => tablet.name = Some(name),
        zwp_tablet_v2::Event::Id { vid, pid } => {
            tablet.vendor = vid;
            tablet.product = pid;
        }
        zwp_tablet_v2::Event::Path { path } => tablet.paths.push(path),
        zwp_tablet_v2::Event::Bustype { bustype } => tablet.bus = bustype.into(),
        _ => {}
    }
});

on_event!(ZwpTabletToolV2, (), |state, proxy, event, (), _| {
    use zwp_tablet_tool_v2::Event;
    let Some(tool) = info_of(&mut state.tools, proxy) else { return };
    match event {
        Event::Type { tool_type } => tool.kind = tool_type.into(),
        Event::HardwareSerial { hardware_serial_hi, hardware_serial_lo } => {
            tool.serial = join(hardware_serial_hi, hardware_serial_lo);
        }
        Event::HardwareIdWacom { hardware_id_hi, hardware_id_lo } => {
            tool.wacom_id = join(hardware_id_hi, hardware_id_lo);
        }
        Event::Capability { capability } => {
            tool.capabilities |= 1u32.checked_shl(capability.into()).unwrap_or(0);
        }
        _ => {}
    }
});

on_event!(ZwpTabletPadV2, (), |state, proxy, event, (), _| {
    if let zwp_tablet_pad_v2::Event::Group { pad_group } = &event {
        add_child(&mut state.pad_groups, proxy, pad_group);
    }
    let Some(pad) = info_of(&mut state.pads, proxy) else { return };
    match event {
        zwp_tablet_pad_v2::Event::Path { path } => pad.paths.push(path),
        zwp_tablet_pad_v2::Event::Buttons { buttons } => pad.buttons = buttons,
        _ => {}
    }
} creates [
    zwp_tablet_pad_v2::EVT_GROUP_OPCODE => (ZwpTabletPadGroupV2, ()),
]);

on_event!(ZwpTabletPadGroupV2, (), |state, proxy, event, (), _| {
    use zwp_tablet_pad_group_v2::Event;
    let Some(group) = info_of(&mut state.pad_groups, proxy) else { return };
    match event {
        Event::Buttons { buttons } => {
            group.buttons = buttons
                .as_chunks::<4>().0.iter()
                .map(|button| i32::from_ne_bytes([button[0], button[1], button[2], button[3]]))
                .collect();
        }
        Event::Modes { modes } => group.modes = modes,
        Event::Ring { .. } => group.rings += 1,
        Event::Strip { .. } => group.strips += 1,
        Event::Dial { .. } => group.dials += 1,
        _ => {}
    }
} creates [
    zwp_tablet_pad_group_v2::EVT_RING_OPCODE => (ZwpTabletPadRingV2, ()),
    zwp_tablet_pad_group_v2::EVT_STRIP_OPCODE => (ZwpTabletPadStripV2, ()),
    zwp_tablet_pad_group_v2::EVT_DIAL_OPCODE => (ZwpTabletPadDialV2, ()),
]);

on_event!(WpDrmLeaseDeviceV1, usize, |state, proxy, event, index, _| {
    match event {
        wp_drm_lease_device_v1::Event::DrmFd { fd } => {
            state.lease_devices[*index].path = drm_card_path(&fd);
        }
        wp_drm_lease_device_v1::Event::Connector { id } => {
            add_child(&mut state.lease_connectors, proxy, &id);
        }
        _ => {}
    }
} creates [
    wp_drm_lease_device_v1::EVT_CONNECTOR_OPCODE => (WpDrmLeaseConnectorV1, ()),
]);

on_event!(WpDrmLeaseConnectorV1, (), |state, proxy, event, (), _| {
    use wp_drm_lease_connector_v1::Event;
    let Some(connector) = info_of(&mut state.lease_connectors, proxy) else { return };
    match event {
        Event::Name { name } => connector.name = Some(name),
        Event::Description { description } => connector.description = Some(description),
        Event::ConnectorId { connector_id } => connector.id = connector_id,
        _ => {}
    }
});

on_event!(WpColorManagerV1, usize, |state, _, event, index, _| {
    use wp_color_manager_v1::Event;
    let color = &mut state.colors[*index];
    match event {
        Event::SupportedIntent { render_intent } => color.intents.push(render_intent.into()),
        Event::SupportedFeature { feature } => color.features.push(feature.into()),
        Event::SupportedTfNamed { tf } => color.transfer_functions.push(tf.into()),
        Event::SupportedPrimariesNamed { primaries } => color.primaries.push(primaries.into()),
        _ => {}
    }
});

on_event!(WpImageDescriptionV1, usize, |state, proxy, event, index, qh| {
    let output = &mut state.color_outputs[*index];
    match event {
        wp_image_description_v1::Event::Failed { .. } => output.failed = true,
        wp_image_description_v1::Event::Ready { identity } => {
            output.identity = identity;
            proxy.get_information(qh, *index);
            state.pending = true;
        }
        _ => {}
    }
});

on_event!(WpImageDescriptionInfoV1, usize, |state, _, event, index, _| {
    use wp_image_description_info_v1::Event;
    let output = &mut state.color_outputs[*index];
    match event {
        Event::IccFile { icc_size, .. } => output.icc_size = Some(icc_size),
        Event::Primaries { r_x, r_y, g_x, g_y, b_x, b_y, w_x, w_y } => {
            output.primaries = [r_x, r_y, g_x, g_y, b_x, b_y, w_x, w_y];
        }
        Event::PrimariesNamed { primaries } => output.named_primaries = Some(primaries.into()),
        Event::TfPower { eexp } => output.transfer_power = Some(eexp),
        Event::TfNamed { tf } => output.named_transfer = Some(tf.into()),
        Event::Luminances { min_lum, max_lum, reference_lum } => {
            output.luminances = (min_lum, max_lum, reference_lum);
        }
        Event::TargetPrimaries { r_x, r_y, g_x, g_y, b_x, b_y, w_x, w_y } => {
            output.target_primaries = [r_x, r_y, g_x, g_y, b_x, b_y, w_x, w_y];
        }
        Event::TargetLuminance { min_lum, max_lum } => {
            output.target_luminance = (min_lum, max_lum);
        }
        Event::TargetMaxCll { max_cll } => output.target_max_cll = Some(max_cll),
        Event::TargetMaxFall { max_fall } => output.target_max_fall = Some(max_fall),
        _ => {}
    }
});

on_event!(WpColorRepresentationManagerV1, usize, |state, _, event, index, _| {
    use wp_color_representation_manager_v1::Event;
    let color = &mut state.color_representations[*index];
    match event {
        Event::SupportedAlphaMode { alpha_mode } => color.alpha_modes.push(alpha_mode.into()),
        Event::SupportedCoefficientsAndRanges { coefficients, range } => {
            color.coefficients_and_ranges.push((coefficients.into(), range.into()));
        }
        _ => {}
    }
});

fn join(high: u32, low: u32) -> u64 {
    u64::from(high) << 32 | u64::from(low)
}

/// A `dev_t` sent as an array of bytes.
fn device_id(bytes: &[u8]) -> u64 {
    bytes.try_into().map_or(0, u64::from_ne_bytes)
}

// -- Text --------------------------------------------------------------------------------------

/// What C prints for a string that never arrived.
fn or_null(text: Option<&String>) -> &str {
    text.map_or("(null)", String::as_str)
}

/// The name of an enum value; `names` starts at the value `first`.
fn named(names: &[&'static str], first: u32, value: u32) -> &'static str {
    value
        .checked_sub(first)
        .and_then(|index| names.get(index as usize).copied())
        .unwrap_or("unexpected value")
}

const TRANSFER_FUNCTIONS: [&str; 13] = [
    "bt1886",
    "gamma22",
    "gamma28",
    "st240",
    "ext_linear",
    "log100",
    "log316",
    "xvycc",
    "srgb",
    "ext_srgb",
    "st2084_pq",
    "st428",
    "hlg",
];
const PRIMARIES: [&str; 10] = [
    "srgb",
    "pal_m",
    "pal",
    "ntsc",
    "generic_film",
    "bt2020",
    "cie1931_xyz",
    "dci_p3",
    "display_p3",
    "adobe_rgb",
];

impl fmt::Display for Infos {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        for global in &self.globals {
            let Global { interface, version, name } = global;
            let quoted = format!("'{interface}',");
            writeln!(f, "interface: {quoted:<45} version: {version:2}, name: {name:2}")?;
            match interface.as_str() {
                "wl_seat" => self.fmt_seat(f, *name)?,
                "wl_shm" => self.fmt_shm(f, *name)?,
                "wl_output" => self.fmt_output(f, *name)?,
                "zwp_linux_dmabuf_v1" => self.fmt_dmabuf(f, *name)?,
                "wp_presentation" => self.fmt_presentation(f, *name)?,
                "zwp_tablet_manager_v2" => self.fmt_tablet_seats(f, *name)?,
                "zxdg_output_manager_v1" => self.fmt_xdg_outputs(f, *name)?,
                "wp_drm_lease_device_v1" => self.fmt_lease_device(f, *name)?,
                "wp_color_manager_v1" => self.fmt_color(f, *name)?,
                "wp_color_representation_manager_v1" => {
                    self.fmt_color_representation(f, *name)?;
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl Infos {
    fn fmt_seat(&self, f: &mut Formatter<'_>, global: u32) -> fmt::Result {
        let Some(seat) = self.seats.iter().find(|seat| seat.global == global) else {
            return Ok(());
        };
        writeln!(f, "\tname: {}", or_null(seat.name.as_ref()))?;
        f.write_str("\tcapabilities:")?;
        for (bit, name) in [(1, " pointer"), (2, " keyboard"), (4, " touch")] {
            if seat.capabilities & bit != 0 {
                f.write_str(name)?;
            }
        }
        writeln!(f)?;
        if seat.repeat_rate > 0 {
            writeln!(f, "\tkeyboard repeat rate: {}", seat.repeat_rate)?;
        }
        if seat.repeat_delay > 0 {
            writeln!(f, "\tkeyboard repeat delay: {}", seat.repeat_delay)?;
        }
        Ok(())
    }

    fn fmt_shm(&self, f: &mut Formatter<'_>, global: u32) -> fmt::Result {
        f.write_str("\tformats (fourcc):")?;
        for (_, format) in self.shm_formats.iter().rev().filter(|(owner, _)| *owner == global) {
            match format {
                0 => f.write_str("\n\t         0 = 'AR24'")?,
                1 => f.write_str("\n\t         1 = 'XR24'")?,
                _ => write!(f, "\n\t0x{format:08x} = '{}'", fourcc(*format))?,
            }
        }
        writeln!(f)
    }

    fn fmt_output(&self, f: &mut Formatter<'_>, global: u32) -> fmt::Result {
        let Some(output) = self.outputs.iter().find(|output| output.global == global) else {
            return Ok(());
        };
        if let Some(name) = &output.name {
            writeln!(f, "\tname: {name}")?;
        }
        if let Some(description) = &output.description {
            writeln!(f, "\tdescription: {description}")?;
        }
        write!(f, "\tx: {}, y: {},", output.position.0, output.position.1)?;
        if output.proxy.version() >= 2 {
            write!(f, " scale: {},", output.scale)?;
        }
        let (width, height) = output.physical_size;
        writeln!(f, "\n\tphysical_width: {width} mm, physical_height: {height} mm,")?;
        writeln!(f, "\tmake: '{}', model: '{}',", output.make, output.model)?;
        let subpixel = named(
            &[
                "unknown",
                "none",
                "horizontal rgb",
                "horizontal bgr",
                "vertical rgb",
                "vertical bgr",
            ],
            0,
            output.subpixel,
        );
        let transform = named(
            &[
                "normal",
                "90°",
                "180°",
                "270°",
                "flipped",
                "flipped 90°",
                "flipped 180°",
                "flipped 270°",
            ],
            0,
            output.transform,
        );
        writeln!(f, "\tsubpixel_orientation: {subpixel}, output_transform: {transform},")?;
        for Mode { flags, width, height, refresh } in &output.modes {
            let hertz = *refresh as f32 / 1000.0;
            writeln!(f, "\tmode:")?;
            writeln!(f, "\t\twidth: {width} px, height: {height} px, refresh: {hertz:.3} Hz,")?;
            f.write_str("\t\tflags:")?;
            if flags & 1 != 0 {
                f.write_str(" current")?;
            }
            if flags & 2 != 0 {
                f.write_str(" preferred")?;
            }
            writeln!(f)?;
        }
        Ok(())
    }

    fn fmt_dmabuf(&self, f: &mut Formatter<'_>, global: u32) -> fmt::Result {
        let Some(dmabuf) = self.dmabufs.iter().find(|dmabuf| dmabuf.global == global) else {
            return Ok(());
        };
        if dmabuf.main_device != 0 {
            write!(f, "\tmain device: {}", device_text(dmabuf.main_device))?;
            let Some(table) = &dmabuf.table else {
                return writeln!(f, "\tError: failed to map format table");
            };
            let (entries, _) = table.as_chunks::<16>();
            for tranche in dmabuf.tranches.iter().rev() {
                write!(f, "\n\ttranche\n\t\ttarget device: {}", device_text(tranche.device))?;
                f.write_str("\n\t\tflags: ")?;
                if tranche.flags == 0 {
                    f.write_str("none")?;
                }
                if tranche.flags & 1 != 0 {
                    f.write_str("scanout")?;
                }
                f.write_str("\n\t\tformats (fourcc) and modifiers (names):")?;
                let formats = tranche.formats.iter().filter_map(|index| {
                    let [a, b, c, d, _, _, _, _, modifier @ ..] = entries.get(*index as usize)?;
                    Some((u32::from_ne_bytes([*a, *b, *c, *d]), u64::from_ne_bytes(*modifier)))
                });
                for (format, modifier) in formats {
                    write!(f, "\n\t\t{}", format_and_modifier(format, modifier))?;
                }
            }
        } else if dmabuf.version > 2 {
            f.write_str("\tformats (fourcc) and modifiers (names):")?;
            for (format, modifier) in dmabuf.formats.iter().rev() {
                write!(f, "\n\t{}", format_and_modifier(*format, *modifier))?;
            }
        } else {
            f.write_str("\tformats (fourcc):")?;
            for (format, _) in dmabuf.formats.iter().rev() {
                write!(f, "\n\t0x{format:08x} = '{}'", fourcc(*format))?;
            }
        }
        writeln!(f)
    }

    fn fmt_presentation(&self, f: &mut Formatter<'_>, global: u32) -> fmt::Result {
        for (_, clock) in self.presentations.iter().filter(|(owner, _)| *owner == global) {
            let name = match clock {
                0 => "CLOCK_REALTIME",
                1 => "CLOCK_MONOTONIC",
                2 | 3 => "(null)",
                4 => "CLOCK_MONOTONIC_RAW",
                5 => "CLOCK_REALTIME_COARSE",
                6 => "CLOCK_MONOTONIC_COARSE",
                7 => "CLOCK_BOOTTIME",
                _ => "unknown",
            };
            writeln!(f, "\tpresentation clock id: {clock} ({name})")?;
        }
        Ok(())
    }

    fn fmt_xdg_outputs(&self, f: &mut Formatter<'_>, global: u32) -> fmt::Result {
        for output in self.xdg_outputs.iter().rev().filter(|output| output.manager == global) {
            writeln!(f, "\txdg_output_v1")?;
            writeln!(f, "\t\toutput: {}", self.outputs[output.output].global)?;
            if let Some(name) = &output.name {
                writeln!(f, "\t\tname: '{name}'")?;
            }
            if let Some(description) = &output.description {
                writeln!(f, "\t\tdescription: '{description}'")?;
            }
            let ((x, y), (width, height)) = (output.position, output.size);
            writeln!(f, "\t\tlogical_x: {x}, logical_y: {y}")?;
            writeln!(f, "\t\tlogical_width: {width}, logical_height: {height}")?;
        }
        Ok(())
    }

    fn fmt_tablet_seats(&self, f: &mut Formatter<'_>, global: u32) -> fmt::Result {
        for seat in self.tablet_seats.iter().rev().filter(|seat| seat.manager == global) {
            let mut tablets = children(&self.tablets, &seat.id).peekable();
            let mut pads = children(&self.pads, &seat.id).peekable();
            let mut tools = children(&self.tools, &seat.id).peekable();
            // A seat without a tablet is irrelevant.
            if tablets.peek().is_none() && pads.peek().is_none() && tools.peek().is_none() {
                continue;
            }
            writeln!(f, "\ttablet_seat: {}", or_null(self.seats[seat.seat].name.as_ref()))?;
            for tablet in tablets {
                fmt_tablet(f, &tablet.info)?;
            }
            for pad in pads {
                writeln!(f, "\t\tpad:")?;
                writeln!(f, "\t\t\tbuttons: {}", pad.info.buttons)?;
                for path in pad.info.paths.iter().rev() {
                    writeln!(f, "\t\t\tpath: {path}")?;
                }
                for group in children(&self.pad_groups, &pad.id) {
                    fmt_pad_group(f, &group.info)?;
                }
            }
            for tool in tools {
                fmt_tool(f, &tool.info)?;
            }
        }
        Ok(())
    }

    fn fmt_lease_device(&self, f: &mut Formatter<'_>, global: u32) -> fmt::Result {
        let Some(device) = self.lease_devices.iter().find(|device| device.global == global) else {
            return Ok(());
        };
        writeln!(f, "\tpath: {}", or_null(device.path.as_ref()))?;
        for Node { info, .. } in children(&self.lease_connectors, &device.id) {
            writeln!(f, "\tconnector:")?;
            writeln!(f, "\t\tid: {}", info.id)?;
            writeln!(f, "\t\tname: {}", or_null(info.name.as_ref()))?;
            writeln!(f, "\t\tdescription: {}", or_null(info.description.as_ref()))?;
        }
        Ok(())
    }

    fn fmt_color(&self, f: &mut Formatter<'_>, global: u32) -> fmt::Result {
        let Some(color) = self.colors.iter().find(|color| color.global == global) else {
            return Ok(());
        };
        let intents = ["perceptual", "relative", "saturation", "absolute", "relative_bpc"];
        let features = [
            "icc_v2_v4",
            "parametric",
            "set_primaries",
            "set_tf_power",
            "set_luminances",
            "set_mastering_display_primaries",
            "extended_target_volume",
            "windows_scrgb",
        ];
        for (title, values, names, first) in [
            ("rendering intents", &color.intents, &intents[..], 0),
            ("features", &color.features, &features[..], 0),
            ("named transfer functions", &color.transfer_functions, &TRANSFER_FUNCTIONS[..], 1),
            ("named primaries", &color.primaries, &PRIMARIES[..], 1),
        ] {
            writeln!(f, "\tsupported {title}:")?;
            for value in values {
                writeln!(f, "\t\t{}", named(names, first, *value))?;
            }
        }
        for output in self.color_outputs.iter().rev().filter(|output| output.manager == global) {
            writeln!(f, "\toutput: {}", self.outputs[output.output].global)?;
            fmt_color_output(f, output)?;
        }
        Ok(())
    }

    fn fmt_color_representation(&self, f: &mut Formatter<'_>, global: u32) -> fmt::Result {
        let Some(color) = self.color_representations.iter().find(|color| color.global == global)
        else {
            return Ok(());
        };
        writeln!(f, "\tsupported alpha modes:")?;
        for mode in &color.alpha_modes {
            let names = [
                "premultiplied alpha in electrical values",
                "premultiplied alpha in optical values",
                "straight alpha",
            ];
            writeln!(f, "\t\t{}", named(&names, 0, *mode))?;
        }
        writeln!(f, "\tsupported matrix coefficients and ranges:")?;
        for (coefficients, range) in &color.coefficients_and_ranges {
            let names =
                ["identity", "bt709", "fcc", "bt601", "smpte240", "bt2020", "bt2020_cl", "ictcp"];
            let coefficients = named(&names, 1, *coefficients);
            writeln!(f, "\t\t{coefficients}, {} range", named(&["full", "limited"], 1, *range))?;
        }
        Ok(())
    }
}

fn fmt_tablet(f: &mut Formatter<'_>, tablet: &Tablet) -> fmt::Result {
    writeln!(f, "\t\ttablet: {}", or_null(tablet.name.as_ref()))?;
    writeln!(f, "\t\t\tvendor: {}", tablet.vendor)?;
    writeln!(f, "\t\t\tproduct: {}", tablet.product)?;
    if tablet.bus != 0 {
        let name = match tablet.bus {
            3 => "usb",
            5 => "bluetooth",
            6 => "virtual",
            17 => "serial",
            24 => "i2c",
            _ => "unknown",
        };
        writeln!(f, "\t\t\tbustype: {name} ({})", tablet.bus)?;
    }
    for path in tablet.paths.iter().rev() {
        writeln!(f, "\t\t\tpath: {path}")?;
    }
    Ok(())
}

fn fmt_pad_group(f: &mut Formatter<'_>, group: &PadGroup) -> fmt::Result {
    writeln!(f, "\t\t\tgroup:")?;
    writeln!(f, "\t\t\t\tmodes: {}", group.modes)?;
    writeln!(f, "\t\t\t\tstrips: {}", group.strips)?;
    writeln!(f, "\t\t\t\trings: {}", group.rings)?;
    writeln!(f, "\t\t\t\tdials: {}", group.dials)?;
    f.write_str("\t\t\t\tbuttons:")?;
    for button in &group.buttons {
        write!(f, " {button}")?;
    }
    writeln!(f)
}

fn fmt_tool(f: &mut Formatter<'_>, tool: &Tool) -> fmt::Result {
    let kind = match tool.kind {
        0x140 => "pen",
        0x141 => "eraser",
        0x142 => "brush",
        0x143 => "pencil",
        0x144 => "airbrush",
        0x145 => "finger",
        0x146 => "mouse",
        0x147 => "lens",
        _ => "Unknown type",
    };
    writeln!(f, "\t\ttablet_tool: {kind}")?;
    if tool.serial != 0 {
        writeln!(f, "\t\t\thardware serial: {:x}", tool.serial)?;
    }
    if tool.wacom_id != 0 {
        writeln!(f, "\t\t\thardware wacom: {:x}", tool.wacom_id)?;
    }
    f.write_str("\t\t\tcapabilities:")?;
    let names = ["tilt", "pressure", "distance", "rotation", "slider", "wheel"];
    for (capability, name) in (1..).zip(names) {
        if tool.capabilities & (1 << capability) != 0 {
            write!(f, " {name}")?;
        }
    }
    writeln!(f)
}

fn fmt_color_output(f: &mut Formatter<'_>, output: &ColorOutput) -> fmt::Result {
    if output.failed {
        return writeln!(f, "\t\tdescription failed");
    }
    writeln!(f, "\t\timage description id: {}", output.identity)?;
    if let Some(size) = output.icc_size {
        return writeln!(f, "\t\ticc file: size {size}");
    }
    writeln!(f, "\t\tprimaries (xy):")?;
    fmt_primaries(f, &output.primaries)?;
    if let Some(primaries) = output.named_primaries {
        writeln!(f, "\t\tprimaries_named: {}", named(&PRIMARIES, 1, primaries))?;
    }
    if let Some(power) = output.transfer_power {
        writeln!(f, "\t\ttf_power: {}", ten_thousandths(power))?;
    }
    if let Some(transfer) = output.named_transfer {
        writeln!(f, "\t\ttf_named: {}", named(&TRANSFER_FUNCTIONS, 1, transfer))?;
    }
    let (min, max, reference) = output.luminances;
    let min = ten_thousandths(min);
    writeln!(f, "\t\tluminances (cd/m²): min {min} max {max} reference {reference}")?;
    writeln!(f, "\t\ttarget primaries (xy):")?;
    fmt_primaries(f, &output.target_primaries)?;
    let (min, max) = output.target_luminance;
    writeln!(f, "\t\ttarget_luminances (cd/m²): min {} max {max}", ten_thousandths(min))?;
    if let Some(max) = output.target_max_cll {
        writeln!(f, "\t\tmax_cll (cd/m²): {max}")?;
    }
    if let Some(max) = output.target_max_fall {
        writeln!(f, "\t\tmax_fall (cd/m²): {max}")?;
    }
    Ok(())
}

fn fmt_primaries(f: &mut Formatter<'_>, primaries: &[i32; 8]) -> fmt::Result {
    let [r_x, r_y, g_x, g_y, b_x, b_y, w_x, w_y] = primaries.map(|value| {
        // wayland-info divides these signed values as unsigned ones.
        let value = value.cast_unsigned();
        format!("{}.{:06}", value / 1_000_000, value % 1_000_000)
    });
    writeln!(f, "\t\t\t red: {r_x} {r_y} green: {g_x} {g_y}")?;
    writeln!(f, "\t\t\tblue: {b_x} {b_y} white: {w_x} {w_y}")
}

fn ten_thousandths(value: u32) -> String {
    format!("{}.{:04}", value / 10_000, value % 10_000)
}

// -- DRM names, as libdrm 2.4.134 gives them ---------------------------------------------------

/// The four characters of a format code, `?` for unprintable ones.
fn fourcc(format: u32) -> String {
    format
        .to_le_bytes()
        .map(|byte| match byte {
            b'\t'..=b'\r' | b' '..=b'~' => char::from(byte),
            _ => '?',
        })
        .iter()
        .collect()
}

fn format_and_modifier(format: u32, modifier: u64) -> String {
    let vendor = (modifier >> 56) as usize;
    let name = modifier_name(modifier);
    let modifier_text = match (MODIFIER_VENDORS.get(vendor), name) {
        (None, _) => "UNKNOWN".to_owned(),
        (Some(vendor), None) => format!("{vendor}_UNKNOWN_MODIFIER"),
        (Some(&"NONE"), Some(name)) => name,
        (Some(vendor), Some(name)) => format!("{vendor}_{name}"),
    };
    format!("0x{format:08x} = '{}'; 0x{modifier:016x} = {modifier_text}", fourcc(format))
}

/// Vendor names by the top byte of a modifier.
const MODIFIER_VENDORS: [&str; 13] = [
    "NONE",
    "INTEL",
    "AMD",
    "NVIDIA",
    "SAMSUNG",
    "QCOM",
    "VIVANTE",
    "BROADCOM",
    "ARM",
    "ALLWINNER",
    "AMLOGIC",
    "MTK",
    "APPLE",
];

/// Modifiers that are a single value.
const SIMPLE_MODIFIERS: [(u64, &str); 46] = [
    (0x00ff_ffff_ffff_ffff, "INVALID"),
    (0x0000_0000_0000_0000, "LINEAR"),
    (0x0100_0000_0000_0001, "X_TILED"),
    (0x0100_0000_0000_0002, "Y_TILED"),
    (0x0100_0000_0000_0003, "Yf_TILED"),
    (0x0100_0000_0000_0004, "Y_TILED_CCS"),
    (0x0100_0000_0000_0005, "Yf_TILED_CCS"),
    (0x0100_0000_0000_0006, "Y_TILED_GEN12_RC_CCS"),
    (0x0100_0000_0000_0007, "Y_TILED_GEN12_MC_CCS"),
    (0x0100_0000_0000_0008, "Y_TILED_GEN12_RC_CCS_CC"),
    (0x0100_0000_0000_0009, "4_TILED"),
    (0x0100_0000_0000_000a, "4_TILED_DG2_RC_CCS"),
    (0x0100_0000_0000_000b, "4_TILED_DG2_MC_CCS"),
    (0x0100_0000_0000_000c, "4_TILED_DG2_RC_CCS_CC"),
    (0x0100_0000_0000_000d, "4_TILED_MTL_RC_CCS"),
    (0x0100_0000_0000_000e, "4_TILED_MTL_MC_CCS"),
    (0x0100_0000_0000_000f, "4_TILED_MTL_RC_CCS_CC"),
    (0x0100_0000_0000_0010, "4_TILED_LNL_CCS"),
    (0x0100_0000_0000_0011, "4_TILED_BMG_CCS"),
    (0x0400_0000_0000_0001, "64_32_TILE"),
    (0x0400_0000_0000_0002, "16_16_TILE"),
    (0x0500_0000_0000_0001, "COMPRESSED"),
    (0x0500_0000_0000_0003, "TILED3"),
    (0x0500_0000_0000_0002, "TILED2"),
    (0x0600_0000_0000_0001, "TILED"),
    (0x0600_0000_0000_0002, "SUPER_TILED"),
    (0x0600_0000_0000_0003, "SPLIT_TILED"),
    (0x0600_0000_0000_0004, "SPLIT_SUPER_TILED"),
    (0x0300_0000_0000_0001, "TEGRA_TILED"),
    (0x0300_0000_0000_0010, "16BX2_BLOCK_ONE_GOB"),
    (0x0300_0000_0000_0011, "16BX2_BLOCK_TWO_GOB"),
    (0x0300_0000_0000_0012, "16BX2_BLOCK_FOUR_GOB"),
    (0x0300_0000_0000_0013, "16BX2_BLOCK_EIGHT_GOB"),
    (0x0300_0000_0000_0014, "16BX2_BLOCK_SIXTEEN_GOB"),
    (0x0300_0000_0000_0015, "16BX2_BLOCK_THIRTYTWO_GOB"),
    (0x0700_0000_0000_0001, "VC4_T_TILED"),
    (0x0700_0000_0000_0002, "SAND32"),
    (0x0700_0000_0000_0003, "SAND64"),
    (0x0700_0000_0000_0004, "SAND128"),
    (0x0700_0000_0000_0005, "SAND256"),
    (0x0700_0000_0000_0006, "UIF"),
    (0x0810_0000_0000_0001, "16X16_BLOCK_U_INTERLEAVED"),
    (0x0810_0000_0000_0002, "INTERLEAVED_64K"),
    (0x0900_0000_0000_0001, "TILED"),
    (0x0c00_0000_0000_0001, "GPU_TILED"),
    (0x0c00_0000_0000_0002, "GPU_TILED_COMPRESSED"),
];

fn modifier_name(modifier: u64) -> Option<String> {
    let structured = match modifier >> 56 {
        0x02 => amd_modifier(modifier),
        0x03 => nvidia_modifier(modifier),
        0x06 => Some(vivante_modifier(modifier)),
        0x08 => arm_modifier(modifier),
        0x0a => Some(amlogic_modifier(modifier)),
        _ => None,
    };
    structured.or_else(|| {
        let (_, name) = SIMPLE_MODIFIERS.iter().find(|(value, _)| *value == modifier)?;
        Some((*name).to_owned())
    })
}

fn amd_modifier(modifier: u64) -> Option<String> {
    const GFX9_TILES: [&str; 32] = [
        "LINEAR",
        "256B_S",
        "256B_D",
        "256B_R",
        "4KB_Z",
        "4KB_S",
        "4KB_D",
        "4KB_R",
        "64KB_Z",
        "64KB_S",
        "64KB_D",
        "64KB_R",
        "INVALID12",
        "INVALID13",
        "INVALID14",
        "INVALID15",
        "64KB_Z_T",
        "64KB_S_T",
        "64KB_D_T",
        "64KB_R_T",
        "4KB_Z_X",
        "4KB_S_X",
        "4KB_D_X",
        "4KB_R_X",
        "64KB_Z_X",
        "64KB_S_X",
        "64KB_D_X",
        "64KB_R_X",
        "256KB_Z_X",
        "256KB_S_X",
        "256KB_D_X",
        "256KB_R_X",
    ];
    const GFX12_TILES: [&str; 8] =
        ["LINEAR", "256B_2D", "4KB_2D", "64KB_2D", "256KB_2D", "4KB_3D", "64KB_3D", "256KB_3D"];
    let field = |shift: u32, mask: u64| modifier >> shift & mask;
    let flag = |shift: u32| field(shift, 1) != 0;
    let version = field(0, 0xff);
    let tile = field(8, 0x1f) as usize;
    let dcc = flag(13);
    let dcc_text = || format!(",DCC,DCC_MAX_COMPRESSED_BLOCK={}B", 64 << field(18, 0x3));

    let mut name = match version {
        1 => "GFX9",
        2 => "GFX10",
        3 => "GFX10_RBPLUS",
        4 => "GFX11",
        5 => "GFX12",
        _ => return None,
    }
    .to_owned();
    name.push(',');
    if version == 5 {
        name += GFX12_TILES.get(tile).copied().unwrap_or("(null)");
        if dcc {
            name += &dcc_text();
        }
        return Some(name);
    }
    name += GFX9_TILES[tile];
    // The _T and _X modes depend on the chip.
    if tile >= 16 {
        name += &format!(",PIPE_XOR_BITS={}", field(21, 0x7));
        match version {
            1 => name += &format!(",BANK_XOR_BITS={}", field(24, 0x7)),
            3 | 4 => name += &format!(",PACKERS={}", field(27, 0x7)),
            _ => {}
        }
    }
    if dcc {
        let (retile, pipe_align) = (flag(14), flag(15));
        if version == 1 && (pipe_align || retile) {
            name += &format!(",RB={},PIPE={}", field(30, 0x7), field(33, 0x7));
        }
        name += &dcc_text();
        for (set, text) in [
            (flag(16), ",DCC_INDEPENDENT_64B"),
            (flag(17), ",DCC_INDEPENDENT_128B"),
            (flag(20), ",DCC_CONSTANT_ENCODE"),
            (pipe_align, ",DCC_PIPE_ALIGN"),
            (retile, ",DCC_RETILE"),
        ] {
            if set {
                name += text;
            }
        }
    }
    Some(name)
}

fn nvidia_modifier(modifier: u64) -> Option<String> {
    let field = |shift: u32, mask: u64| modifier >> shift & mask;
    (field(4, 1) == 1).then(|| {
        format!(
            "BLOCK_LINEAR_2D,HEIGHT={},KIND={},GEN={},SECTOR={},COMPRESSION={}",
            field(0, 0xf),
            field(12, 0xff),
            field(20, 0x3),
            field(22, 0x1),
            field(23, 0x7),
        )
    })
}

fn vivante_modifier(modifier: u64) -> String {
    let status = match modifier >> 48 & 0xf {
        0 => "",
        1 => ",TS=64B_4",
        2 => ",TS=64B_2",
        3 => ",TS=128B_4",
        4 => ",TS=256B_4",
        _ => ",TS=UNKNOWN",
    };
    let compression = match modifier >> 52 & 0xf {
        0 => "",
        1 => ",COMP=DEC400",
        _ => ",COMP=UNKNOWN",
    };
    let tiling = match modifier & 0xffff_ffff_ffff {
        1 => "TILED",
        2 => "SUPER_TILED",
        3 => "SPLIT_TILED",
        4 => "SPLIT_SUPER_TILED",
        _ => "UNKNOWN",
    };
    format!("{tiling}{status}{compression}")
}

fn arm_modifier(modifier: u64) -> Option<String> {
    match modifier >> 52 & 0xf {
        0 => {
            let block = match modifier & 0xf {
                1 => "16x16",
                2 => "32x8",
                3 => "64x4",
                4 => "32x8_64x4",
                _ => return None,
            };
            let modes: Vec<&str> =
                ["YTR", "SPLIT", "SPARSE", "CBR", "TILED", "SC", "DB", "BCH", "USM"]
                    .into_iter()
                    .enumerate()
                    .filter(|(index, _)| modifier >> (index + 4) & 1 != 0)
                    .map(|(_, name)| name)
                    .collect();
            let modes =
                if modes.is_empty() { String::new() } else { format!("MODE={}", modes.join("|")) };
            Some(format!("BLOCK_SIZE={block},{modes}"))
        }
        2 => {
            let unit = |shift: u32| match modifier >> shift & 0xf {
                1 => Some("CU_16"),
                2 => Some("CU_24"),
                3 => Some("CU_32"),
                _ => None,
            };
            let chroma = unit(4).map(|unit| format!("P12={unit},")).unwrap_or_default();
            let layout = if modifier >> 8 & 1 == 1 { "SCAN" } else { "ROT" };
            Some(format!("P0={},{chroma}{layout}", unit(0)?))
        }
        _ => None,
    }
}

fn amlogic_modifier(modifier: u64) -> String {
    let layout = match modifier & 0xff {
        1 => "BASIC",
        2 => "SCATTER",
        _ => "INVALID_LAYOUT",
    };
    let options = if modifier >> 8 & 1 == 1 { "MEM_SAVING" } else { "0" };
    format!("FBC,LAYOUT={layout},OPTIONS={options}")
}

/// A device number, with its /dev/dri nodes if the device has any.
fn device_text(device: u64) -> String {
    let mut text = format!("0x{device:X}");
    if let Some((primary, render)) = drm_nodes(device) {
        text += &format!(" ({primary}");
        if let Some(render) = render {
            text += &format!(" or {render}");
        }
        text.push(')');
    }
    text
}

/// The primary and render nodes of the GPU that `device` is a node of.
fn drm_nodes(device: u64) -> Option<(String, Option<String>)> {
    let (major, minor) = (rustix::fs::major(device), rustix::fs::minor(device));
    let siblings: Vec<String> = fs::read_dir(format!("/sys/dev/char/{major}:{minor}/device/drm"))
        .ok()?
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .collect();
    let node = |prefix: &str| {
        let name = siblings.iter().find(|name| name.starts_with(prefix))?;
        let path = format!("/dev/dri/{name}");
        Path::new(&path).exists().then_some(path)
    };
    Some((node("card")?, node("renderD")))
}

/// The path of the primary node that `fd` has open.
fn drm_card_path(fd: &OwnedFd) -> Option<String> {
    let device = rustix::fs::fstat(fd).ok()?.st_rdev;
    (0..64)
        .map(|index| format!("/dev/dri/card{index}"))
        .find(|path| fs::metadata(path).is_ok_and(|node| node.rdev() == device))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The expected names come from libdrm's drmGetFormatModifierName().
    #[test]
    fn modifier_names_match_libdrm() {
        for (modifier, name) in [
            (0x0100_0000_0000_0004, Some("Y_TILED_CCS")),
            (0x0100_0000_0000_0099, None),
            (
                0x0300_0000_0060_6014,
                Some("BLOCK_LINEAR_2D,HEIGHT=4,KIND=6,GEN=2,SECTOR=1,COMPRESSION=0"),
            ),
            (0x0300_0000_0000_0001, Some("TEGRA_TILED")),
            (
                0x0200_0000_18c5_3b03,
                Some(
                    "GFX10_RBPLUS,64KB_R_X,PIPE_XOR_BITS=6,PACKERS=3,DCC,\
                     DCC_MAX_COMPRESSED_BLOCK=128B,DCC_INDEPENDENT_64B",
                ),
            ),
            (0x0200_0000_0000_0901, Some("GFX9,64KB_S")),
            (
                0x0200_0006_8472_f901,
                Some(
                    "GFX9,64KB_S_X,PIPE_XOR_BITS=3,BANK_XOR_BITS=4,RB=2,PIPE=3,DCC,\
                     DCC_MAX_COMPRESSED_BLOCK=64B,DCC_INDEPENDENT_128B,DCC_CONSTANT_ENCODE,\
                     DCC_PIPE_ALIGN,DCC_RETILE",
                ),
            ),
            (0x0200_0000_0008_2305, Some("GFX12,64KB_2D,DCC,DCC_MAX_COMPRESSED_BLOCK=256B")),
            (0x0200_0000_0000_1f05, Some("GFX12,(null)")),
            (0x0200_0000_0000_0009, None),
            (0x0800_0000_0000_0051, Some("BLOCK_SIZE=16x16,MODE=YTR|SPARSE")),
            (0x0800_0000_0000_0001, Some("BLOCK_SIZE=16x16,")),
            (0x0800_0000_0000_01f9, None),
            (0x0820_0000_0000_0121, Some("P0=CU_16,P12=CU_24,SCAN")),
            (0x0820_0000_0000_0003, Some("P0=CU_32,ROT")),
            (0x0810_0000_0000_0001, Some("16X16_BLOCK_U_INTERLEAVED")),
            (0x0a00_0000_0000_0102, Some("FBC,LAYOUT=SCATTER,OPTIONS=MEM_SAVING")),
            (0x0a00_0000_0000_0007, Some("FBC,LAYOUT=INVALID_LAYOUT,OPTIONS=0")),
            (0x0600_0000_0000_0002, Some("SUPER_TILED")),
            (0x0612_0000_0000_0004, Some("SPLIT_SUPER_TILED,TS=64B_2,COMP=DEC400")),
            (0x06f1_0000_0000_0009, Some("UNKNOWN,TS=64B_4,COMP=UNKNOWN")),
            (0x0c00_0000_0000_0002, Some("GPU_TILED_COMPRESSED")),
        ] {
            assert_eq!(modifier_name(modifier).as_deref(), name, "0x{modifier:016x}");
        }
    }

    #[test]
    fn formats_name_vendor_and_modifier() {
        for (format, modifier, expected) in [
            (0x3432_5241, 0, "0x34325241 = 'AR24'; 0x0000000000000000 = LINEAR"),
            (0x2020_3852, 0xff_ffff_ffff_ffff, "0x20203852 = 'R8  '; 0x00ffffffffffffff = INVALID"),
            (0x3432_5241, 1 << 56 | 2, "0x34325241 = 'AR24'; 0x0100000000000002 = INTEL_Y_TILED"),
            (
                0x0132_5241,
                1 << 56 | 0x99,
                "0x01325241 = 'AR2?'; 0x0100000000000099 = INTEL_UNKNOWN_MODIFIER",
            ),
            (0x3432_5241, 0x42 << 56, "0x34325241 = 'AR24'; 0x4200000000000000 = UNKNOWN"),
        ] {
            assert_eq!(format_and_modifier(format, modifier), expected);
        }
    }

    #[test]
    fn details_print_like_wayland_info() {
        let infos = Infos {
            globals: vec![
                Global { interface: "wl_shm".to_owned(), version: 2, name: 10 },
                Global { interface: "wp_presentation".to_owned(), version: 2, name: 7 },
            ],
            shm_formats: vec![(10, 0), (10, 1), (10, 0x3432_4752)],
            presentations: vec![(7, 1)],
            ..Infos::default()
        };
        let expected = "\
interface: 'wl_shm',                                     version:  2, name: 10
\tformats (fourcc):
\t0x34324752 = 'RG24'
\t         1 = 'XR24'
\t         0 = 'AR24'
interface: 'wp_presentation',                            version:  2, name:  7
\tpresentation clock id: 1 (CLOCK_MONOTONIC)
";
        assert_eq!(infos.to_string(), expected);
    }
}
