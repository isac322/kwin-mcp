//! Screenshot capture via KWin ScreenShot2, Spectacle, or the opt-in X11 mode.
//!
//! Every capture is bracketed by a topology observation immediately before and immediately after
//! the pixels are taken. Only an identical observation proves the mapping to logical coordinates
//! (see [`crate::topology`]); a changed one retries a single capture once, then fails, or reports
//! `unavailable` for the affected burst frame. Unchanged image dimensions are never treated as
//! proof of unchanged coordinates.

use std::cell::{Cell, OnceCell};
use std::collections::HashMap;
use std::env;
use std::f64::consts::PI;
use std::ffi::{c_int, c_long};
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, PipeWriter, Read, Seek, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;
use tokio::io::AsyncReadExt;
use tokio::net::unix::pipe;
use tokio::sync::oneshot;
use zbus::{Connection, Fd, Message, Variant};

use crate::bus::{Bus, BusError};
use crate::deps;
use crate::error::{Error, Result};
use crate::kwin::KWin;
use crate::models::{Frame, ImageMapping, Point, Rect};
use crate::process::{check_sleep, close_descriptors, os_error, temp_dir};
use crate::progress;
use crate::pyfmt::fmt_g;
use crate::session::{RunningInfo, runtime_dir};
use crate::supervisor::RUNTIME_DIR_VARIABLE;
use crate::topology::{
    self, FrameMapping, IntRect, Layout, OutputGeometry, Version, WorkspaceTopology,
};
use crate::x11;

/// Upper bound for a single ScreenShot2 capture. Generous for a real capture (tens of
/// milliseconds) yet short enough that the Spectacle fallback stays responsive when KWin never
/// answers.
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the pipe may stay open after KWin has answered.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const SPECTACLE_VERSION_TIMEOUT: Duration = Duration::from_secs(10);
const CHILD_POLL_INTERVAL: Duration = Duration::from_millis(10);

const TOPOLOGY_CHANGED: &str = "output topology changed while this frame was captured";

// ── Pixels ───────────────────────────────────────────────────────────────

/// 8-bit RGBA pixels with straight alpha and no row padding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
}

impl Image {
    fn transparent(width: usize, height: usize) -> Self {
        Self { width, height, data: vec![0; width * height * 4] }
    }

    pub fn size(&self) -> (i64, i64) {
        (self.width as i64, self.height as i64)
    }

    /// Copy out `rect`, which must lie inside the image.
    fn crop(&self, rect: IntRect) -> Self {
        let (x, y) = (rect.0 as usize, rect.1 as usize);
        let (width, height) = (rect.2 as usize, rect.3 as usize);
        let mut data = Vec::with_capacity(width * height * 4);
        for row in self.data.chunks_exact(self.width * 4).skip(y).take(height) {
            data.extend_from_slice(&row[x * 4..(x + width) * 4]);
        }
        Self { width, height, data }
    }

    /// Replace the pixels under `other`, placed at `(left, top)`; the rest of it is dropped.
    fn paste(&mut self, other: &Self, left: i64, top: i64) {
        let canvas = (0, 0, self.width as i64, self.height as i64);
        let placed = (left, top, other.width as i64, other.height as i64);
        let Some((x, y, width, height)) = topology::intersect(canvas, placed) else { return };
        let bytes = width as usize * 4;
        for row in 0..height {
            let from = ((y + row - top) as usize * other.width + (x - left) as usize) * 4;
            let to = ((y + row) as usize * self.width + x as usize) * 4;
            self.data[to..to + bytes].copy_from_slice(&other.data[from..from + bytes]);
        }
    }

    /// Make every pixel outside `rects` transparent black.
    fn clear_outside(&mut self, rects: &[IntRect]) {
        let width = self.width as i64;
        let mut spans = Vec::new();
        for (y, row) in self.data.chunks_exact_mut(self.width * 4).enumerate() {
            topology::row_gaps(rects, y as i64, (0, width), &mut spans, |start, end| {
                row[start as usize * 4..end as usize * 4].fill(0);
            });
        }
    }

    /// Pillow's `resize(size, LANCZOS)`: the same fixed-point filter on premultiplied pixels, so
    /// results are identical.
    fn resized(mut self, width: usize, height: usize) -> Self {
        for pixel in self.data.as_chunks_mut::<4>().0 {
            let alpha = u32::from(pixel[3]);
            for channel in &mut pixel[..3] {
                let product = u32::from(*channel) * alpha + 128;
                *channel = (((product >> 8) + product) >> 8) as u8;
            }
        }
        if width != self.width {
            self = self.resample_columns(width);
        }
        if height != self.height {
            self = self.resample_rows(height);
        }
        for pixel in self.data.as_chunks_mut::<4>().0 {
            let alpha = u32::from(pixel[3]);
            if alpha != 0 && alpha != 255 {
                for channel in &mut pixel[..3] {
                    *channel = (u32::from(*channel) * 255 / alpha).min(255) as u8;
                }
            }
        }
        self
    }

    fn resample_columns(&self, width: usize) -> Self {
        let kernels = lanczos_kernels(self.width, width);
        let mut data = Vec::with_capacity(width * self.height * 4);
        for row in self.data.chunks_exact(self.width * 4) {
            for (first, kernel) in &kernels {
                let mut sums = [HALF; 4];
                for (pixel, weight) in row[first * 4..].as_chunks::<4>().0.iter().zip(kernel) {
                    for (sum, channel) in sums.iter_mut().zip(pixel) {
                        *sum += i32::from(*channel) * weight;
                    }
                }
                data.extend(sums.map(from_fixed));
            }
        }
        Self { width, height: self.height, data }
    }

    fn resample_rows(&self, height: usize) -> Self {
        let stride = self.width * 4;
        let mut data = Vec::with_capacity(stride * height);
        let mut sums = vec![0; stride];
        for (first, kernel) in lanczos_kernels(self.height, height) {
            sums.fill(HALF);
            for (row, weight) in self.data[first * stride..].chunks_exact(stride).zip(kernel) {
                for (sum, channel) in sums.iter_mut().zip(row) {
                    *sum += i32::from(*channel) * weight;
                }
            }
            data.extend(sums.iter().map(|sum| from_fixed(*sum)));
        }
        Self { width: self.width, height, data }
    }
}

/// Pillow's fixed point: 8 bits of result and 2 bits of headroom for overshoot in an `i32`.
const PRECISION_BITS: u32 = 22;
const HALF: i32 = 1 << (PRECISION_BITS - 1);

fn from_fixed(sum: i32) -> u8 {
    (sum >> PRECISION_BITS).clamp(0, 255) as u8
}

/// For each output position, the first input position and the fixed-point weights from there on.
fn lanczos_kernels(input: usize, output: usize) -> Vec<(usize, Vec<i32>)> {
    let sinc = |x: f64| if x == 0.0 { 1.0 } else { (x * PI).sin() / (x * PI) };
    let lanczos = |x: f64| if (-3.0..3.0).contains(&x) { sinc(x) * sinc(x / 3.0) } else { 0.0 };
    let scale = input as f64 / output as f64;
    let filter_scale = scale.max(1.0);
    let support = 3.0 * filter_scale;
    (0..output)
        .map(|position| {
            let center = (position as f64 + 0.5) * scale;
            let first = (center - support + 0.5).max(0.0) as usize;
            let end = ((center + support + 0.5) as usize).min(input);
            let weights: Vec<f64> = (first..end)
                .map(|at| lanczos((at as f64 - center + 0.5) * (1.0 / filter_scale)))
                .collect();
            let total: f64 = weights.iter().sum();
            let kernel = weights
                .iter()
                .map(|weight| {
                    let fixed = weight / total * f64::from(1_i32 << PRECISION_BITS);
                    (fixed + 0.5_f64.copysign(fixed)) as i32
                })
                .collect();
            (first, kernel)
        })
        .collect()
}

// ── PNG files ────────────────────────────────────────────────────────────

fn png_error(path: &Path, error: impl std::fmt::Display) -> Error {
    Error::runtime(format!("{}: {error}", path.display()))
}

fn unwritable(path: &Path, error: &io::Error) -> Error {
    Error::Unwritable(os_error(error, path).to_string())
}

fn save_png(path: &Path, image: &Image) -> Result<()> {
    write_png(path, image).map_err(|error| unwritable(path, &error))
}

