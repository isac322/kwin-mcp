//! The X11 display that holds a nested KWin, for the opt-in X11 screenshot mode.
//!
//! x11rb has no timeouts, so each operation runs on its own thread and connection: a server that
//! stops answering costs that thread, not the engine.

use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use x11rb::connection::Connection as _;
use x11rb::errors::{ConnectionError, ParseError, ReplyError};
use x11rb::image::PixelLayout;
use x11rb::protocol::xfixes::{ConnectionExt as _, GetCursorImageReply};
use x11rb::protocol::xproto::{ConnectionExt as _, Screen};
use x11rb::rust_connection::RustConnection;

use crate::error::{Error, Result};
use crate::screenshot::Image;
use crate::topology::IntRect;

const QUERY_TIMEOUT: Duration = Duration::from_secs(10);
const POINTER_TIMEOUT: Duration = Duration::from_secs(5);

enum Failure {
    TimedOut,
    Failed(String),
}

fn with_display<T: Send + 'static>(
    display: &str,
    timeout: Duration,
    work: impl FnOnce(&RustConnection, &Screen) -> Result<T, ReplyError> + Send + 'static,
) -> Result<T, Failure> {
    let display = display.to_owned();
    let (sender, receiver) = mpsc::channel();
    thread::Builder::new()
        .name("kwin-pilot-x11".to_owned())
        .spawn(move || {
            let result = RustConnection::connect(Some(&display))
                .map_err(|error| error.to_string())
                .and_then(|(connection, screen)| {
                    work(&connection, &connection.setup().roots[screen])
                        .map_err(|error| error.to_string())
                });
            // The receiver is gone once the caller's timeout expired.
            let _ = sender.send(result);
        })
        .map_err(|error| Failure::Failed(error.to_string()))?;
    match receiver.recv_timeout(timeout) {
        Ok(result) => result.map_err(Failure::Failed),
        Err(RecvTimeoutError::Timeout) => Err(Failure::TimedOut),
        Err(RecvTimeoutError::Disconnected) => {
            Err(Failure::Failed("the X11 thread ended without a result".to_owned()))
        }
    }
}

/// The whole X root as opaque pixels, with the cursor drawn in when asked.
pub fn capture_root(display: &str, include_cursor: bool) -> Result<Image> {
    with_display(display, QUERY_TIMEOUT, move |connection, screen| {
        let root = screen.root;
        let geometry = connection.get_geometry(root)?.reply()?;
        let (width, height) = (geometry.width, geometry.height);
        let (pixels, visual) = x11rb::image::Image::get(connection, root, 0, 0, width, height)?;
        let cursor = if include_cursor {
            // XFixes answers only clients that announced the version they speak.
            connection.xfixes_query_version(2, 0)?.reply()?;
            Some(connection.xfixes_get_cursor_image()?.reply()?)
        } else {
            None
        };
        let visual = screen
            .allowed_depths
            .iter()
            .flat_map(|depth| &depth.visuals)
            .find(|candidate| candidate.visual_id == visual)
            .ok_or(ParseError::InvalidValue)?;
        let layout = PixelLayout::from_visual_type(*visual)?;
        let mut data = Vec::with_capacity(usize::from(width) * usize::from(height) * 4);
        for y in 0..height {
            for x in 0..width {
                let (red, green, blue) = layout.decode(pixels.get_pixel(x, y));
                data.extend([(red >> 8) as u8, (green >> 8) as u8, (blue >> 8) as u8, 255]);
            }
        }
        let mut image = Image { width: width.into(), height: height.into(), data };
        if let Some(cursor) = cursor {
            draw_cursor(&mut image, &cursor);
        }
        Ok(image)
    })
    .map_err(|failure| {
        Error::runtime(match failure {
            Failure::TimedOut => format!("scrot timed out after {}s", QUERY_TIMEOUT.as_secs()),
            Failure::Failed(detail) => format!("scrot failed: {detail}"),
        })
    })
}

/// Blend the cursor, premultiplied ARGB, over opaque pixels.
fn draw_cursor(image: &mut Image, cursor: &GetCursorImageReply) {
    if cursor.width == 0 {
        return;
    }
    let left = i64::from(cursor.x) - i64::from(cursor.xhot);
    let top = i64::from(cursor.y) - i64::from(cursor.yhot);
    let (width, height) = image.size();
    for (y, row) in (top..).zip(cursor.cursor_image.chunks_exact(cursor.width.into())) {
        for (x, argb) in (left..).zip(row) {
            if !(0..width).contains(&x) || !(0..height).contains(&y) {
                continue;
            }
            let [alpha, source @ ..] = argb.to_be_bytes();
            let at = (y as usize * image.width + x as usize) * 4;
            for (pixel, over) in image.data[at..at + 3].iter_mut().zip(source) {
                let under = u16::from(*pixel) * u16::from(255 - alpha) / 255;
                *pixel = (u16::from(over) + under).min(255) as u8;
            }
        }
    }
}

