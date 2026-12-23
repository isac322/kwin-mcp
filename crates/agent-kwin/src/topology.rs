//! KWin output layouts and how captured pixels map onto them. Pure geometry, no I/O.
//!
//! Every PNG the screenshot module saves is in KWin's global *logical* coordinate space, the
//! space EIS input, window geometry and accessibility rectangles use: image pixel `(px, py)`
//! shows logical point `(origin_x + px, origin_y + py)`. The origin is the top-left of KWin's
//! virtual screen geometry and may be negative. Backends deliver different pixel spaces,
//! verified against upstream sources:
//!
//! - ScreenShot2 `CaptureWorkspace` without `native-resolution` renders `virtualScreenGeometry`
//!   at scale 1, so it is already logical.
//! - `spectacle -f` returns one screen as-is (device pixels, anchored at that screen's logical
//!   origin). Several screens are composited into one canvas of `union * d`, where `d` is the
//!   common scale, or `ceil(max scale)` for mixed scales, and each screen is drawn at
//!   `logicalXY * d` *without* subtracting the union's top-left. Screens outside that canvas
//!   are clipped upstream; clipped regions are reported as partial coverage and left
//!   transparent. With mixed scales, Spectacle before 6.7.90 aborts or distorts such screens,
//!   so those layouts are refused before Spectacle starts.
//! - The root of a nested X11 display holds each KWin output as an X window of
//!   `logical size * scale` physical pixels.

use crate::error::{Error, Result};
use crate::models::Coverage;
use crate::pyfmt::{fmt_g, repr_str};

/// `(x, y, width, height)` in whole pixels.
pub type IntRect = (i64, i64, i64, i64);
/// `(x, y, width, height)` in KWin's fractional logical coordinates.
pub type LogicalRect = (f64, f64, f64, f64);
/// Spectacle's `major.minor.patch`.
pub type Version = (u32, u32, u32);

/// Rounding slack when comparing pixel sizes derived from qreal geometry.
const SIZE_TOLERANCE_PX: f64 = 2.0;

// Spectacle's deadline grows with the canvas it must composite and PNG-encode. Under QEMU TCG
// (2 vCPUs) the fixed stages took up to 6.7 s and the rest ~0.26 s/Mpx, so a fixed 10 s bound
// killed healthy captures. The base keeps ~2x headroom, the slope ~4x, and the cap bounds a
// stuck Spectacle.
const SPECTACLE_TIMEOUT_BASE_S: f64 = 15.0;
const SPECTACLE_TIMEOUT_PER_MPX_S: f64 = 1.0;
const SPECTACLE_TIMEOUT_MAX_S: f64 = 120.0;

/// First Spectacle release that places mixed-scale screens with QPainter instead of an OpenCV
/// ROI resize (upstream commit 5003d04e).
const SPECTACLE_QPAINTER_COMPOSE: Version = (6, 7, 90);
/// Spectacle shipped with KDE Gear (`yy.mm.patch`) until it moved to Plasma numbering with 6.3;
/// every Gear release predates the QPainter compositor.
const SPECTACLE_FIRST_GEAR_MAJOR: u32 = 20;

/// One KWin output: logical rectangle and scale.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputGeometry {
    pub name: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub scale: f64,
}

impl OutputGeometry {
    fn rect(&self) -> IntRect {
        (round(self.x), round(self.y), round(self.width), round(self.height))
    }
}

/// KWin outputs plus the logical rectangle ScreenShot2 captures.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceTopology {
    pub outputs: Vec<OutputGeometry>,
    pub virtual_rect: IntRect,
}

impl WorkspaceTopology {
    /// Validate what KWin reported; without a virtual rectangle the outputs' union is used.
    pub fn new(outputs: Vec<OutputGeometry>, virtual_rect: Option<[f64; 4]>) -> Result<Self> {
        if outputs.is_empty() {
            return Err(Error::runtime("KWin reported no outputs"));
        }
        let (x, y, width, height) = virtual_rect.map_or_else(|| union(&outputs), Into::into);
        if width <= 0.0 || height <= 0.0 {
            return Err(Error::runtime("KWin reported no outputs"));
        }
        if outputs.iter().any(|o| o.scale <= 0.0 || o.width <= 0.0 || o.height <= 0.0) {
            let shown = join(&outputs, |o| {
                format!(
                    "OutputGeometry(name={}, x={:?}, y={:?}, width={:?}, height={:?}, scale={:?})",
                    repr_str(&o.name),
                    o.x,
                    o.y,
                    o.width,
                    o.height,
                    o.scale
                )
            });
            return Err(Error::runtime(format!("KWin reported an invalid output: [{shown}]")));
        }
        let virtual_rect = (round(x), round(y), round(width), round(height));
        Ok(Self { outputs, virtual_rect })
    }