fn write_png(path: &Path, image: &Image) -> io::Result<()> {
    let mut file = BufWriter::new(File::create(path)?);
    let mut encoder = png::Encoder::new(&mut file, image.width as u32, image.height as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    // A client may send the file to its model, so half the size is worth the time.
    encoder.set_compression(png::Compression::Balanced);
    encoder
        .write_header()
        .and_then(|mut writer| {
            writer.write_image_data(&image.data)?;
            writer.finish()
        })
        .map_err(|error| match error {
            png::EncodingError::IoError(error) => error,
            other => io::Error::other(other),
        })?;
    file.flush()
}

fn load_png(path: &Path) -> Result<Image> {
    let mut decoder = png::Decoder::new(BufReader::new(File::open(path)?));
    decoder.set_transformations(
        png::Transformations::normalize_to_color8() | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().map_err(|error| png_error(path, error))?;
    let size = reader.output_buffer_size().ok_or_else(|| png_error(path, "image too large"))?;
    let mut data = vec![0; size];
    let info = reader.next_frame(&mut data).map_err(|error| png_error(path, error))?;
    data.truncate(info.buffer_size());
    // The transformations leave RGBA or gray with alpha.
    if info.color_type == png::ColorType::GrayscaleAlpha {
        data = data
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|&[gray, alpha]| [gray, gray, gray, alpha])
            .collect();
    }
    Ok(Image { width: info.width as usize, height: info.height as usize, data })
}

/// The pixel size in the PNG's header.
fn png_size(path: &Path) -> Result<(i64, i64)> {
    let mut decoder = png::Decoder::new(BufReader::new(File::open(path)?));
    let info = decoder.read_header_info().map_err(|error| png_error(path, error))?;
    Ok((info.width.into(), info.height.into()))
}

// ── Topology observations ────────────────────────────────────────────────

fn query_topology(dbus_address: &str) -> Result<WorkspaceTopology> {
    let reported = KWin::new(dbus_address)
        .outputs()
        .map_err(|error| Error::runtime(format!("KWin output topology unavailable: {error}")))?;
    let outputs = reported
        .screens
        .into_iter()
        .map(|screen| {
            let [x, y, width, height] = screen.geometry;
            OutputGeometry { name: screen.name, x, y, width, height, scale: screen.scale }
        })
        .collect();
    WorkspaceTopology::new(outputs, reported.virtual_rect)
}

/// Output topology plus the X window list; equal states imply equal mapping.
fn x11_state(dbus_address: &str, display: &str) -> Result<(WorkspaceTopology, Vec<IntRect>)> {
    let windows = x11::window_rects(display)?;
    Ok((query_topology(dbus_address)?, windows))
}

/// Run `capture` bracketed by `state` observations.
///
/// KWin scripting exposes no topology generation counter, so a frame is associated with its
/// capture-time layout only when the same state is observed immediately before the capture and
/// immediately after it returns. A changed state means the pixels may belong to either layout;
/// the capture is retried once, then reported unprovable rather than guessed.
fn capture_with_state<S: PartialEq, R>(
    mut state: impl FnMut() -> Result<S>,
    mut capture: impl FnMut(&S) -> Result<R>,
) -> Result<(S, R)> {
    for _ in 0..2 {
        let before = state()?;
        let result = capture(&before)?;
        if state()? == before {
            return Ok((before, result));
        }
    }
    Err(Error::runtime(
        "KWin output topology changed during capture; coordinate mapping cannot be proven",
    ))
}

/// Capture one burst frame and the state it provably belongs to, or why there is none.
///
/// Observation errors are metadata failures: the pixels are kept and the requested timing stands.
/// Errors from `capture` itself are real backend failures and propagate. `capture` receives the
/// state observed just before it, or `None` when that observation failed.
fn observe_frame<S: PartialEq, R>(
    mut state: impl FnMut() -> Result<S>,
    capture: impl FnOnce(Option<&S>) -> Result<R>,
    changed: &str,
) -> Result<(R, Result<S, String>)> {
    let before = match state() {
        Ok(before) => before,
        Err(error) => return Ok((capture(None)?, Err(error.to_string()))),
    };
    let result = capture(Some(&before))?;
    let proof = match state() {
        Ok(after) if after == before => Ok(before),
        Ok(_) => Err(changed.to_owned()),
        Err(error) => Err(error.to_string()),
    };
    Ok((result, proof))
}

/// Scale each placement into a transparent logical canvas and clear what no output covers:
/// upstream-clipped outputs, gaps between outputs and uninitialized compositor canvas.
fn normalize(
    image: &Image,
    backend: &'static str,
    layout: &Layout,
    topology: &WorkspaceTopology,
) -> (Image, FrameMapping) {
    let (mapping, mut covered) = topology::map_extents(backend, topology, layout);
    let (vx, vy, vw, vh) = topology.virtual_rect;
    let mut canvas = Image::transparent(vw as usize, vh as usize);
    for placement in &layout.placements {
        let (lx, ly, lw, lh) = placement.logical;
        let (vx, vy) = (vx as f64, vy as f64);
        let (left, top) = (topology::round(lx - vx), topology::round(ly - vy));
        let width = topology::round(lx + lw - vx) - left;
        let height = topology::round(ly + lh - vy) - top;
        if width <= 0 || height <= 0 {
            continue;
        }
        let mut region = image.crop(placement.source);
        if let Some(drawn) = &placement.drawn {
            region.clear_outside(drawn);
        }
        if region.size() != (width, height) {
            region = region.resized(width as usize, height as usize);
        }
        canvas.paste(&region, left, top);
    }
    for rect in &mut covered {
        rect.0 -= vx;
        rect.1 -= vy;
    }
    canvas.clear_outside(&covered);
    (canvas, mapping)
}

fn unproven(reason: String) -> Error {
    Error::runtime(format!("{reason}; coordinate mapping cannot be proven"))
}

// ── Cropping and downscaling ─────────────────────────────────────────────

/// Crop a saved capture to a logical region and bound its long edge, in place.
///
/// `region` is in global logical coordinates; the part inside the captured workspace is kept, and
/// a region outside it or an unproven mapping is an error. `max_edge` downscales so the longer
/// side is at most this many pixels; `0` keeps full resolution. An image that already fits is
/// left as saved. Returns the mapping of the rewritten file.
pub fn reframe(
    path: &Path,
    mapping: &FrameMapping,
    region: Option<Rect>,
    max_edge: i64,
) -> Result<FrameMapping> {
    if region.is_none() {
        let (width, height) = if max_edge > 0 { png_size(path)? } else { (0, 0) };
        if width.max(height) <= max_edge.max(0) {
            return Ok(mapping.clone());
        }
    }
    let mut image = load_png(path)?;
    let mut mapping = mapping.clone();
    if let Some(region) = region {
        image = crop_to_region(&image, &mut mapping, region)?;
    }
    let (width, height) = image.size();
    let longest = width.max(height);
    if 0 < max_edge && max_edge < longest {
        let factor = max_edge as f64 / longest as f64;
        let scaled = |edge: i64| topology::round(edge as f64 * factor).max(1);
        let size = (scaled(width), scaled(height));
        image = image.resized(size.0 as usize, size.1 as usize);
        if !mapping.captured.is_empty() {
            clear_uncaptured(&mut image, &mapping, (width, height));
        }
        mapping.image = Some(size);
    }
    // Write beside the target and rename, so a failed save never leaves a truncated PNG under the
    // reported path.
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let partial = path.with_file_name(format!(".{name}.partial"));
    let saved = save_png(&partial, &image).and_then(|()| Ok(fs::rename(&partial, path)?));
    if let Err(error) = saved {
        // The save error is the one to report, whether or not there is a file to remove.
        let _ = fs::remove_file(&partial);
        return Err(error);
    }
    Ok(mapping)
}

fn crop_to_region(image: &Image, mapping: &mut FrameMapping, region: Rect) -> Result<Image> {
    let (Some((ox, oy)), Some((vw, vh))) = (mapping.origin, mapping.size) else {
        return Err(Error::runtime(format!("Cannot crop to a region: {}", mapping.describe())));
    };
    let (iw, ih) = image.size();
    if (iw, ih) != (vw, vh) {
        return Err(Error::runtime(format!(
            "Cannot crop to a region: image is ({iw}, {ih}), mapping is ({vw}, {vh})"
        )));
    }
    let Rect { x, y, width, height } = region;
    let crop = topology::intersect((ox, oy, vw, vh), (x, y, width, height)).ok_or_else(|| {
        Error::invalid(format!(
            "Region ({x}, {y}, {width}x{height}) is outside the captured workspace \
             ({ox}, {oy}, {vw}x{vh})"
        ))
    })?;
    mapping.origin = Some((crop.0, crop.1));
    mapping.size = Some((crop.2, crop.3));
    mapping.captured =
        mapping.captured.iter().filter_map(|piece| topology::intersect(crop, *piece)).collect();
    Ok(image.crop((crop.0 - ox, crop.1 - oy, crop.2, crop.3)))
}

/// Clear every downscaled pixel whose source center lies outside `mapping.captured`.
///
/// Lanczos taps reach past a captured edge, so resampling leaks partial alpha (and color) into
/// pixels the mapping reports as transparent. Output pixel `px` is centered on source pixel-index
/// `(px + 0.5) * fx - 0.5`; it is kept iff that center falls in a captured span
/// `[x - ox, x - ox + w)`, i.e. `ceil((x - ox + 0.5) / fx - 0.5) <= px <
/// ceil((x + w - ox + 0.5) / fx - 0.5)`.
fn clear_uncaptured(image: &mut Image, mapping: &FrameMapping, logical: (i64, i64)) {
    let (ox, oy) = mapping.origin.unwrap_or_default();
    let fx = logical.0 as f64 / image.width as f64;
    let fy = logical.1 as f64 / image.height as f64;
    let first = |edge: i64, factor: f64| ((edge as f64 + 0.5) / factor - 0.5).ceil() as i64;
    let kept: Vec<IntRect> = mapping
        .captured
        .iter()
        .map(|&(x, y, width, height)| {
            let (left, top) = (first(x - ox, fx), first(y - oy, fy));
            let right = first(x + width - ox, fx);
            let bottom = first(y + height - oy, fy);
            (left, top, right - left, bottom - top)
        })
        .collect();
    image.clear_outside(&kept);
}

// ── Public capture entry points ──────────────────────────────────────────

/// What every backend needs to know about the session.
#[derive(Clone, Copy)]
struct Target<'a> {
    dbus_address: &'a str,
    wayland_socket: &'a str,
    include_cursor: bool,
}