/// Absolute rectangles of every X window below the root, sorted and without duplicates.
pub fn window_rects(display: &str) -> Result<Vec<IntRect>> {
    with_display(display, QUERY_TIMEOUT, |connection, screen| {
        let mut rects = Vec::new();
        let mut parents = vec![screen.root];
        while !parents.is_empty() {
            let trees = parents
                .iter()
                .map(|window| connection.query_tree(*window))
                .collect::<Result<Vec<_>, _>>()?;
            let mut children = Vec::new();
            for tree in trees {
                if let Some(tree) = if_exists(tree.reply())? {
                    children.extend(tree.children);
                }
            }
            let queries = children
                .iter()
                .map(|window| {
                    let geometry = connection.get_geometry(*window)?;
                    let origin = connection.translate_coordinates(*window, screen.root, 0, 0)?;
                    Ok((geometry, origin))
                })
                .collect::<Result<Vec<_>, ConnectionError>>()?;
            for (geometry, origin) in queries {
                let (geometry, origin) = (if_exists(geometry.reply())?, if_exists(origin.reply())?);
                if let (Some(geometry), Some(origin)) = (geometry, origin) {
                    let border = i64::from(geometry.border_width);
                    rects.push((
                        i64::from(origin.dst_x) - border,
                        i64::from(origin.dst_y) - border,
                        geometry.width.into(),
                        geometry.height.into(),
                    ));
                }
            }
            parents = children;
        }
        rects.sort_unstable();
        rects.dedup();
        Ok(rects)
    })
    .map_err(|failure| {
        Error::runtime(match failure {
            Failure::TimedOut => "xwininfo timed out while mapping KWin output windows".to_owned(),
            Failure::Failed(detail) => format!("xwininfo failed: {detail}"),
        })
    })
}

/// `None` for a window that closed while the tree was being read.
fn if_exists<T>(reply: Result<T, ReplyError>) -> Result<Option<T>, ReplyError> {
    match reply {
        Err(ReplyError::X11Error(_)) => Ok(None),
        reply => reply.map(Some),
    }
}

/// Pixel size of the X root.
pub fn root_size(display: &str) -> Result<(i64, i64)> {
    with_display(display, QUERY_TIMEOUT, |_, screen| {
        Ok((screen.width_in_pixels.into(), screen.height_in_pixels.into()))
    })
    .map_err(|failure| {
        let detail = match failure {
            Failure::TimedOut => format!("timed out after {}s", QUERY_TIMEOUT.as_secs()),
            Failure::Failed(detail) => detail,
        };
        Error::runtime(format!("xdpyinfo could not report the X11 root size: {detail}"))
    })
}

/// Move the X pointer to a root pixel, so that X11 screenshots show it where EIS put it.
pub fn warp_pointer(display: &str, x: i64, y: i64) -> Result<()> {
    with_display(display, POINTER_TIMEOUT, move |connection, screen| {
        let target = |value: i64| i16::try_from(value).map_err(|_| ParseError::ConversionFailed);
        connection
            .warp_pointer(x11rb::NONE, screen.root, 0, 0, 0, 0, target(x)?, target(y)?)?
            .check()
    })
    .map_err(|failure| {
        let target = format!("to ({x}, {y}) on DISPLAY={display}");
        Error::runtime(match failure {
            Failure::TimedOut => {
                format!("xdotool timed out while mirroring the screenshot cursor {target}")
            }
            Failure::Failed(detail) => {
                format!("xdotool failed to mirror the screenshot cursor {target}: {detail}")
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cursor_is_blended_at_its_hotspot_and_clipped() {
        let mut image = Image { width: 2, height: 1, data: [100, 100, 100, 255].repeat(2) };
        let cursor = GetCursorImageReply {
            x: 0,
            y: 0,
            width: 2,
            height: 1,
            xhot: 1,
            yhot: 0,
            // The left pixel falls off the screen; the right one is half-transparent red.
            cursor_image: vec![0xff00_ff00, 0x8080_0000],
            ..Default::default()
        };
        draw_cursor(&mut image, &cursor);
        assert_eq!(image.data, [177, 49, 49, 255, 100, 100, 100, 255]);
    }
}