    /// The outputs in image pixels of a capture of the whole virtual rectangle.
    pub fn output_pixels(&self) -> Vec<IntRect> {
        let (vx, vy, ..) = self.virtual_rect;
        self.outputs
            .iter()
            .map(|output| {
                let (x, y, width, height) = output.rect();
                (x - vx, y - vy, width, height)
            })
            .collect()
    }
}

/// How a saved screenshot maps to global logical coordinates.
///
/// `origin` and `size` are `None` only when the mapping could not be proven; `reason` then says
/// why and no coordinates are claimed.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameMapping {
    pub backend: &'static str,
    pub origin: Option<(i64, i64)>,
    pub size: Option<(i64, i64)>,
    pub coverage: Coverage,
    /// The logical regions that hold real pixels when `coverage` is partial.
    pub captured: Vec<IntRect>,
    pub source: String,
    pub reason: String,
    /// Pixel size of the saved PNG when it was downscaled; `None` means exactly `size`.
    pub image: Option<(i64, i64)>,
}

impl FrameMapping {
    /// A fully covered capture of `rect`.
    pub fn full(backend: &'static str, rect: IntRect) -> Self {
        Self {
            backend,
            origin: Some((rect.0, rect.1)),
            size: Some((rect.2, rect.3)),
            coverage: Coverage::Full,
            captured: Vec::new(),
            source: String::new(),
            reason: String::new(),
            image: None,
        }
    }

    pub fn unavailable(backend: &'static str, reason: String) -> Self {
        Self { origin: None, size: None, reason, ..Self::full(backend, (0, 0, 0, 0)) }
    }

    /// One line stating the image's coordinate space.
    pub fn describe(&self) -> String {
        let (Some((x, y)), Some((width, height))) = (self.origin, self.size) else {
            let mut text = format!(
                "Coordinate space: unavailable ({}); backend {}",
                self.reason, self.backend
            );
            if let Some((iw, ih)) = self.image {
                text += &format!("; image downscaled to {iw}x{ih}");
            }
            return text;
        };
        let mut text = format!(
            "Coordinate space: logical; origin ({x}, {y}); size {width}x{height}; backend {}",
            self.backend
        );
        if !self.source.is_empty() {
            text += &format!(" ({})", self.source);
        }
        text += &format!("; coverage {}", self.coverage.as_str());
        if self.coverage == Coverage::Partial {
            let regions = if self.captured.is_empty() {
                "none".to_owned()
            } else {
                join(&self.captured, |(x, y, w, h)| format!("({x}, {y}, {w}x{h})"))
            };
            text += &format!(" (captured {regions}; other pixels are transparent)");
        }
        if let Some((iw, ih)) = self.image {
            // Resampling centers output pixel px on source pixel-index (px + 0.5) * W / w - 0.5,
            // so the stated point is the pixel's nominal source center, not its left/top edge.
            text += &format!(
                "; image {iw}x{ih} downscaled: pixel (px, py) shows \
                 ({x} + (px + 0.5) * {width} / {iw} - 0.5, \
                 {y} + (py + 0.5) * {height} / {ih} - 0.5)"
            );
        }
        // Bracketing cannot see a transient change that reverted inside the capture, so this is
        // stability observed, not an atomicity guarantee.
        text += "; topology observed stable before/after capture";
        text
    }
}