impl<'a> Target<'a> {
    fn new(info: &'a RunningInfo, include_cursor: bool) -> Self {
        Self {
            dbus_address: &info.dbus_address,
            wayland_socket: &info.wayland_socket,
            include_cursor,
        }
    }
}

/// Capture the whole logical workspace into the session's screenshot directory.
pub fn capture_screenshot(
    info: &RunningInfo,
    include_cursor: bool,
) -> Result<(PathBuf, FrameMapping)> {
    let target = Target::new(info, include_cursor);
    let stem = format!("screenshot_{}", timestamp()?);
    publish_capture(&info.screenshot_dir, &stem, |path| {
        run_chain(
            "Screenshot capture",
            x11_display(),
            |display| capture_x11(target, display, path),
            || capture_screenshot2(target, path),
            || capture_spectacle(target, path),
        )
    })
}

/// Capture logical-space screenshots at delays (ms, measured from this call) after an action.
///
/// Negative delays count as 0; delays are sorted and duplicates are kept, so every requested
/// delay yields one frame. Frames are never recaptured, and a frame whose surroundings changed
/// reports `unavailable` rather than a guessed mapping. Once all are captured, each one is
/// reframed like [`reframe`] does, and only then are they published, so a failure leaves no file.
pub fn capture_frame_burst(
    info: &RunningInfo,
    delays_ms: &[i64],
    include_cursor: bool,
    region: Option<Rect>,
    max_edge: i64,
) -> Result<Vec<(i64, PathBuf, FrameMapping)>> {
    if delays_ms.is_empty() {
        return Ok(Vec::new());
    }
    let start = Instant::now();
    let target = Target::new(info, include_cursor);
    let mut delays: Vec<i64> = delays_ms.iter().map(|delay| (*delay).max(0)).collect();
    delays.sort_unstable();
    check_sleep(Duration::from_millis(delays[delays.len() - 1].unsigned_abs()))?;

    // One counter across backend fallbacks keeps reported progress increasing.
    let saved = Cell::new(0_usize);
    let on_frame = |index: usize, delay_ms: i64| {
        saved.set(saved.get() + 1);
        progress::report(
            saved.get() as f64,
            Some(saved.get().max(delays.len()) as f64),
            Some(&format!("Frame {}/{} at {delay_ms}ms", index + 1, delays.len())),
        );
    };
    publish_burst(&info.screenshot_dir, &delays, region, max_edge, |root| {
        // Each backend attempt writes into its own directory, so none sees another's files.
        run_chain(
            "Frame burst capture",
            x11_display(),
            |display| {
                take_frames(&root.join("x11"), &delays, start, &on_frame, |path| {
                    x11_frame(target, display, path)
                })
            },
            || {
                // One D-Bus connection serves every frame.
                let bus = connect(target)?;
                take_frames(&root.join("screenshot2"), &delays, Instant::now(), &on_frame, |path| {
                    screenshot2_frame(&bus, target, path)
                })
            },
            || {
                let spectacle = Spectacle::new(target)?;
                take_frames(&root.join("spectacle"), &delays, Instant::now(), &on_frame, |path| {
                    spectacle_frame(&spectacle, path)
                })
            },
        )
    })
}

/// Describe a saved capture as a tool result. The pixel size is read from the PNG as saved, after
/// any reframe; the image-to-logical mapping is stated only when the capture proved it.
pub fn to_frame(path: &Path, mapping: &FrameMapping, delay_ms: Option<i64>) -> Result<Frame> {
    let (width, height) = png_size(path)?;
    let image_mapping = mapping.origin.zip(mapping.size).map(|((x, y), size)| ImageMapping {
        scale: width as f64 / size.0 as f64,
        origin: Point { x, y },
    });
    let kilobytes = fs::metadata(path)?.len() as f64 / 1024.0;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    Ok(Frame {
        delay_ms,
        path: path.to_string_lossy().into_owned(),
        uri: format!("kwin://screenshots/{name}"),
        width,
        height,
        size_kb: (kilobytes * 10.0).round_ties_even() / 10.0,
        mapping: image_mapping,
        coverage: mapping.coverage,
        coordinate_space: mapping.describe(),
    })
}

/// Map a global logical point to the X root pixel showing it.
///
/// Mirrors the EIS pointer onto the X display that X11 screenshots capture. The topology is read
/// fresh on each call so output changes are never applied with stale geometry; an unmappable
/// point is an error instead of a guess.
pub fn x11_physical_point(dbus_address: &str, display: &str, x: i64, y: i64) -> Result<(i64, i64)> {
    let (topology, windows) = x11_state(dbus_address, display)?;
    let root_size = x11::root_size(display)?;
    let layout = topology::x11_layout(root_size, &topology, &windows).ok_or_else(|| {
        Error::runtime(
            "cannot map logical pointer position to X11: KWin output windows were not found \
             unambiguously (rotated or ambiguous outputs are unsupported)",
        )
    })?;
    topology::x11_pixel(&layout, x, y).ok_or_else(|| {
        Error::runtime(format!("logical point ({x}, {y}) is outside every KWin output"))
    })
}

// ── Backend chain and publishing ─────────────────────────────────────────

/// The X display to capture from: `None` unless the X11 mode is enabled, empty when it is but
/// there is no `DISPLAY`.
fn x11_display() -> Option<String> {
    (env::var_os("AGENT_KWIN_X11_SCREENSHOT")? == "1")
        .then(|| env::var("DISPLAY").unwrap_or_default())
}

/// The first success of X11 (only when enabled), ScreenShot2 and Spectacle. An image that cannot
/// be written ends the chain: the next backend could not write its own either.
fn run_chain<T>(
    what: &str,
    display: Option<String>,
    via_x11: impl FnOnce(&str) -> Result<T>,
    via_screenshot2: impl FnOnce() -> Result<T>,
    via_spectacle: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let x11_error = match display.as_deref() {
        None => None,
        Some("") => Some(Error::runtime("X11/scrot fallback requires DISPLAY")),
        Some(display) => match via_x11(display) {
            Ok(captured) => return Ok(captured),
            Err(error @ Error::Unwritable(_)) => return Err(error),
            Err(error) => Some(error),
        },
    };
    let screenshot2_error = match via_screenshot2() {
        Ok(captured) => return Ok(captured),
        Err(error @ Error::Unwritable(_)) => return Err(error),
        Err(error) => error,
    };
    let spectacle_error = match via_spectacle() {
        Ok(captured) => return Ok(captured),
        Err(error @ Error::Unwritable(_)) => return Err(error),
        Err(error) => error,
    };
    let x11 = x11_error.map(|error| format!("X11/scrot ({error}); ")).unwrap_or_default();
    Err(Error::runtime(format!(
        "{what} failed: {x11}ScreenShot2 ({screenshot2_error}); Spectacle ({spectacle_error})"
    )))
}

/// Local time as `YYYYmmdd_HHMMSS`.
fn timestamp() -> Result<String> {
    /// `struct tm`: its first nine `int` fields, then room for `tm_gmtoff` and `tm_zone`.
    #[repr(C, align(8))]
    struct Tm([c_int; 14]);

    unsafe extern "C" {
        fn localtime_r(time: *const c_long, result: *mut Tm) -> *mut Tm;
    }

    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(io::Error::other)?;
    let now = now.as_secs() as c_long;
    let mut tm = Tm([0; 14]);
    // SAFETY: both pointers are valid for the call, `Tm` has at least the size and alignment of
    // the C library's `struct tm`, and `time_t` is a C long on Linux.
    if unsafe { localtime_r(&raw const now, &raw mut tm) }.is_null() {
        return Err(io::Error::last_os_error().into());
    }
    let [second, minute, hour, day, month, year, ..] = tm.0;
    Ok(format!("{:04}{:02}{day:02}_{hour:02}{minute:02}{second:02}", year + 1900, month + 1))
}

/// A private directory beside the published files, removed with its contents when dropped.
fn private_dir(directory: &Path) -> Result<tempfile::TempDir> {
    fs::create_dir_all(directory)?;
    Ok(tempfile::Builder::new().prefix(".capture-").tempdir_in(directory)?)
}

/// Let `capture` write a private file and publish it only once it is finished. A failed capture
/// therefore never touches a public file, and a name taken by another caller in the meantime is
/// never overwritten or deleted.
fn publish_capture(
    directory: &Path,
    stem: &str,
    capture: impl FnOnce(&Path) -> Result<FrameMapping>,
) -> Result<(PathBuf, FrameMapping)> {
    let private = private_dir(directory)?;
    let path = private.path().join("capture.png");
    let mapping = capture(&path)?;
    Ok((publish(&path, directory, stem)?, mapping))
}

/// Let `capture` write private frames, one per delay, then reframe and publish all of them.
fn publish_burst(
    directory: &Path,
    delays: &[i64],
    region: Option<Rect>,
    max_edge: i64,
    capture: impl FnOnce(&Path) -> Result<Vec<(PathBuf, FrameMapping)>>,
) -> Result<Vec<(i64, PathBuf, FrameMapping)>> {
    // One timestamp per burst; `publish` adds a suffix when a name is taken, so no frame path is
    // ever reused and earlier frames keep their pixels.
    let stamp = timestamp()?;
    let private = private_dir(directory)?;
    let mut frames = capture(private.path())?;
    // Outside the backend chain: a frame that cannot be reframed fails the burst instead of
    // recapturing it with another backend.
    for (path, mapping) in &mut frames {
        *mapping = reframe(path, mapping, region, max_edge)?;
    }
    delays
        .iter()
        .zip(frames)
        .enumerate()
        .map(|(index, (&delay_ms, (path, mapping)))| {
            let stem = format!("frame_{stamp}_{index:03}_{delay_ms}ms");
            Ok((delay_ms, publish(&path, directory, &stem)?, mapping))
        })
        .collect()
}

/// Link `private` to `stem.png` in `directory`, or `stem_N.png` if taken.
///
/// Names carry the second of the capture, so two captures in one second would otherwise share a
/// file. A hard link fails instead of replacing an existing name, so claiming a name and writing
/// it are one atomic step.
fn publish(private: &Path, directory: &Path, stem: &str) -> Result<PathBuf> {
    let mut path = directory.join(format!("{stem}.png"));
    for suffix in 1.. {
        match fs::hard_link(private, &path) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                path = directory.join(format!("{stem}_{suffix}.png"));
            }
            linked => {
                linked?;
                break;
            }
        }
    }
    Ok(path)
}

/// Capture one frame per delay into the new directory `directory`.
fn take_frames(
    directory: &Path,
    delays: &[i64],
    start: Instant,
    on_frame: &dyn Fn(usize, i64),
    mut capture: impl FnMut(&Path) -> Result<FrameMapping>,
) -> Result<Vec<(PathBuf, FrameMapping)>> {
    fs::create_dir(directory).map_err(|error| unwritable(directory, &error))?;
    let mut frames = Vec::with_capacity(delays.len());
    for (index, &delay_ms) in delays.iter().enumerate() {
        let delay = Duration::from_millis(delay_ms.unsigned_abs());
        thread::sleep(delay.saturating_sub(start.elapsed()));
        let path = directory.join(format!("frame_{index:03}.png"));
        let mapping = capture(&path)?;
        frames.push((path, mapping));
        on_frame(index, delay_ms);
    }
    Ok(frames)
}

// ── ScreenShot2 ──────────────────────────────────────────────────────────

/// A frame as KWin streams it.
struct RawFrame {
    data: Vec<u8>,
    width: i64,
    height: i64,
    stride: i64,
    /// A `QImage::Format` value.
    format: i64,
    scale: f64,
}

impl RawFrame {
    /// `CaptureWorkspace` is logical when KWin reports scale 1 and the virtual size.
    fn mapping(&self, topology: &WorkspaceTopology) -> Result<FrameMapping, String> {
        let (vx, vy, vw, vh) = topology.virtual_rect;
        let close = |actual: i64, expected: i64| actual.abs_diff(expected) <= 2;
        if (self.scale - 1.0).abs() > 1e-6 || !close(self.width, vw) || !close(self.height, vh) {
            return Err(format!(
                "ScreenShot2 returned {}x{} at scale {}, not KWin's logical workspace \
                 {vw}x{vh}+{vx}+{vy}",
                self.width,
                self.height,
                fmt_g(self.scale)
            ));
        }
        Ok(FrameMapping::full("screenshot2", (vx, vy, self.width, self.height)))
    }

    /// Convert to RGBA, reusing the frame's buffer.
    fn into_image(self) -> Result<Image> {
        // The *32 formats are little-endian integers, in memory B,G,R,A; RGBX8888 is byte-ordered.
        let (blue_first, opaque) = match self.format {
            4 => (true, true),      // RGB32: the fourth byte is padding
            5 | 6 => (true, false), // ARGB32, ARGB32_Premultiplied
            16 => (false, true),    // RGBX8888, from newer KWin's workspace capture
            format => {
                return Err(Error::runtime(format!(
                    "KWin ScreenShot2 returned unsupported image format {format}"
                )));
            }
        };
        let malformed = |detail: &str| {
            Error::runtime(format!("KWin ScreenShot2 returned malformed image data: {detail}"))
        };
        let positive = |value: i64| usize::try_from(value).ok().filter(|value| *value > 0);
        let (Some(width), Some(height), Some(stride)) =
            (positive(self.width), positive(self.height), positive(self.stride))
        else {
            return Err(malformed("cannot decode image data"));
        };
        let row = width * 4;
        if stride < row {
            return Err(malformed("cannot decode image data"));
        }
        let mut data = self.data;
        if data.len() < stride * (height - 1) + row {
            return Err(malformed("not enough image data"));
        }
        if stride != row {
            for y in 1..height {
                data.copy_within(y * stride..y * stride + row, y * row);
            }
        }
        data.truncate(row * height);
        for pixel in data.as_chunks_mut::<4>().0 {
            if blue_first {
                pixel.swap(0, 2);
            }
            if opaque {
                pixel[3] = 255;
            }
        }
        Ok(Image { width, height, data })
    }
}

fn connect(target: Target) -> Result<Bus> {
    Bus::connect(target.dbus_address, CAPTURE_TIMEOUT)
        .map_err(|error| Error::runtime(error.to_string()))
}

/// Capture via KWin ScreenShot2 `CaptureWorkspace`, without the process spawn of Spectacle.
///
/// Requires `KWIN_SCREENSHOT_NO_PERMISSION_CHECKS=1` in the KWin process, which isolated sessions
/// set.
fn capture_screenshot2(target: Target, path: &Path) -> Result<FrameMapping> {
    let bus = connect(target)?;
    let (topology, frame) = capture_with_state(
        || query_topology(target.dbus_address),
        |_| capture_raw_frame(&bus, target.include_cursor),
    )?;
    // The topology was stable across the capture, so a size or scale disagreement means KWin did
    // not return the logical workspace.
    let mapping = frame.mapping(&topology).map_err(unproven)?;
    let mut image = frame.into_image()?;
    // The workspace's bounding rectangle can include gaps between outputs of different sizes.
    // Those pixels must be transparent whatever the raw format's padding byte holds.
    image.clear_outside(&topology.output_pixels());
    save_png(path, &image)?;
    Ok(mapping)
}

fn screenshot2_frame(bus: &Bus, target: Target, path: &Path) -> Result<FrameMapping> {
    let (frame, proof) = observe_frame(
        || query_topology(target.dbus_address),
        |_| capture_raw_frame(bus, target.include_cursor),
        TOPOLOGY_CHANGED,
    )?;
    let proof = proof.and_then(|topology| Ok((frame.mapping(&topology)?, topology)));
    let mut image = frame.into_image()?;
    let mapping = match proof {
        Ok((mapping, topology)) => {
            image.clear_outside(&topology.output_pixels());
            mapping
        }
        Err(reason) => FrameMapping::unavailable("screenshot2", reason),
    };
    save_png(path, &image)?;
    Ok(mapping)
}

fn capture_raw_frame(bus: &Bus, include_cursor: bool) -> Result<RawFrame> {
    let (reply, data) = bus
        .block_on(
            CAPTURE_TIMEOUT + DRAIN_TIMEOUT,
            exchange_raw_frame(bus.connection(), include_cursor),
        )
        .map_err(|error| Error::runtime(error.to_string()))?;
    if data.is_empty() {
        return Err(Error::runtime("KWin ScreenShot2 returned no data"));
    }
    let malformed = |detail: String| {
        Error::runtime(format!("KWin ScreenShot2 returned malformed metadata: {detail}"))
    };
    let body = reply.body();
    let results: HashMap<&str, Variant<'_>> =
        body.deserialize().map_err(|error| malformed(error.to_string()))?;
    let number = |key: &str| {
        results
            .get(key)
            .map(|value| as_f64(value).ok_or_else(|| malformed(format!("'{key}' is {value:?}"))))
            .transpose()
    };
    let required = |key: &str| number(key)?.ok_or_else(|| malformed(format!("'{key}'")));
    Ok(RawFrame {
        width: required("width")? as i64,
        height: required("height")? as i64,
        stride: required("stride")? as i64,
        format: number("format")?.unwrap_or(6.0) as i64,
        scale: number("scale")?.unwrap_or(1.0),
        data,
    })
}

fn as_f64(value: &Variant<'_>) -> Option<f64> {
    match value {
        Variant::I32(value) => Some(f64::from(*value)),
        Variant::U32(value) => Some(f64::from(*value)),
        Variant::I64(value) => Some(*value as f64),
        Variant::U64(value) => Some(*value as f64),
        Variant::F64(value) => Some(*value),
        _ => None,
    }
}

/// Ask KWin for the workspace and collect the pixels it streams.
///
/// A frame is far larger than the pipe buffer and KWin may write it before it answers, so the
/// pipe is drained while the call is in flight. The call has its own timeout: a compositor that
/// never answers (KWin on a headless virtual backend does exactly that) must leave the caller
/// time for Spectacle.
async fn exchange_raw_frame(
    connection: &Connection,
    include_cursor: bool,
) -> Result<(Message, Vec<u8>), BusError> {
    let pipe_error =
        |error: io::Error| BusError::Local(format!("KWin ScreenShot2 pipe read failed: {error}"));
    let (reader, writer) = io::pipe().map_err(pipe_error)?;
    let mut receiver = pipe::Receiver::from_owned_fd(reader.into()).map_err(pipe_error)?;
    let (stop, mut stopped) = oneshot::channel::<()>();
    let mut drain = tokio::spawn(async move {
        let mut data = Vec::new();
        loop {
            tokio::select! {
                biased;
                // Also when the call failed and dropped the sender.
                _ = &mut stopped => return Ok(data),
                length = receiver.read_buf(&mut data) => if length? == 0 {
                    return Ok(data);
                },
            }
        }
    });
    let reply = request_workspace(connection, include_cursor, writer).await?;
    let drained = match tokio::time::timeout(DRAIN_TIMEOUT, &mut drain).await {
        Ok(drained) => drained,
        // Another process holds the pipe open. What arrived may still be the whole frame, which
        // the decoder checks.
        Err(_) => {
            drop(stop);
            drain.await
        }
    };
    let data = drained.map_err(|error| pipe_error(error.into()))?.map_err(pipe_error)?;
    Ok((reply, data))
}