/// A source region to scale into the logical canvas.
#[derive(Debug, Clone, PartialEq)]
pub struct Placement {
    /// The source crop in device pixels.
    pub source: IntRect,
    /// The logical rectangle it shows.
    pub logical: LogicalRect,
    /// Device-pixel rectangles inside `source`, relative to it, that carry real content; `None`
    /// means all of it. Spectacle never fills the canvas between its drawn outputs, and that
    /// garbage must be cleared before resampling blends it into output edges.
    pub drawn: Option<Vec<IntRect>>,
}

/// Where a backend's image holds which logical pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    pub placements: Vec<Placement>,
    /// Logical rectangles that hold real pixels.
    pub extents: Vec<LogicalRect>,
    pub source: String,
}

/// Python's `round()`: ties go to the even integer.
pub fn round(value: f64) -> i64 {
    value.round_ties_even() as i64
}

fn join<T>(items: &[T], show: impl Fn(&T) -> String) -> String {
    items.iter().map(show).collect::<Vec<_>>().join(", ")
}

fn union(outputs: &[OutputGeometry]) -> LogicalRect {
    let min = |edge: fn(&OutputGeometry) -> f64| outputs.iter().map(edge).fold(f64::MAX, f64::min);
    let max = |edge: fn(&OutputGeometry) -> f64| outputs.iter().map(edge).fold(f64::MIN, f64::max);
    let (left, top) = (min(|o| o.x), min(|o| o.y));
    (left, top, max(|o| o.x + o.width) - left, max(|o| o.y + o.height) - top)
}

fn close(actual: (i64, i64), expected: (f64, f64)) -> bool {
    (actual.0 as f64 - expected.0).abs() <= SIZE_TOLERANCE_PX
        && (actual.1 as f64 - expected.1).abs() <= SIZE_TOLERANCE_PX
}

pub fn intersect(a: IntRect, b: IntRect) -> Option<IntRect> {
    let left = a.0.max(b.0);
    let top = a.1.max(b.1);
    // A caller's region may reach past the integer range.
    let right = a.0.saturating_add(a.2).min(b.0.saturating_add(b.2));
    let bottom = a.1.saturating_add(a.3).min(b.1.saturating_add(b.3));
    (right > left && bottom > top).then(|| (left, top, right - left, bottom - top))
}

/// Report every part of `left..right` in pixel row `y` that no rectangle covers.
/// `spans` is scratch space, so a caller walking many rows allocates once.
pub fn row_gaps(
    rects: &[IntRect],
    y: i64,
    (left, right): (i64, i64),
    spans: &mut Vec<(i64, i64)>,
    mut gap: impl FnMut(i64, i64),
) {
    spans.clear();
    spans.extend(
        rects
            .iter()
            .filter(|(_, top, _, height)| (*top..top + height).contains(&y))
            .map(|(x, _, width, _)| (*x, x + width)),
    );
    spans.sort_unstable();
    let mut cursor = left;
    for &(start, end) in spans.iter() {
        if start > cursor {
            gap(cursor, start.min(right));
        }
        cursor = cursor.max(end);
        if cursor >= right {
            return;
        }
    }
    if cursor < right {
        gap(cursor, right);
    }
}

/// Whether the union of `pieces` covers every pixel of `rect`.
fn covers(rect: IntRect, pieces: &[IntRect]) -> bool {
    let (left, top, width, height) = rect;
    let mut spans = Vec::new();
    let mut complete = true;
    for y in top..top + height {
        row_gaps(pieces, y, (left, left + width), &mut spans, |_, _| complete = false);
        if !complete {
            break;
        }
    }
    complete
}

/// Snap a logical rect to the nearest whole pixels; sub-pixel edges are rounding.
fn snap((x, y, width, height): LogicalRect) -> IntRect {
    let nearest = |value: f64| (value + 0.5).floor() as i64;
    let (left, top) = (nearest(x), nearest(y));
    (left, top, nearest(x + width) - left, nearest(y + height) - top)
}