/// `writer` is closed on return, so that the pipe ends once KWin has closed its copy.
async fn request_workspace(
    connection: &Connection,
    include_cursor: bool,
    writer: PipeWriter,
) -> Result<Message, BusError> {
    // Without native-resolution, CaptureWorkspace renders the virtual screen geometry at scale 1:
    // every pixel is one logical unit, origin included.
    let options = HashMap::from([("include-cursor", Variant::from(include_cursor))]);
    let body = (options, Fd::from(&writer));
    let call = connection.call_method(
        Some("org.kde.KWin"),
        "/org/kde/KWin/ScreenShot2",
        Some("org.kde.KWin.ScreenShot2"),
        "CaptureWorkspace",
        &body,
    );
    let reply = tokio::time::timeout(CAPTURE_TIMEOUT, call)
        .await
        .map_err(|_| BusError::Timeout(CAPTURE_TIMEOUT))?;
    Ok(reply?)
}

// ── Spectacle ────────────────────────────────────────────────────────────

struct Spectacle<'a> {
    program: PathBuf,
    target: Target<'a>,
    /// Probed at most once, and only for a layout that depends on it.
    version: OnceCell<Option<Version>>,
}

impl<'a> Spectacle<'a> {
    fn new(target: Target<'a>) -> Result<Self> {
        Ok(Self { program: deps::require("spectacle")?, target, version: OnceCell::new() })
    }

    /// The installed version, or `None` if unknown.
    fn version(&self) -> Option<Version> {
        *self.version.get_or_init(|| {
            // The offscreen Qt platform keeps the probe away from the session's compositor.
            let mut command = Command::new(&self.program);
            command
                .arg("--version")
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY")
                .env("QT_QPA_PLATFORM", "offscreen");
            let finished = run_bounded(&mut command, SPECTACLE_VERSION_TIMEOUT).ok()?;
            finished.status?;
            parse_spectacle_version(&finished.stdout)
        })
    }

    /// Write the workspace to `path`, unless `observed` is a layout Spectacle cannot compose.
    ///
    /// `observed` is the topology read immediately before this attempt; the guard and the
    /// deadline are both sized from it. Without one the guard is skipped.
    fn capture(&self, observed: Option<&WorkspaceTopology>, path: &Path) -> Result<()> {
        if let Some(topology) = observed {
            topology::require_spectacle_can_compose(topology, || self.version())?;
        }
        // A retry must not mistake the previous attempt's image for its own.
        if path.exists() {
            fs::remove_file(path)?;
        }
        let timeout_s = topology::spectacle_deadline_s(observed);
        let mut command = Command::new(&self.program);
        command.args(["-b", "-f", "-n", "-o"]).arg(path);
        if self.target.include_cursor {
            command.arg("-p");
        }
        if !self.target.dbus_address.is_empty() {
            command.env("DBUS_SESSION_BUS_ADDRESS", self.target.dbus_address);
        }
        if !self.target.wayland_socket.is_empty() {
            command.env("WAYLAND_DISPLAY", self.target.wayland_socket);
        }
        // Without DISPLAY it cannot reach the host's X server. WAYLAND_SOCKET, a descriptor of
        // this process, would win over WAYLAND_DISPLAY.
        command
            .env("QT_QPA_PLATFORM", "wayland")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_SOCKET")
            .env(RUNTIME_DIR_VARIABLE, runtime_dir(env::var_os(RUNTIME_DIR_VARIABLE)));

        let finished = run_bounded(&mut command, Duration::from_secs_f64(timeout_s))?;
        let stderr = finished.stderr.trim();
        let detail = if stderr.is_empty() { String::new() } else { format!(": {stderr}") };
        let Some(status) = finished.status else {
            return Err(Error::runtime(format!(
                "spectacle timed out after {}s{detail}",
                fmt_g(timeout_s)
            )));
        };
        if !status.success() {
            // A death by signal is a negative exit status.
            let code = status.code().or_else(|| status.signal().map(|signal| -signal));
            return Err(Error::runtime(format!(
                "spectacle failed (exit {}): {}",
                code.unwrap_or_default(),
                finished.stderr
            )));
        }
        // Spectacle 6.3 exits 0 without writing when its own ScreenShot2 request fails (e.g. KWin
        // missing its 4 s reply window); the reason is on stderr.
        if !fs::metadata(path).is_ok_and(|meta| meta.len() > 0) {
            return Err(Error::runtime(format!("spectacle produced no output{detail}")));
        }
        Ok(())
    }
}

fn parse_spectacle_version(text: &str) -> Option<Version> {
    let pattern = Regex::new(r"\bspectacle\s+(\d+)\.(\d+)\.(\d+)").ok()?;
    let (_, [major, minor, patch]) = pattern.captures(text)?.extract();
    Some((major.parse().ok()?, minor.parse().ok()?, patch.parse().ok()?))
}

fn capture_spectacle(target: Target, path: &Path) -> Result<FrameMapping> {
    let spectacle = Spectacle::new(target)?;
    let (topology, ()) = capture_with_state(
        || query_topology(target.dbus_address),
        |before| spectacle.capture(Some(before), path),
    )?;
    normalize_spectacle(path, &topology)?.map_err(unproven)
}

fn spectacle_frame(spectacle: &Spectacle, path: &Path) -> Result<FrameMapping> {
    let ((), proof) = observe_frame(
        || query_topology(spectacle.target.dbus_address),
        |before| spectacle.capture(before, path),
        TOPOLOGY_CHANGED,
    )?;
    let mapping = match proof {
        Ok(topology) => normalize_spectacle(path, &topology)?,
        Err(reason) => Err(reason),
    };
    Ok(mapping.unwrap_or_else(|reason| FrameMapping::unavailable("spectacle", reason)))
}

/// Rewrite Spectacle's image in logical space; the inner error says why it has no mapping.
fn normalize_spectacle(
    path: &Path,
    topology: &WorkspaceTopology,
) -> Result<Result<FrameMapping, String>> {
    let size = png_size(path)?;
    let Some(layout) = topology::spectacle_layout(size, topology) else {
        return Ok(Err(topology::spectacle_mismatch(size, topology)));
    };
    let (image, mapping) = normalize(&load_png(path)?, "spectacle", &layout, topology);
    save_png(path, &image)?;
    Ok(Ok(mapping))
}

struct Finished {
    /// `None` when the process was killed at the deadline.
    status: Option<ExitStatus>,
    stdout: String,
    stderr: String,
}

/// Run a program to its end or to the deadline. Its output goes to unnamed files, which unlike
/// pipes never fill up and are not held open by a leftover grandchild.
fn run_bounded(command: &mut Command, timeout: Duration) -> Result<Finished> {
    let mut stdout = tempfile::tempfile_in(temp_dir()?)?;
    let mut stderr = tempfile::tempfile_in(temp_dir()?)?;
    command.stdin(Stdio::null()).stdout(stdout.try_clone()?).stderr(stderr.try_clone()?);
    let mut child = close_descriptors(command).spawn()?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            break None;
        }
        thread::sleep(CHILD_POLL_INTERVAL);
    };
    Ok(Finished { status, stdout: read_back(&mut stdout)?, stderr: read_back(&mut stderr)? })
}

fn read_back(file: &mut File) -> io::Result<String> {
    let mut bytes = Vec::new();
    file.rewind()?;
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

// ── X11 mode ─────────────────────────────────────────────────────────────

fn capture_x11(target: Target, display: &str, path: &Path) -> Result<FrameMapping> {
    let ((topology, windows), image) = capture_with_state(
        || x11_state(target.dbus_address, display),
        |_| x11::capture_root(display, target.include_cursor),
    )?;
    let (image, mapping) = normalize_x11(&image, &topology, &windows).map_err(unproven)?;
    save_png(path, &image)?;
    Ok(mapping)
}

fn x11_frame(target: Target, display: &str, path: &Path) -> Result<FrameMapping> {
    let (image, proof) = observe_frame(
        || x11_state(target.dbus_address, display),
        |_| x11::capture_root(display, target.include_cursor),
        "output topology or windows changed while this frame was captured",
    )?;
    let normalized =
        proof.and_then(|(topology, windows)| normalize_x11(&image, &topology, &windows));
    match normalized {
        Ok((image, mapping)) => {
            save_png(path, &image)?;
            Ok(mapping)
        }
        Err(reason) => {
            save_png(path, &image)?;
            Ok(FrameMapping::unavailable("x11-scrot", reason))
        }
    }
}

fn normalize_x11(
    image: &Image,
    topology: &WorkspaceTopology,
    windows: &[IntRect],
) -> Result<(Image, FrameMapping), String> {
    let layout = topology::x11_layout(image.size(), topology, windows)
        .ok_or_else(|| topology::x11_mismatch(image.size(), topology))?;
    Ok(normalize(image, "x11-scrot", &layout, topology))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Coverage;

    const MARKER: [u8; 4] = [255, 0, 0, 255];
    const BACKGROUND: [u8; 4] = [0, 0, 64, 255];
    const CLEAR: [u8; 4] = [0; 4];

    fn solid(width: usize, height: usize, color: [u8; 4]) -> Image {
        Image { width, height, data: color.repeat(width * height) }
    }

    /// A background with a solid marker at `rect`.
    fn marked(size: (usize, usize), rect: IntRect) -> Image {
        let mut image = solid(size.0, size.1, BACKGROUND);
        image.paste(&solid(rect.2 as usize, rect.3 as usize, MARKER), rect.0, rect.1);
        image
    }

    fn pixel(image: &Image, x: usize, y: usize) -> [u8; 4] {
        let at = (y * image.width + x) * 4;
        image.data[at..at + 4].try_into().unwrap()
    }

    fn mapping(rect: IntRect, captured: &[IntRect]) -> FrameMapping {
        let mut mapping = FrameMapping::full("screenshot2", rect);
        if !captured.is_empty() {
            mapping.coverage = Coverage::Partial;
            mapping.captured = captured.to_vec();
        }
        mapping
    }

    fn saved(image: &Image) -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("screenshot.png");
        save_png(&path, image).unwrap();
        (directory, path)
    }

    #[test]
    fn a_grayscale_png_is_read_as_rgba() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("gray.png");
        let mut encoder = png::Encoder::new(File::create(&path).unwrap(), 2, 1);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.write_header().unwrap().write_image_data(&[7, 200]).unwrap();
        let image = load_png(&path).unwrap();
        assert_eq!(image.data, [7, 7, 7, 255, 200, 200, 200, 255]);
    }

    fn names(directory: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn rect(x: i64, y: i64, width: i64, height: i64) -> Option<Rect> {
        Some(Rect { x, y, width, height })
    }

    /// The formula a downscaled mapping states, for one axis.
    fn logical(pixel: i64, origin: i64, size: i64, image: i64) -> f64 {
        origin as f64 + (pixel as f64 + 0.5) * size as f64 / image as f64 - 0.5
    }

    fn output(name: &str, x: f64, width: f64, height: f64) -> OutputGeometry {
        OutputGeometry { name: name.to_owned(), x, y: 0.0, width, height, scale: 1.0 }
    }

    fn failed<T>(message: &str) -> Result<T> {
        Err(Error::runtime(message))
    }

    #[test]
    fn resampling_is_identical_to_pillow() {
        // Image.frombytes("RGBA", (23, 11), ...).resize(size, LANCZOS) with Pillow 12.3.0.
        let mut data = Vec::new();
        for y in 0..11 {
            for x in 0..23 {
                for channel in 0..4 {
                    data.push(((x * 37 + y * 91 + channel * 53) ^ (x * y)) as u8);
                }
            }
        }
        let image = Image { width: 23, height: 11, data };
        let both: [u8; 112] = [
            80, 116, 138, 140, 118, 123, 125, 118, 83, 105, 149, 150, 126, 101, 111, 121, 94, 98,
            127, 122, 114, 106, 114, 122, 99, 97, 131, 120, 96, 113, 135, 130, 99, 109, 134, 133,
            104, 108, 129, 124, 91, 115, 137, 139, 111, 91, 131, 114, 104, 112, 117, 132, 131, 123,
            140, 118, 125, 114, 125, 122, 87, 104, 135, 134, 107, 111, 114, 142, 102, 98, 115, 119,
            100, 131, 128, 107, 135, 101, 121, 141, 107, 78, 104, 147, 132, 109, 138, 131, 113,
            104, 127, 132, 80, 133, 129, 120, 112, 74, 108, 127, 102, 69, 119, 150, 109, 107, 120,
            137, 107, 90, 113, 130,
        ];
        assert_eq!(image.clone().resized(7, 4).data, both);
        let rows_only: [u8; 16] =
            [69, 124, 140, 158, 94, 82, 141, 121, 75, 127, 142, 168, 104, 145, 109, 93];
        assert_eq!(image.resized(23, 3).data[..16], rows_only);
    }

    #[test]
    fn downscaled_mapping_lands_on_a_narrow_stripe() {
        // At 12 logical pixels per image pixel, mapping an image pixel to its left edge lands
        // 5.5 px left of what it shows: outside this 4 px stripe.
        let mut image = solid(7680, 60, [0, 0, 0, 255]);
        image.paste(&solid(4, 60, [255; 4]), 3004, 0);
        let (_directory, path) = saved(&image);
        let mapping = reframe(&path, &mapping((0, 0, 7680, 60), &[]), None, 640).unwrap();
        assert_eq!(mapping.image, Some((640, 5)));
        let scaled = load_png(&path).unwrap();
        let brightest = (0..640).max_by_key(|x| pixel(&scaled, *x, 2)[0]).unwrap();
        let x = logical(brightest as i64, 0, 7680, 640);
        assert!((3004.0..3008.0).contains(&x), "{brightest} -> {x}");
    }

    #[test]
    fn partial_downscale_keeps_uncaptured_pixels_transparent() {
        // Lanczos must not leak captured alpha past the reported captured region. In the second
        // case fx = 1400 / 300 and the span ends at ceil(500.5 / fx - 0.5) = 107, between scaled
        // pixels rather than on a whole multiple.
        let cases = [
            (
                (0, 0, 2000, 1000),
                (0, 0, 1000, 1000),
                None,
                200,
                (200, 100),
                100,
                (0, 0, 1000, 1000),
            ),
            (
                (-500, 0, 2000, 1000),
                (-500, 0, 1000, 1000),
                rect(0, 0, 1400, 1000),
                300,
                (300, 214),
                107,
                (0, 0, 500, 1000),
            ),
        ];
        for (workspace, captured, region, max_edge, size, kept, reported) in cases {
            let mut image = solid(2000, 1000, CLEAR);
            image.paste(&solid(1000, 1000, MARKER), 0, 0);
            let (_directory, path) = saved(&image);
            let mapping =
                reframe(&path, &mapping(workspace, &[captured]), region, max_edge).unwrap();
            assert_eq!(mapping.image, Some(size));
            assert_eq!(mapping.captured, [reported]);
            let scaled = load_png(&path).unwrap();
            for y in 0..scaled.height {
                for x in kept..scaled.width {
                    assert_eq!(pixel(&scaled, x, y), CLEAR, "({x}, {y})");
                }
            }
            assert_eq!(pixel(&scaled, 50, 50), MARKER);
        }
    }

    #[test]
    fn ultrawide_downscale_states_a_mapping_that_lands_on_the_marker() {
        let (_directory, path) = saved(&marked((7680, 144), (5000, 40, 240, 64)));
        let mapping = reframe(&path, &mapping((0, 0, 7680, 144), &[]), None, 2576).unwrap();
        assert_eq!(mapping.origin.zip(mapping.size), Some(((0, 0), (7680, 144))));
        assert_eq!(mapping.image, Some((2576, 48)));
        let scaled = load_png(&path).unwrap();
        assert_eq!(scaled.size(), (2576, 48));
        let (x, y) = (1717, 24);
        assert_eq!(pixel(&scaled, x, y), MARKER);
        assert!((5000.0..5240.0).contains(&logical(x as i64, 0, 7680, 2576)));
        assert!((40.0..104.0).contains(&logical(y as i64, 0, 144, 48)));
        assert_eq!(
            mapping.describe(),
            "Coordinate space: logical; origin (0, 0); size 7680x144; backend screenshot2; \
             coverage full; image 2576x48 downscaled: pixel (px, py) shows \
             (0 + (px + 0.5) * 7680 / 2576 - 0.5, 0 + (py + 0.5) * 144 / 48 - 0.5); \
             topology observed stable before/after capture"
        );
    }

    #[test]
    fn an_image_within_max_edge_is_left_untouched() {
        let (directory, path) = saved(&solid(4, 4, BACKGROUND));
        // Trailing bytes that any rewrite would drop.
        let mut bytes = fs::read(&path).unwrap();
        bytes.extend(b"trailer");
        fs::write(&path, &bytes).unwrap();
        let original = mapping((0, 0, 4, 4), &[]);
        for max_edge in [4, 0] {
            assert_eq!(reframe(&path, &original, None, max_edge).unwrap(), original);
        }
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(names(directory.path()), ["screenshot.png"]);
    }

    #[test]
    fn a_region_is_clipped_to_a_workspace_at_a_negative_origin() {
        let (_directory, path) = saved(&marked((3840, 1080), (0, 100, 10, 10)));
        let region = rect(-1300, 100, 400, 300);
        let mapping = reframe(&path, &mapping((-1280, 0, 3840, 1080), &[]), region, 0).unwrap();
        assert_eq!(mapping.origin.zip(mapping.size), Some(((-1280, 100), (380, 300))));
        assert_eq!(mapping.image, None);
        let cropped = load_png(&path).unwrap();
        assert_eq!(cropped.size(), (380, 300));
        assert_eq!(pixel(&cropped, 0, 0), MARKER);
        assert_eq!(pixel(&cropped, 10, 10), BACKGROUND);
    }

    #[test]
    fn a_downscaled_region_maps_through_its_own_origin() {
        // The marker is at logical x 720..920, y 500..600.
        let (_directory, path) = saved(&marked((3840, 1080), (2000, 500, 200, 100)));
        let whole = mapping((-1280, 0, 3840, 1080), &[]);
        let mapping = reframe(&path, &whole, rect(0, 0, 2560, 1080), 1280).unwrap();
        assert_eq!(mapping.origin.zip(mapping.size), Some(((0, 0), (2560, 1080))));
        assert_eq!(mapping.image, Some((1280, 540)));
        assert_eq!(pixel(&load_png(&path).unwrap(), 410, 275), MARKER);
        assert!((720.0..920.0).contains(&logical(410, 0, 2560, 1280)));
        assert!((500.0..600.0).contains(&logical(275, 0, 1080, 540)));
    }

    #[test]
    fn a_crop_keeps_only_the_captured_regions_inside_it() {
        let (_directory, path) = saved(&solid(3840, 1080, BACKGROUND));
        let whole = mapping((0, 0, 3840, 1080), &[(0, 0, 1920, 1080), (1920, 0, 1920, 540)]);
        let mapping = reframe(&path, &whole, rect(1800, 500, 300, 100), 0).unwrap();
        assert_eq!(mapping.coverage, Coverage::Partial);
        assert_eq!(mapping.captured, [(1800, 500, 120, 100), (1920, 500, 180, 40)]);
        let text = mapping.describe();
        assert!(text.contains("(captured (1800, 500, 120x100), (1920, 500, 180x40);"), "{text}");
    }

    #[test]
    fn a_region_that_cannot_be_cut_is_refused_and_the_file_kept() {
        let (directory, path) = saved(&solid(1280, 800, BACKGROUND));
        let before = fs::read(&path).unwrap();
        let outside = reframe(&path, &mapping((0, 0, 1280, 800), &[]), rect(1280, 0, 100, 100), 0);
        assert_eq!(
            outside,
            Err(Error::invalid(
                "Region (1280, 0, 100x100) is outside the captured workspace (0, 0, 1280x800)"
            ))
        );
        let unavailable = FrameMapping::unavailable("spectacle", "topology changed".to_owned());
        assert_eq!(
            reframe(&path, &unavailable, rect(0, 0, 10, 10), 0),
            failed(
                "Cannot crop to a region: Coordinate space: unavailable (topology changed); \
                 backend spectacle"
            )
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(names(directory.path()), ["screenshot.png"]);

        // Downscaling needs no mapping.
        assert_eq!(
            reframe(&path, &unavailable, None, 640).unwrap().describe(),
            "Coordinate space: unavailable (topology changed); backend spectacle; \
             image downscaled to 640x400"
        );
    }

    #[test]
    fn raw_frames_lose_padding_bytes_and_gaps_between_outputs() {
        let topology = WorkspaceTopology {
            outputs: vec![output("left", 0.0, 3.0, 2.0), output("right", 3.0, 2.0, 4.0)],
            virtual_rect: (0, 0, 5, 4),
        };
        // RGBX8888 with a zero padding byte and four bytes of row padding.
        let mut data = vec![0; 24 * 4];
        data[..3].fill(255);
        data[16..19].copy_from_slice(&[17, 34, 51]);
        data[24 * 3..24 * 3 + 3].fill(255);
        let frame = RawFrame { data, width: 5, height: 4, stride: 24, format: 16, scale: 1.0 };
        assert_eq!(frame.mapping(&topology).unwrap().coverage, Coverage::Full);
        let mut image = frame.into_image().unwrap();
        image.clear_outside(&topology.output_pixels());
        assert_eq!(pixel(&image, 0, 0), [255; 4]);
        assert_eq!(pixel(&image, 4, 0), [17, 34, 51, 255]);
        assert_eq!(pixel(&image, 4, 3), [0, 0, 0, 255]);
        assert_eq!(pixel(&image, 0, 3), CLEAR);
    }

    #[test]
    fn raw_frames_are_checked_before_they_are_trusted() {
        let frame = |len: usize, format: i64, scale: f64| RawFrame {
            data: vec![1; len],
            width: 2,
            height: 2,
            stride: 8,
            format,
            scale,
        };
        for (len, format, message) in [
            (16, 13, "KWin ScreenShot2 returned unsupported image format 13"),
            (15, 6, "KWin ScreenShot2 returned malformed image data: not enough image data"),
        ] {
            assert_eq!(frame(len, format, 1.0).into_image(), failed(message));
        }
        let topology = WorkspaceTopology {
            outputs: vec![output("DP-1", 0.0, 2.0, 2.0)],
            virtual_rect: (0, 0, 2, 2),
        };
        assert_eq!(
            frame(16, 6, 1.5).mapping(&topology),
            Err("ScreenShot2 returned 2x2 at scale 1.5, not KWin's logical workspace 2x2+0+0"
                .to_owned())
        );
    }

    #[test]
    fn spectacle_garbage_between_outputs_never_reaches_the_image() {
        // One output left of logical 0: Spectacle clips it and leaves that canvas uninitialized.
        let topology = WorkspaceTopology {
            outputs: vec![output("a", 0.0, 20.0, 10.0), output("b", -20.0, 20.0, 10.0)],
            virtual_rect: (-20, 0, 40, 10),
        };
        let mut image = solid(40, 10, [9, 9, 9, 9]);
        image.paste(&solid(20, 10, MARKER), 0, 0);
        let layout = topology::spectacle_layout(image.size(), &topology).unwrap();
        let (image, mapping) = normalize(&image, "spectacle", &layout, &topology);
        assert_eq!(mapping.captured, [(0, 0, 20, 10)]);
        for (x, expected) in [(0, CLEAR), (19, CLEAR), (20, MARKER), (39, MARKER)] {
            assert_eq!(pixel(&image, x, 5), expected, "{x}");
        }
    }

    #[test]
    fn a_spectacle_image_of_an_unexpected_size_proves_no_mapping() {
        let (_directory, path) = saved(&solid(20, 10, MARKER));
        let topology = WorkspaceTopology {
            outputs: vec![output("a", 0.0, 10.0, 10.0)],
            virtual_rect: (0, 0, 10, 10),
        };
        let reason = normalize_spectacle(&path, &topology).unwrap().unwrap_err();
        assert_eq!(
            unproven(reason).to_string(),
            "Spectacle image 20x10 does not match KWin outputs [a 10x10+0+0 scale 1]; \
             coordinate mapping cannot be proven"
        );
    }

    #[test]
    fn spectacle_exits_become_errors() {
        let target = Target { dbus_address: "", wayland_socket: "", include_cursor: false };
        let directory = tempfile::tempdir().unwrap();
        for (program, message) in
            [("true", "spectacle produced no output"), ("false", "spectacle failed (exit 1): ")]
        {
            let spectacle = Spectacle {
                program: deps::find(program).unwrap(),
                target,
                version: OnceCell::new(),
            };
            let path = directory.path().join("capture.png");
            // A leftover of an earlier attempt must not pass for this one's output.
            fs::write(&path, "stale").unwrap();
            assert_eq!(spectacle.capture(None, &path), failed(message));
        }
    }

    #[test]
    fn a_program_past_its_deadline_is_killed() {
        let mut command = Command::new("sleep");
        let started = Instant::now();
        let finished = run_bounded(command.arg("30"), Duration::from_millis(50)).unwrap();
        assert!(finished.status.is_none());
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn spectacle_versions_are_read_from_its_version_line() {
        assert_eq!(parse_spectacle_version("spectacle 6.3.5\n"), Some((6, 3, 5)));
        assert_eq!(parse_spectacle_version("spectacle not-a-version\n"), None);
    }

    #[test]
    fn a_changed_topology_is_retried_once_then_refused() {
        let mut states = [1, 2, 2, 2].into_iter();
        let mut captures = 0;
        let stable = capture_with_state(
            || Ok(states.next().unwrap()),
            |_| {
                captures += 1;
                Ok(captures)
            },
        );
        assert_eq!(stable, Ok((2, 2)));

        let mut states = 0..;
        let unstable = capture_with_state(|| Ok(states.next().unwrap()), |_| Ok(()));
        assert_eq!(
            unstable,
            failed(
                "KWin output topology changed during capture; coordinate mapping cannot be proven"
            )
        );
    }

    #[test]
    fn a_burst_frame_keeps_its_pixels_without_a_proven_state() {
        let cases = [
            (vec![Ok(1), Ok(1)], Some(1), Ok(1)),
            (vec![Ok(1), Ok(2)], Some(1), Err("changed")),
            (vec![Ok(1), failed("gone")], Some(1), Err("gone")),
            (vec![failed("down")], None, Err("down")),
        ];
        for (states, seen, proof) in cases {
            let mut states = states.into_iter();
            let observed =
                observe_frame(|| states.next().unwrap(), |state| Ok(state.copied()), "changed");
            assert_eq!(observed, Ok((seen, proof.map_err(str::to_owned))));
        }
    }

    #[test]
    fn backends_run_in_order_and_the_error_names_every_attempt() {
        let run = |display: Option<&str>, x11: Result<u8>, screenshot2: Result<u8>| {
            let order = std::cell::RefCell::new(Vec::new());
            let attempt = |name, result| {
                order.borrow_mut().push(name);
                result
            };
            let result = run_chain(
                "Screenshot capture",
                display.map(str::to_owned),
                |_| attempt("x11", x11),
                || attempt("screenshot2", screenshot2),
                || attempt("spectacle", failed("c")),
            );
            (order.into_inner(), result)
        };
        assert_eq!(run(Some(":99"), Ok(1), Ok(2)), (vec!["x11"], Ok(1)));
        assert_eq!(run(Some(":99"), failed("a"), Ok(2)), (vec!["x11", "screenshot2"], Ok(2)));
        assert_eq!(
            run(Some(":99"), failed("a"), failed("b")),
            (
                vec!["x11", "screenshot2", "spectacle"],
                failed("Screenshot capture failed: X11/scrot (a); ScreenShot2 (b); Spectacle (c)")
            )
        );
        assert_eq!(
            run(None, Ok(1), failed("b")),
            (
                vec!["screenshot2", "spectacle"],
                failed("Screenshot capture failed: ScreenShot2 (b); Spectacle (c)")
            )
        );
        assert_eq!(
            run(Some(""), Ok(1), failed("b")).1,
            failed(
                "Screenshot capture failed: X11/scrot (X11/scrot fallback requires DISPLAY); \
                 ScreenShot2 (b); Spectacle (c)"
            )
        );
    }

    #[test]
    fn an_image_that_cannot_be_written_ends_the_chain() {
        let unwritten = || save_png(Path::new("/dev/full"), &solid(4, 4, MARKER)).map(|()| 0_u8);
        let full =
            Err(Error::Unwritable("[Errno 28] No space left on device: '/dev/full'".to_owned()));
        let unexpected = || -> Result<u8> { panic!("a later backend ran") };
        let x11 = run_chain("", Some(":99".to_owned()), |_| unwritten(), unexpected, unexpected);
        assert_eq!(x11, full);
        assert_eq!(run_chain("", None, |_| unexpected(), unwritten, unexpected), full);
    }

    #[test]
    fn a_name_taken_during_the_capture_is_never_overwritten_or_deleted() {
        let directory = tempfile::tempdir().unwrap();
        let other = directory.path().join("shot.png");
        let capture = |fails: bool| {
            publish_capture(directory.path(), "shot", |path| {
                save_png(path, &solid(4, 4, MARKER))?;
                fs::write(&other, "another caller's PNG")?;
                if fails { failed("late") } else { Ok(mapping((0, 0, 4, 4), &[])) }
            })
        };
        assert_eq!(capture(true), failed("late"));
        assert_eq!(names(directory.path()), ["shot.png"]);

        let (published, _) = capture(false).unwrap();
        assert_eq!(published, directory.path().join("shot_1.png"));
        assert_eq!(png_size(&published), Ok((4, 4)));
        assert_eq!(fs::read(&other).unwrap(), b"another caller's PNG");
        assert_eq!(names(directory.path()), ["shot.png", "shot_1.png"]);
    }

    #[test]
    fn a_second_burst_never_overwrites_the_first_ones_frames() {
        let directory = tempfile::tempdir().unwrap();
        let burst = |color| {
            let mut frames = publish_burst(directory.path(), &[0], None, 0, |root| {
                take_frames(&root.join("fake"), &[0], Instant::now(), &|_, _| (), |path| {
                    save_png(path, &solid(4, 4, color))?;
                    Ok(FrameMapping::unavailable("screenshot2", "faked".to_owned()))
                })
            })
            .unwrap();
            assert_eq!(frames.len(), 1);
            frames.remove(0).1
        };
        let first = burst(MARKER);
        let second = burst(BACKGROUND);
        assert_ne!(first, second);
        assert_eq!(pixel(&load_png(&first).unwrap(), 0, 0), MARKER);
        assert_eq!(pixel(&load_png(&second).unwrap(), 0, 0), BACKGROUND);

        let pattern = Regex::new(r"^frame_\d{8}_\d{6}_000_0ms(_\d+)?\.png$").unwrap();
        let published = names(directory.path());
        assert_eq!(published.len(), 2);
        assert!(published.iter().all(|name| pattern.is_match(name)), "{published:?}");
    }

    #[test]
    fn a_delay_without_end_is_refused_before_any_frame() {
        let burst =
            |delay| capture_frame_burst(&RunningInfo::default(), &[0, delay], true, None, 0);
        for delay in [9_223_372_036_855, 9_000_000_000_000_000, i64::MAX] {
            assert_eq!(
                burst(delay).unwrap_err().to_string(),
                "timestamp out of range for platform time_t"
            );
        }
    }

    #[test]
    fn no_delays_capture_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let screenshot_dir = directory.path().join("shots");
        let info = RunningInfo { screenshot_dir: screenshot_dir.clone(), ..RunningInfo::default() };
        assert_eq!(capture_frame_burst(&info, &[], true, None, 0), Ok(Vec::new()));
        assert!(!screenshot_dir.exists());
    }

    #[test]
    fn burst_frames_are_reframed_like_a_screenshot() {
        // Every pixel encodes its logical position.
        let mut workspace = solid(400, 200, CLEAR);
        for (index, pixel) in workspace.data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *pixel = [(index % 400 % 256) as u8, (index / 400) as u8, 0, 255];
        }
        let proven = mapping((0, 0, 400, 200), &[]);
        let region = rect(100, 50, 200, 100);
        let cropped = Some(((100, 50), (200, 100)));
        for (region, max_edge, place, image, size) in [
            (None, 0, Some(((0, 0), (400, 200))), None, (400, 200)),
            (region, 0, cropped, None, (200, 100)),
            (region, 100, cropped, Some((100, 50)), (100, 50)),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let frames = publish_burst(directory.path(), &[0, 1], region, max_edge, |root| {
                take_frames(&root.join("fake"), &[0, 1], Instant::now(), &|_, _| (), |path| {
                    save_png(path, &workspace)?;
                    Ok(proven.clone())
                })
            })
            .unwrap();
            assert_eq!(frames.iter().map(|frame| frame.0).collect::<Vec<_>>(), [0, 1]);
            for (_, path, mapping) in &frames {
                assert_eq!(path.parent(), Some(directory.path()));
                assert_eq!(mapping.origin.zip(mapping.size), place);
                assert_eq!(mapping.image, image);
                let saved = load_png(path).unwrap();
                assert_eq!(saved.size(), size);
                if size == (200, 100) {
                    assert_eq!(pixel(&saved, 0, 0), [100, 50, 0, 255]);
                    assert_eq!(pixel(&saved, 199, 99), [43, 149, 0, 255]);
                }
            }
            assert_eq!(names(directory.path()).len(), 2);
        }
    }

    #[test]
    fn a_failed_burst_publishes_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let burst = |fail_on: usize, region: Option<Rect>| {
            let mut captures = 0;
            publish_burst(directory.path(), &[0, 1], region, 0, |root| {
                take_frames(&root.join("fake"), &[0, 1], Instant::now(), &|_, _| (), |path| {
                    captures += 1;
                    if captures == fail_on {
                        return failed("no frame");
                    }
                    save_png(path, &solid(4, 4, MARKER))?;
                    Ok(FrameMapping::unavailable("spectacle", TOPOLOGY_CHANGED.to_owned()))
                })
            })
        };
        assert_eq!(burst(2, None), failed("no frame"));
        // A region is never cut from an image whose mapping is not proven.
        let error = burst(0, rect(0, 0, 2, 2)).unwrap_err().to_string();
        assert!(
            error.starts_with("Cannot crop to a region: Coordinate space: unavailable (output"),
            "{error}"
        );
        let outside = publish_burst(directory.path(), &[0], rect(500, 0, 10, 10), 0, |root| {
            take_frames(&root.join("fake"), &[0], Instant::now(), &|_, _| (), |path| {
                save_png(path, &solid(4, 4, MARKER))?;
                Ok(mapping((0, 0, 4, 4), &[]))
            })
        });
        assert_eq!(
            outside,
            Err(Error::invalid(
                "Region (500, 0, 10x10) is outside the captured workspace (0, 0, 4x4)"
            ))
        );
        assert!(names(directory.path()).is_empty());
    }

    #[test]
    fn a_frame_reports_scale_and_origin_only_when_proven() {
        let (_directory, path) = saved(&solid(20, 10, MARKER));
        fs::File::options().write(true).open(&path).unwrap().set_len(1536).unwrap();
        let mut proven = mapping((-40, 0, 40, 20), &[]);
        proven.image = Some((20, 10));
        let frame = to_frame(&path, &proven, Some(50)).unwrap();
        assert_eq!((frame.width, frame.height, frame.delay_ms), (20, 10, Some(50)));
        assert_eq!(frame.path, path.to_str().unwrap());
        assert_eq!(frame.uri, "kwin://screenshots/screenshot.png");
        assert_eq!((frame.size_kb, frame.coverage), (1.5, Coverage::Full));
        assert_eq!(frame.coordinate_space, proven.describe());
        assert_eq!(
            frame.mapping,
            Some(ImageMapping { scale: 0.5, origin: Point { x: -40, y: 0 } })
        );
        let partial = mapping((0, 0, 20, 10), &[(0, 0, 10, 10)]);
        let frame = to_frame(&path, &partial, Some(0)).unwrap();
        assert_eq!(frame.coverage, Coverage::Partial);
        assert_eq!(frame.mapping, Some(ImageMapping { scale: 1.0, origin: Point { x: 0, y: 0 } }));

        let unproven = FrameMapping::unavailable("spectacle", "moved".to_owned());
        let frame = to_frame(&path, &unproven, None).unwrap();
        assert_eq!((frame.mapping, frame.delay_ms), (None, None));
        assert_eq!((frame.width, frame.height), (20, 10));
        assert!(frame.coordinate_space.starts_with("Coordinate space: unavailable (moved)"));
    }
}