/// Coverage of each output by the logical rectangles that hold real pixels, and the regions
/// that do.
///
/// Extents come from qreal geometry divided by a scale, so their edges carry sub-pixel rounding
/// only. A whole missing pixel never disappears in the snap, which keeps real clipping reported
/// as partial coverage instead of promoted to full.
pub fn map_extents(
    backend: &'static str,
    topology: &WorkspaceTopology,
    layout: &Layout,
) -> (FrameMapping, Vec<IntRect>) {
    let snapped: Vec<IntRect> =
        layout.extents.iter().map(|extent| snap(*extent)).filter(|s| s.2 > 0 && s.3 > 0).collect();
    let mut covered = Vec::new();
    let mut full = true;
    for output in &topology.outputs {
        let rect = output.rect();
        let pieces: Vec<IntRect> = snapped.iter().filter_map(|s| intersect(rect, *s)).collect();
        if covers(rect, &pieces) {
            covered.push(rect);
        } else {
            full = false;
            covered.extend(pieces);
        }
    }
    let mut mapping = FrameMapping::full(backend, topology.virtual_rect);
    mapping.source.clone_from(&layout.source);
    if !full {
        mapping.coverage = Coverage::Partial;
        mapping.captured.clone_from(&covered);
    }
    (mapping, covered)
}

/// Scale, device-pixel size and logical anchor of the image Spectacle writes.
fn spectacle_canvas(topology: &WorkspaceTopology) -> (f64, (f64, f64), (f64, f64)) {
    if let [output] = topology.outputs.as_slice() {
        let scale = output.scale;
        return (scale, (output.width * scale, output.height * scale), (output.x, output.y));
    }
    let (_, _, width, height) = union(&topology.outputs);
    let top_scale = topology.outputs.iter().map(|o| o.scale).fold(f64::MIN, f64::max);
    let scale = if mixed_scales(topology) { top_scale.ceil() } else { top_scale };
    // Screens are drawn at logicalXY * scale without subtracting the union's top-left, so
    // canvas pixel 0 is logical 0.
    (scale, (round(width) as f64 * scale, round(height) as f64 * scale), (0.0, 0.0))
}

fn mixed_scales(topology: &WorkspaceTopology) -> bool {
    topology.outputs.windows(2).any(|pair| pair[0].scale != pair[1].scale)
}

/// Wall-clock budget in seconds for one Spectacle capture. Without an observed topology the
/// canvas is unknown, so the cap applies.
pub fn spectacle_deadline_s(topology: Option<&WorkspaceTopology>) -> f64 {
    let Some(topology) = topology else { return SPECTACLE_TIMEOUT_MAX_S };
    let (_, (width, height), _) = spectacle_canvas(topology);
    let megapixels = width * height / 1_000_000.0;
    (SPECTACLE_TIMEOUT_BASE_S + megapixels * SPECTACLE_TIMEOUT_PER_MPX_S)
        .ceil()
        .min(SPECTACLE_TIMEOUT_MAX_S)
}

/// Mirror Spectacle's single-screen or combined-image placement; `None` when an image of this
/// size cannot be a capture of `topology`.
pub fn spectacle_layout(size: (i64, i64), topology: &WorkspaceTopology) -> Option<Layout> {
    let (scale, expected, anchor) = spectacle_canvas(topology);
    if !close(size, expected) {
        return None;
    }
    let (width, height) = size;
    let canvas = (0, 0, width, height);
    let logical = (anchor.0, anchor.1, width as f64 / scale, height as f64 / scale);
    let (drawn, extents) = if topology.outputs.len() > 1 {
        // Whatever falls outside the canvas is clipped away by Spectacle itself, so logical
        // coverage is exactly what was drawn.
        let boxes: Vec<IntRect> = topology
            .outputs
            .iter()
            .filter_map(|o| {
                let (left, top) = (round(o.x * scale), round(o.y * scale));
                let right = round((o.x + o.width) * scale);
                let bottom = round((o.y + o.height) * scale);
                intersect(canvas, (left, top, right - left, bottom - top))
            })
            .collect();
        let logical_px = |value: i64| value as f64 / scale;
        let extents = boxes
            .iter()
            .map(|b| (logical_px(b.0), logical_px(b.1), logical_px(b.2), logical_px(b.3)))
            .collect();
        (Some(boxes), extents)
    } else {
        (None, vec![logical])
    };
    Some(Layout {
        placements: vec![Placement { source: canvas, logical, drawn }],
        extents,
        source: format!("normalized from {width}x{height} device pixels at scale {}", fmt_g(scale)),
    })
}

/// Name the outputs Spectacle's OpenCV mixed-scale compositor cannot place.
///
/// Before 6.7.90, Spectacle resizes screens of *different* scales into ROIs of a canvas anchored
/// at logical (0, 0). An output outside it has no valid ROI: `cv::resize` aborts Spectacle, or
/// squeezes the output into the clipped ROI. Uniform scales use QPainter, which clips cleanly.
fn spectacle_compose_defect(topology: &WorkspaceTopology) -> Option<String> {
    if !mixed_scales(topology) {
        return None;
    }
    // An edge within half a device pixel rounds to the canvas edge in QRectF -> QRect; anything
    // further out loses real pixels.
    const EDGE: f64 = 0.5;
    let (scale, (width, height), _) = spectacle_canvas(topology);
    let outside: Vec<&OutputGeometry> = topology
        .outputs
        .iter()
        .filter(|o| {
            o.x * scale < -EDGE
                || o.y * scale < -EDGE
                || (o.x + o.width) * scale > width + EDGE
                || (o.y + o.height) * scale > height + EDGE
        })
        .collect();
    if outside.is_empty() {
        return None;
    }
    let shown = join(&outside, |o| {
        format!(
            "{} ({}, {}, {}x{})",
            o.name,
            fmt_g(o.x),
            fmt_g(o.y),
            fmt_g(o.width),
            fmt_g(o.height)
        )
    });
    Some(format!(
        "mixed output scales with {shown} outside its canvas anchored at logical (0, 0); \
         Spectacle's OpenCV compositor aborts on or distorts such outputs"
    ))
}

/// Refuse, before starting Spectacle, a layout it cannot compose. `version` is only called for a
/// layout the OpenCV compositor cannot place; an unknown version counts as that compositor.
pub fn require_spectacle_can_compose(
    topology: &WorkspaceTopology,
    version: impl FnOnce() -> Option<Version>,
) -> Result<()> {
    let Some(defect) = spectacle_compose_defect(topology) else { return Ok(()) };
    let shown = match version() {
        Some(v) if v.0 < SPECTACLE_FIRST_GEAR_MAJOR && v >= SPECTACLE_QPAINTER_COMPOSE => {
            return Ok(());
        }
        Some((major, minor, patch)) => format!("{major}.{minor}.{patch}"),
        None => "of unknown version".to_owned(),
    };
    Err(Error::runtime(format!(
        "Spectacle {shown} cannot capture this layout: {defect}; Spectacle was not started"
    )))
}

pub fn spectacle_mismatch((width, height): (i64, i64), topology: &WorkspaceTopology) -> String {
    let outputs = join(&topology.outputs, |o| {
        format!(
            "{} {}x{}+{}+{} scale {}",
            o.name,
            fmt_g(o.width),
            fmt_g(o.height),
            fmt_g(o.x),
            fmt_g(o.y),
            fmt_g(o.scale)
        )
    });
    format!("Spectacle image {width}x{height} does not match KWin outputs [{outputs}]")
}

/// Locate each output's X window in the root capture; `None` unless every output has exactly one.
pub fn x11_layout(
    size: (i64, i64),
    topology: &WorkspaceTopology,
    windows: &[IntRect],
) -> Option<Layout> {
    let root = (0, 0, size.0, size.1);
    let mut used: Vec<IntRect> = Vec::new();
    let mut placements = Vec::new();
    let mut extents = Vec::new();
    for output in &topology.outputs {
        let physical = (output.width * output.scale, output.height * output.scale);
        let fits = |rect: &IntRect| {
            let (x, y, width, height) = *rect;
            !used.contains(rect)
                && close((width, height), physical)
                && x >= 0
                && y >= 0
                && x + width <= size.0
                && y + height <= size.1
        };
        // A window equal to the root is the same pixels; prefer the real window.
        let mut matches: Vec<IntRect> =
            windows.iter().copied().filter(|rect| *rect != root && fits(rect)).collect();
        matches.sort_unstable();
        matches.dedup();
        if matches.is_empty() && fits(&root) {
            matches.push(root);
        }
        let [rect] = matches[..] else { return None };
        used.push(rect);
        let logical = (output.x, output.y, output.width, output.height);
        placements.push(Placement { source: rect, logical, drawn: None });
        extents.push(logical);
    }
    let scales = join(&topology.outputs, |o| format!("{} {}", o.name, fmt_g(o.scale)));
    let source = format!("normalized from {}x{} X11 pixels; scale {scales}", size.0, size.1);
    Some(Layout { placements, extents, source })
}

pub fn x11_mismatch((width, height): (i64, i64), topology: &WorkspaceTopology) -> String {
    let outputs = join(&topology.outputs, |o| {
        format!("{} {}x{} physical", o.name, fmt_g(o.width * o.scale), fmt_g(o.height * o.scale))
    });
    format!(
        "cannot locate exactly one X window per KWin output [{outputs}] in the {width}x{height} \
         X11 capture (rotated or ambiguous outputs are unsupported)"
    )
}

/// The X root pixel that shows logical point `(x, y)`, if an output holds it.
pub fn x11_pixel(layout: &Layout, x: i64, y: i64) -> Option<(i64, i64)> {
    let (x, y) = (x as f64, y as f64);
    layout.placements.iter().find_map(|placement| {
        let (ox, oy, ow, oh) = placement.logical;
        let (left, top, width, height) = placement.source;
        (ox <= x && x < ox + ow && oy <= y && y < oy + oh).then(|| {
            let px = left + ((x - ox) * width as f64 / ow).floor() as i64;
            let py = top + ((y - oy) * height as f64 / oh).floor() as i64;
            (px.min(left + width - 1), py.min(top + height - 1))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(name: &str, x: f64, y: f64, width: f64, height: f64, scale: f64) -> OutputGeometry {
        OutputGeometry { name: name.to_owned(), x, y, width, height, scale }
    }

    // Topologies as KWin 6.3.6 reported them in the native QEMU QA.
    fn negative_mixed() -> WorkspaceTopology {
        WorkspaceTopology {
            outputs: vec![
                output("Virtual-0", 0.0, 0.0, 1324.0, 745.0, 1.45),
                output("Virtual-1", -1920.0, 0.0, 1920.0, 1080.0, 1.0),
            ],
            virtual_rect: (-1920, 0, 3244, 1080),
        }
    }

    fn negative_uniform() -> WorkspaceTopology {
        WorkspaceTopology {
            outputs: vec![
                output("Virtual-0", 0.0, 0.0, 1920.0, 1080.0, 1.0),
                output("Virtual-1", -1920.0, 0.0, 1920.0, 1080.0, 1.0),
            ],
            virtual_rect: (-1920, 0, 3840, 1080),
        }
    }

    fn mixed_nonnegative() -> WorkspaceTopology {
        WorkspaceTopology {
            outputs: vec![
                output("Virtual-0", 0.0, 0.0, 1324.0, 745.0, 1.45),
                output("Virtual-1", 1325.0, 0.0, 1920.0, 1080.0, 1.0),
            ],
            virtual_rect: (0, 0, 3245, 1080),
        }
    }

    fn single() -> WorkspaceTopology {
        WorkspaceTopology {
            outputs: vec![output("Virtual-0", 0.0, 0.0, 1920.0, 1080.0, 1.0)],
            virtual_rect: (0, 0, 1920, 1080),
        }
    }

    #[test]
    fn opencv_spectacle_is_refused_on_a_negative_mixed_layout() {
        // 24.x are Gear releases: older than the QPainter compositor although 24 > 6.
        for (version, shown) in [
            (Some((6, 3, 5)), "6.3.5"),
            (Some((6, 7, 5)), "6.7.5"),
            (Some((24, 12, 3)), "24.12.3"),
            (None, "of unknown version"),
        ] {
            let error = require_spectacle_can_compose(&negative_mixed(), || version).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!(
                    "Spectacle {shown} cannot capture this layout: mixed output scales with \
                     Virtual-1 (-1920, 0, 1920x1080) outside its canvas anchored at logical \
                     (0, 0); Spectacle's OpenCV compositor aborts on or distorts such outputs; \
                     Spectacle was not started"
                )
            );
        }
        assert_eq!(require_spectacle_can_compose(&negative_mixed(), || Some((6, 7, 90))), Ok(()));
    }

    #[test]
    fn composable_layouts_never_probe_the_version() {
        for topology in [negative_uniform(), mixed_nonnegative(), single()] {
            let probe = || -> Option<Version> { panic!("version probed for {topology:?}") };
            assert_eq!(require_spectacle_can_compose(&topology, probe), Ok(()));
        }
    }

    #[test]
    fn spectacle_canvas_maps_to_the_captured_outputs() {
        let cases = [
            (negative_mixed(), (6488, 2160), vec![(0, 0, 1324, 745)]),
            (negative_uniform(), (3840, 1080), vec![(0, 0, 1920, 1080)]),
            (mixed_nonnegative(), (6490, 2160), vec![]),
            (single(), (1920, 1080), vec![]),
        ];
        for (topology, size, captured) in cases {
            let layout = spectacle_layout(size, &topology).unwrap();
            let (mapping, _) = map_extents("spectacle", &topology, &layout);
            let (x, y, width, height) = topology.virtual_rect;
            assert_eq!((mapping.origin, mapping.size), (Some((x, y)), Some((width, height))));
            let coverage = if captured.is_empty() { Coverage::Full } else { Coverage::Partial };
            assert_eq!((mapping.coverage, mapping.captured), (coverage, captured));
        }
    }

    #[test]
    fn an_image_of_another_size_proves_no_mapping() {
        let topology = WorkspaceTopology {
            outputs: vec![
                output("Left", 0.0, 0.0, 1280.0, 800.0, 1.0),
                output("Right", 1280.0, 0.0, 1280.0, 800.0, 2.0),
            ],
            virtual_rect: (0, 0, 2560, 800),
        };
        assert_eq!(spectacle_layout((2560, 800), &topology), None);
        assert_eq!(
            spectacle_mismatch((2560, 800), &topology),
            "Spectacle image 2560x800 does not match KWin outputs \
             [Left 1280x800+0+0 scale 1, Right 1280x800+1280+0 scale 2]"
        );
    }

    #[test]
    fn spectacle_deadline_grows_with_the_canvas_up_to_a_cap() {
        assert_eq!(spectacle_deadline_s(Some(&single())), 18.0);
        assert_eq!(spectacle_deadline_s(Some(&mixed_nonnegative())), 30.0);
        assert_eq!(spectacle_deadline_s(None), 120.0);
    }

    #[test]
    fn x11_outputs_need_one_window_each() {
        let topology = WorkspaceTopology {
            outputs: vec![
                output("X11-0", 0.0, 0.0, 800.0, 600.0, 1.5),
                output("X11-1", 800.0, 0.0, 640.0, 480.0, 1.0),
            ],
            virtual_rect: (0, 0, 1440, 600),
        };
        let windows = [(100, 50, 1200, 900), (1300, 0, 640, 480)];
        let layout = x11_layout((1940, 950), &topology, &windows).unwrap();
        assert_eq!(x11_pixel(&layout, 799, 599), Some((1298, 948)));
        assert_eq!(x11_pixel(&layout, 800, 0), Some((1300, 0)));
        assert_eq!(x11_pixel(&layout, 800, 480), None);

        let ambiguous = [windows[0], windows[1], (1300, 470, 640, 480)];
        assert_eq!(x11_layout((1940, 950), &topology, &ambiguous), None);
        assert_eq!(x11_layout((1940, 950), &topology, &windows[..1]), None);
    }

    #[test]
    fn a_fullscreen_output_uses_the_x_root_when_it_has_no_window() {
        let layout = x11_layout((1920, 1080), &single(), &[]).unwrap();
        assert_eq!(layout.placements[0].source, (0, 0, 1920, 1080));
    }

    #[test]
    fn missing_outputs_and_invalid_sizes_are_errors() {
        let error = WorkspaceTopology::new(vec![], None).unwrap_err();
        assert_eq!(error.to_string(), "KWin reported no outputs");
        let broken = vec![output("DP-1", 0.0, 0.0, 10.0, 10.0, 0.0)];
        assert_eq!(
            WorkspaceTopology::new(broken, None).unwrap_err().to_string(),
            "KWin reported an invalid output: [OutputGeometry(name='DP-1', x=0.0, y=0.0, \
             width=10.0, height=10.0, scale=0.0)]"
        );
    }
}
