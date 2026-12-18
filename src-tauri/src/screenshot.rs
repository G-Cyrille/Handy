//! Screenshot context for AI post-processing.
//!
//! When the "screenshot context" setting is on, the post-processing shortcut
//! grabs either the monitor under the cursor or every active monitor *before*
//! the recording overlay appears. With `VisitedMonitors`, every active monitor
//! is grabbed up front and the cursor is tracked until recording stops so only
//! the monitors the cursor visited are encoded and sent. Multi-monitor captures
//! keep a detailed panorama for history and send each monitor to the LLM as a
//! separate image, so adding displays does not reduce the readable resolution of
//! each one. An optional enlarged pointer marks the cursor at capture time in
//! both outputs. The JPEG bytes are only written to disk next to the WAV once
//! the history entry is saved, so cancelled or empty recordings leave no file
//! behind.
//!
//! Capture itself is macOS-only for now; other platforms return no capture and
//! the pipeline transparently stays text-only.

use crate::settings::ScreenshotCaptureScope;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::{replace, resize, FilterType};
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use log::{debug, error, warn};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Longest edge of each image sent to the LLM, in pixels.
pub const MAX_EDGE: u32 = 1600;
/// JPEG quality used for the encoded screenshot.
pub const JPEG_QUALITY: u8 = 80;
/// Polling interval (~60 Hz) for tracking cursor movement, clicks, and visited monitors.
const CURSOR_POLL_INTERVAL: Duration = Duration::from_millis(16);
/// Minimum squared cursor movement (in logical points) before appending a new trail point.
const MIN_TRAIL_STEP_SQ: f64 = 4.0;
/// Upper bound on stored trail points so long dictations keep bounded memory.
const MAX_TRAIL_POINTS: usize = 10_000;
/// Upper bound on stored click markers per dictation.
const MAX_TRAIL_CLICKS: usize = 256;

const TRAIL_LINE_COLOR: [u8; 3] = [255, 122, 0];
const LEFT_CLICK_COLOR: [u8; 3] = [255, 65, 0];
const RIGHT_CLICK_COLOR: [u8; 3] = [155, 75, 255];
const OTHER_CLICK_COLOR: [u8; 3] = [0, 185, 175];

const LAYER_NONE: u8 = 0;
const LAYER_LEFT_RIPPLE: u8 = 1;
const LAYER_RIGHT_RIPPLE: u8 = 2;
const LAYER_OTHER_RIPPLE: u8 = 3;
const LAYER_TRAIL: u8 = 4;
const LAYER_END_DOT: u8 = 5;
const LAYER_LEFT_RING: u8 = 6;
const LAYER_RIGHT_RING: u8 = 7;
const LAYER_OTHER_RING: u8 = 8;

/// A display's rectangle in the virtual desktop's logical coordinate space.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MonitorBounds {
    x: i32,
    y: i32,
    logical_width: u32,
    logical_height: u32,
}

/// One display capture and its rectangle in the virtual desktop's logical
/// coordinate space. The raw image can use a higher pixel density on Retina
/// displays; composition normalizes it to the logical rectangle first.
struct MonitorCapture {
    x: i32,
    y: i32,
    logical_width: u32,
    logical_height: u32,
    image: RgbaImage,
}

impl MonitorCapture {
    fn bounds(&self) -> MonitorBounds {
        MonitorBounds {
            x: self.x,
            y: self.y,
            logical_width: self.logical_width,
            logical_height: self.logical_height,
        }
    }
}

/// Find the monitor containing `cursor` in logical desktop coordinates.
///
/// Uses half-open `[x, x + width) × [y, y + height)` bounds first so shared
/// borders between adjacent displays never double-match, and falls back to the
/// nearest non-empty display for points sitting on an outer edge.
fn monitor_index_at_point(monitors: &[MonitorBounds], cursor: (f64, f64)) -> Option<usize> {
    let (cx, cy) = cursor;
    if let Some(index) = monitors.iter().position(|monitor| {
        if monitor.logical_width == 0 || monitor.logical_height == 0 {
            return false;
        }
        let left = f64::from(monitor.x);
        let top = f64::from(monitor.y);
        let right = left + f64::from(monitor.logical_width);
        let bottom = top + f64::from(monitor.logical_height);
        cx >= left && cx < right && cy >= top && cy < bottom
    }) {
        return Some(index);
    }

    monitors
        .iter()
        .enumerate()
        .filter(|(_, monitor)| monitor.logical_width > 0 && monitor.logical_height > 0)
        .min_by(|(_, a), (_, b)| {
            squared_distance_to_monitor(a, cursor)
                .total_cmp(&squared_distance_to_monitor(b, cursor))
        })
        .map(|(index, _)| index)
}

fn squared_distance_to_monitor(monitor: &MonitorBounds, cursor: (f64, f64)) -> f64 {
    let left = f64::from(monitor.x);
    let top = f64::from(monitor.y);
    let right = left + f64::from(monitor.logical_width);
    let bottom = top + f64::from(monitor.logical_height);
    let clamped_x = cursor.0.clamp(left, right);
    let clamped_y = cursor.1.clamp(top, bottom);
    let dx = cursor.0 - clamped_x;
    let dy = cursor.1 - clamped_y;
    dx * dx + dy * dy
}

fn record_cursor_position(
    monitors: &[MonitorBounds],
    visited: &mut Vec<usize>,
    cursor: (f64, f64),
) {
    if let Some(index) = monitor_index_at_point(monitors, cursor) {
        if !visited.contains(&index) {
            visited.push(index);
        }
    }
}

/// Filter captured monitors to the ones visited by the cursor, preserving
/// first-visit order, and fall back to the first monitor when none matched.
fn filter_monitors_in_visit_order(
    monitors: Vec<MonitorCapture>,
    visited: &[usize],
) -> Vec<MonitorCapture> {
    if monitors.is_empty() {
        return Vec::new();
    }

    let mut slots: Vec<Option<MonitorCapture>> = monitors.into_iter().map(Some).collect();
    let mut selected = Vec::with_capacity(visited.len().min(slots.len()));
    for &index in visited {
        if let Some(capture) = slots.get_mut(index).and_then(Option::take) {
            selected.push(capture);
        }
    }

    if selected.is_empty() {
        if let Some(first) = slots.into_iter().flatten().next() {
            selected.push(first);
        }
    }

    selected
}

#[cfg(test)]
fn select_visited_monitors(
    monitors: Vec<MonitorCapture>,
    visited: &[usize],
) -> Option<RawScreenshot> {
    let selected = filter_monitors_in_visit_order(monitors, visited);
    match selected.len() {
        0 => None,
        1 => Some(RawScreenshot::Single(
            selected.into_iter().next().unwrap().image,
        )),
        _ => Some(RawScreenshot::Multiple(selected)),
    }
}

/// Draw an enlarged mouse pointer with its hotspot at the captured position.
/// Scale it for both the per-monitor LLM image and the logical-size panorama.
fn mark_cursor(monitor: &mut MonitorCapture, cursor: (f64, f64)) {
    let local_x = cursor.0 - f64::from(monitor.x);
    let local_y = cursor.1 - f64::from(monitor.y);
    if !(0.0..f64::from(monitor.logical_width)).contains(&local_x)
        || !(0.0..f64::from(monitor.logical_height)).contains(&local_y)
    {
        return;
    }
    let (width, height) = monitor.image.dimensions();
    if width == 0 || height == 0 {
        return;
    }
    let tip = (
        local_x * f64::from(width) / f64::from(monitor.logical_width),
        local_y * f64::from(height) / f64::from(monitor.logical_height),
    );
    let scale = (f64::from(width.max(height)) / f64::from(MAX_EDGE))
        .max(f64::from(width) / f64::from(monitor.logical_width))
        .max(f64::from(height) / f64::from(monitor.logical_height))
        .max(1.0);
    let points = [
        (0.0, 0.0),
        (0.0, 30.0),
        (8.0, 23.0),
        (14.0, 36.0),
        (20.0, 33.0),
        (14.0, 21.0),
        (25.0, 21.0),
    ]
    .map(|(x, y)| (tip.0 + x * scale, tip.1 + y * scale));
    let min_x = tip.0.max(0.0) as u32;
    let min_y = tip.1.max(0.0) as u32;
    let max_x = ((tip.0 + 26.0 * scale).ceil() as u32).min(width - 1);
    let max_y = ((tip.1 + 37.0 * scale).ceil() as u32).min(height - 1);
    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let mut inside = false;
            for i in 0..points.len() {
                let (ax, ay) = points[i];
                let (bx, by) = points[(i + 1) % points.len()];
                if (ay > f64::from(y)) != (by > f64::from(y))
                    && f64::from(x) < (bx - ax) * (f64::from(y) - ay) / (by - ay) + ax
                {
                    inside = !inside;
                }
            }
            if inside {
                monitor.image.put_pixel(x, y, Rgba([20, 20, 20, 255]));
            }
        }
    }
    for i in 0..points.len() {
        draw_segment(
            &mut monitor.image,
            points[i],
            points[(i + 1) % points.len()],
            1.5 * scale,
            Rgba([255, 255, 255, 255]),
        );
    }
}

/// Clip the field's desktop rectangle to each display before converting to pixels.
fn mark_focused_field(monitor: &mut MonitorCapture, bounds: (f64, f64, f64, f64)) {
    let (x, y, width, height) = bounds;
    let left = (x - f64::from(monitor.x)).max(0.0);
    let top = (y - f64::from(monitor.y)).max(0.0);
    let right = (x + width - f64::from(monitor.x)).min(f64::from(monitor.logical_width));
    let bottom = (y + height - f64::from(monitor.y)).min(f64::from(monitor.logical_height));
    if left >= right || top >= bottom || monitor.image.width() == 0 || monitor.image.height() == 0 {
        return;
    }
    let sx = f64::from(monitor.image.width()) / f64::from(monitor.logical_width);
    let sy = f64::from(monitor.image.height()) / f64::from(monitor.logical_height);
    let points = [
        (left * sx, top * sy),
        (right * sx - 1.0, top * sy),
        (right * sx - 1.0, bottom * sy - 1.0),
        (left * sx, bottom * sy - 1.0),
    ];
    let scale = sx
        .max(sy)
        .max(f64::from(monitor.image.width().max(monitor.image.height())) / f64::from(MAX_EDGE));
    for (radius, color) in [
        (3.0 * scale, Rgba([255, 255, 255, 255])),
        (1.5 * scale, Rgba([230, 40, 70, 255])),
    ] {
        for i in 0..4 {
            draw_segment(
                &mut monitor.image,
                points[i],
                points[(i + 1) % 4],
                radius,
                color,
            );
        }
    }
}

/// Per-pixel layer mask so semi-transparent dashes, joints, and click rings
/// blend cleanly onto the screenshot exactly once per pixel without darkening
/// at segment overlaps.
struct TrailMask {
    width: u32,
    height: u32,
    layers: Vec<u8>,
    dirty_min_x: u32,
    dirty_min_y: u32,
    dirty_max_x: u32,
    dirty_max_y: u32,
    has_dirty: bool,
}

impl TrailMask {
    fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            layers: vec![LAYER_NONE; (width as usize).saturating_mul(height as usize)],
            dirty_min_x: width,
            dirty_min_y: height,
            dirty_max_x: 0,
            dirty_max_y: 0,
            has_dirty: false,
        }
    }

    #[inline]
    fn mark_dirty_rect(&mut self, min_x: u32, min_y: u32, max_x: u32, max_y: u32) {
        if !self.has_dirty {
            self.dirty_min_x = min_x;
            self.dirty_min_y = min_y;
            self.dirty_max_x = max_x;
            self.dirty_max_y = max_y;
            self.has_dirty = true;
        } else {
            self.dirty_min_x = self.dirty_min_x.min(min_x);
            self.dirty_min_y = self.dirty_min_y.min(min_y);
            self.dirty_max_x = self.dirty_max_x.max(max_x);
            self.dirty_max_y = self.dirty_max_y.max(max_y);
        }
    }

    #[inline]
    fn put(&mut self, x: u32, y: u32, layer: u8) {
        let idx = (y as usize) * (self.width as usize) + (x as usize);
        if layer > self.layers[idx] {
            self.layers[idx] = layer;
        }
    }

    fn draw_segment(&mut self, start: (f64, f64), end: (f64, f64), radius: f64, layer: u8) {
        let w = f64::from(self.width);
        let h = f64::from(self.height);
        if w == 0.0 || h == 0.0 {
            return;
        }
        let seg_min_x = start.0.min(end.0) - radius;
        let seg_max_x = start.0.max(end.0) + radius;
        let seg_min_y = start.1.min(end.1) - radius;
        let seg_max_y = start.1.max(end.1) + radius;
        if seg_max_x < 0.0 || seg_min_x >= w || seg_max_y < 0.0 || seg_min_y >= h {
            return;
        }
        let min_x = seg_min_x.floor().max(0.0) as u32;
        let max_x = seg_max_x.ceil().min(w - 1.0) as u32;
        let min_y = seg_min_y.floor().max(0.0) as u32;
        let max_y = seg_max_y.ceil().min(h - 1.0) as u32;
        self.mark_dirty_rect(min_x, min_y, max_x, max_y);

        let vx = end.0 - start.0;
        let vy = end.1 - start.1;
        let squared_length = vx * vx + vy * vy;
        let radius_sq = radius * radius;
        let narrow_x = vy.abs() > 1e-6;
        for y in min_y..=max_y {
            let yf = f64::from(y);
            let (row_min_x, row_max_x) = if narrow_x {
                let t0 = ((yf - radius - start.1) / vy).clamp(0.0, 1.0);
                let t1 = ((yf + radius - start.1) / vy).clamp(0.0, 1.0);
                let x0 = start.0 + t0 * vx;
                let x1 = start.0 + t1 * vx;
                let lo = (x0.min(x1) - radius).floor().max(f64::from(min_x)) as u32;
                let hi = (x0.max(x1) + radius).ceil().min(f64::from(max_x)) as u32;
                (lo, hi)
            } else {
                (min_x, max_x)
            };
            let py = yf - start.1;
            for x in row_min_x..=row_max_x {
                let px = f64::from(x) - start.0;
                let t = if squared_length > 1e-9 {
                    ((px * vx + py * vy) / squared_length).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let dx = px - t * vx;
                let dy = py - t * vy;
                if dx * dx + dy * dy <= radius_sq {
                    self.put(x, y, layer);
                }
            }
        }
    }

    fn draw_ring(&mut self, center: (f64, f64), radius: f64, half_thickness: f64, layer: u8) {
        let w = f64::from(self.width);
        let h = f64::from(self.height);
        if w == 0.0 || h == 0.0 {
            return;
        }
        let outer = radius + half_thickness;
        let inner = (radius - half_thickness).max(0.0);
        let min_xf = center.0 - outer;
        let max_xf = center.0 + outer;
        let min_yf = center.1 - outer;
        let max_yf = center.1 + outer;
        if max_xf < 0.0 || min_xf >= w || max_yf < 0.0 || min_yf >= h {
            return;
        }
        let min_x = min_xf.floor().max(0.0) as u32;
        let max_x = max_xf.ceil().min(w - 1.0) as u32;
        let min_y = min_yf.floor().max(0.0) as u32;
        let max_y = max_yf.ceil().min(h - 1.0) as u32;
        self.mark_dirty_rect(min_x, min_y, max_x, max_y);

        let inner_sq = inner * inner;
        let outer_sq = outer * outer;
        for y in min_y..=max_y {
            let dy = f64::from(y) - center.1;
            let dy_sq = dy * dy;
            for x in min_x..=max_x {
                let dx = f64::from(x) - center.0;
                let dist_sq = dx * dx + dy_sq;
                if dist_sq >= inner_sq && dist_sq <= outer_sq {
                    self.put(x, y, layer);
                }
            }
        }
    }

    fn blend_onto(&self, image: &mut RgbaImage) {
        if !self.has_dirty {
            return;
        }
        let width = self.width as usize;
        let pixels = image.as_mut();
        for y in self.dirty_min_y..=self.dirty_max_y {
            let row = (y as usize) * width;
            for x in self.dirty_min_x..=self.dirty_max_x {
                let idx = row + (x as usize);
                let layer = self.layers[idx];
                let Some((rgb, alpha)) = trail_layer_style(layer) else {
                    continue;
                };
                let offset = idx * 4;
                let inv = 255 - u16::from(alpha);
                let a = u16::from(alpha);
                pixels[offset] =
                    ((u16::from(rgb[0]) * a + u16::from(pixels[offset]) * inv + 127) / 255) as u8;
                pixels[offset + 1] =
                    ((u16::from(rgb[1]) * a + u16::from(pixels[offset + 1]) * inv + 127) / 255)
                        as u8;
                pixels[offset + 2] =
                    ((u16::from(rgb[2]) * a + u16::from(pixels[offset + 2]) * inv + 127) / 255)
                        as u8;
                pixels[offset + 3] = 255;
            }
        }
    }
}

fn trail_layer_style(layer: u8) -> Option<([u8; 3], u8)> {
    match layer {
        LAYER_LEFT_RIPPLE => Some((LEFT_CLICK_COLOR, 92)), // ~36%
        LAYER_RIGHT_RIPPLE => Some((RIGHT_CLICK_COLOR, 92)),
        LAYER_OTHER_RIPPLE => Some((OTHER_CLICK_COLOR, 92)),
        LAYER_TRAIL => Some((TRAIL_LINE_COLOR, 158)), // ~62%
        LAYER_END_DOT => Some((TRAIL_LINE_COLOR, 184)), // ~72%
        LAYER_LEFT_RING => Some((LEFT_CLICK_COLOR, 209)), // ~82%
        LAYER_RIGHT_RING => Some((RIGHT_CLICK_COLOR, 209)),
        LAYER_OTHER_RING => Some((OTHER_CLICK_COLOR, 209)),
        _ => None,
    }
}

fn rasterize_dashed_polyline(
    mask: &mut TrailMask,
    points: &[(f64, f64)],
    radius: f64,
    dash_len: f64,
    gap_len: f64,
    layer: u8,
) {
    if points.len() < 2 || dash_len <= 0.0 || gap_len <= 0.0 {
        return;
    }
    let mut in_dash = true;
    let mut phase_remaining = dash_len;

    for window in points.windows(2) {
        let a = window[0];
        let b = window[1];
        let dx = b.0 - a.0;
        let dy = b.1 - a.1;
        let seg_len = dx.hypot(dy);
        if seg_len < 1e-6 {
            continue;
        }
        let mut walked = 0.0;
        while walked < seg_len {
            let seg_remaining = seg_len - walked;
            if phase_remaining <= seg_remaining {
                let next_walked = walked + phase_remaining;
                if in_dash {
                    let t0 = walked / seg_len;
                    let t1 = next_walked / seg_len;
                    mask.draw_segment(
                        (a.0 + dx * t0, a.1 + dy * t0),
                        (a.0 + dx * t1, a.1 + dy * t1),
                        radius,
                        layer,
                    );
                }
                walked = next_walked;
                in_dash = !in_dash;
                phase_remaining = if in_dash { dash_len } else { gap_len };
            } else {
                if in_dash {
                    let t0 = walked / seg_len;
                    mask.draw_segment((a.0 + dx * t0, a.1 + dy * t0), b, radius, layer);
                }
                phase_remaining -= seg_remaining;
                break;
            }
        }
    }
}

/// Draw the recorded cursor path and click markers onto `monitor`.
///
/// The path is rendered as a thin, semi-transparent dashed line and clicks as
/// hollow concentric ripples so text and UI labels underneath stay legible.
/// Segments crossing monitor boundaries clip smoothly at the image edges.
fn mark_cursor_trail(monitor: &mut MonitorCapture, trail: &[(f64, f64)], clicks: &[CursorClick]) {
    if trail.len() < 2 && clicks.is_empty() {
        return;
    }
    let (width, height) = monitor.image.dimensions();
    if width == 0 || height == 0 || monitor.logical_width == 0 || monitor.logical_height == 0 {
        return;
    }
    let sx = f64::from(width) / f64::from(monitor.logical_width);
    let sy = f64::from(height) / f64::from(monitor.logical_height);
    let scale = sx
        .max(sy)
        .max(f64::from(width.max(height)) / f64::from(MAX_EDGE))
        .max(1.0);
    let to_pixels = |pos: (f64, f64)| -> (f64, f64) {
        (
            (pos.0 - f64::from(monitor.x)) * sx,
            (pos.1 - f64::from(monitor.y)) * sy,
        )
    };

    let mut mask = TrailMask::new(width, height);

    if trail.len() >= 2 {
        let pixel_points: Vec<(f64, f64)> = trail.iter().copied().map(to_pixels).collect();
        rasterize_dashed_polyline(
            &mut mask,
            &pixel_points,
            0.85 * scale,
            7.5 * scale,
            6.5 * scale,
            LAYER_TRAIL,
        );
        let end_point = *pixel_points.last().unwrap();
        mask.draw_segment(end_point, end_point, 2.2 * scale, LAYER_END_DOT);
    }

    for click in clicks {
        let center = to_pixels(click.position);
        let (ripple_layer, ring_layer) = match click.kind {
            ClickKind::Left => (LAYER_LEFT_RIPPLE, LAYER_LEFT_RING),
            ClickKind::Right => (LAYER_RIGHT_RIPPLE, LAYER_RIGHT_RING),
            ClickKind::Other => (LAYER_OTHER_RIPPLE, LAYER_OTHER_RING),
        };
        mask.draw_ring(center, 14.0 * scale, 0.65 * scale, ripple_layer);
        mask.draw_ring(center, 9.0 * scale, 1.0 * scale, ring_layer);
    }

    mask.blend_onto(&mut monitor.image);
}

fn draw_segment(
    image: &mut RgbaImage,
    start: (f64, f64),
    end: (f64, f64),
    radius: f64,
    color: Rgba<u8>,
) {
    let w = f64::from(image.width());
    let h = f64::from(image.height());
    if w == 0.0 || h == 0.0 {
        return;
    }
    let seg_min_x = start.0.min(end.0) - radius;
    let seg_max_x = start.0.max(end.0) + radius;
    let seg_min_y = start.1.min(end.1) - radius;
    let seg_max_y = start.1.max(end.1) + radius;
    if seg_max_x < 0.0 || seg_min_x >= w || seg_max_y < 0.0 || seg_min_y >= h {
        return;
    }
    let min_x = seg_min_x.floor().max(0.0) as u32;
    let max_x = seg_max_x.ceil().min(w - 1.0) as u32;
    let min_y = seg_min_y.floor().max(0.0) as u32;
    let max_y = seg_max_y.ceil().min(h - 1.0) as u32;
    let vx = end.0 - start.0;
    let vy = end.1 - start.1;
    let squared_length = vx * vx + vy * vy;
    let radius_sq = radius * radius;
    let narrow_x = vy.abs() > 1e-6;
    for y in min_y..=max_y {
        let yf = f64::from(y);
        let (row_min_x, row_max_x) = if narrow_x {
            let t0 = ((yf - radius - start.1) / vy).clamp(0.0, 1.0);
            let t1 = ((yf + radius - start.1) / vy).clamp(0.0, 1.0);
            let x0 = start.0 + t0 * vx;
            let x1 = start.0 + t1 * vx;
            let lo = (x0.min(x1) - radius).floor().max(f64::from(min_x)) as u32;
            let hi = (x0.max(x1) + radius).ceil().min(f64::from(max_x)) as u32;
            (lo, hi)
        } else {
            (min_x, max_x)
        };
        let py = yf - start.1;
        for x in row_min_x..=row_max_x {
            let px = f64::from(x) - start.0;
            let t = if squared_length > 1e-9 {
                ((px * vx + py * vy) / squared_length).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let dx = px - t * vx;
            let dy = py - t * vy;
            if dx * dx + dy * dy <= radius_sq {
                image.put_pixel(x, y, color);
            }
        }
    }
}

/// A screenshot ready to be sent to an LLM and persisted with a history entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedScreenshot {
    jpeg: Vec<u8>,
    llm_jpegs: Vec<Vec<u8>>,
}

impl CapturedScreenshot {
    /// Keep every explicitly attached capture in a single multimodal request.
    pub fn append_capture(&mut self, other: Self) {
        if self.llm_jpegs.is_empty() {
            self.llm_jpegs.push(self.jpeg.clone());
        }
        if other.llm_jpegs.is_empty() {
            self.llm_jpegs.push(other.jpeg);
        } else {
            self.llm_jpegs.extend(other.llm_jpegs);
        }
    }

    /// Wrap previously persisted JPEG bytes (history retry). Returns `None`
    /// when the bytes do not decode as a JPEG, so a corrupt file degrades to a
    /// text-only request instead of a rejected one.
    pub fn from_jpeg(bytes: Vec<u8>) -> Option<Self> {
        match image::load_from_memory_with_format(&bytes, ImageFormat::Jpeg) {
            Ok(_) => Some(Self {
                jpeg: bytes,
                llm_jpegs: Vec::new(),
            }),
            Err(err) => {
                warn!("Stored screenshot is not a valid JPEG: {err}");
                None
            }
        }
    }

    /// Persist separate monitor images beside the panorama for history and retries.
    pub fn save_monitor_images(&self, panorama_path: &std::path::Path) -> Result<(), String> {
        if self.llm_jpegs.is_empty() {
            return Ok(());
        }
        let images: Vec<_> = self
            .llm_jpegs
            .iter()
            .map(|jpeg| BASE64.encode(jpeg))
            .collect();
        let bytes = serde_json::to_vec(&images).map_err(|err| err.to_string())?;
        std::fs::write(panorama_path.with_extension("images.json"), bytes)
            .map_err(|err| err.to_string())
    }

    /// Older entries have only a panorama. Missing or corrupt sidecars use that fallback.
    pub fn load_monitor_images(&mut self, panorama_path: &std::path::Path) {
        let load = || -> Option<Vec<Vec<u8>>> {
            let bytes = std::fs::read(panorama_path.with_extension("images.json")).ok()?;
            let images: Vec<String> = serde_json::from_slice(&bytes).ok()?;
            images
                .into_iter()
                .map(|encoded| {
                    let jpeg = BASE64.decode(encoded).ok()?;
                    image::load_from_memory_with_format(&jpeg, ImageFormat::Jpeg).ok()?;
                    Some(jpeg)
                })
                .collect()
        };
        self.llm_jpegs = load().unwrap_or_default();
    }

    /// Panorama first, followed by individual monitors when several were captured.
    pub fn history_data_urls(&self) -> Vec<String> {
        let mut images = vec![self.data_url()];
        if self.llm_jpegs.len() > 1 {
            images.extend(self.llm_data_urls());
        }
        images
    }

    pub fn history_image(&self, index: usize) -> Option<&[u8]> {
        if index == 0 {
            Some(&self.jpeg)
        } else if self.llm_jpegs.len() > 1 {
            self.llm_jpegs.get(index - 1).map(Vec::as_slice)
        } else {
            None
        }
    }

    pub fn jpeg(&self) -> &[u8] {
        &self.jpeg
    }

    /// Individual monitor JPEGs when several were captured, or the single capture.
    pub fn llm_jpegs(&self) -> Vec<&[u8]> {
        if self.llm_jpegs.is_empty() {
            vec![&self.jpeg]
        } else {
            self.llm_jpegs.iter().map(Vec::as_slice).collect()
        }
    }

    /// `data:` URL for the persisted panorama.
    pub fn data_url(&self) -> String {
        format!("data:image/jpeg;base64,{}", BASE64.encode(&self.jpeg))
    }

    /// One `data:` URL per monitor for OpenAI-compatible `image_url` parts.
    /// Older history entries without a monitor sidecar fall back to the panorama.
    pub fn llm_data_urls(&self) -> Vec<String> {
        let images = if self.llm_jpegs.is_empty() {
            std::slice::from_ref(&self.jpeg)
        } else {
            self.llm_jpegs.as_slice()
        };
        images
            .iter()
            .map(|jpeg| format!("data:image/jpeg;base64,{}", BASE64.encode(jpeg)))
            .collect()
    }
}

/// Dimensions after fitting `(width, height)` inside a `max_edge` square while
/// keeping the aspect ratio. Images that already fit are returned unchanged.
fn fitted_dimensions(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest <= max_edge {
        return (width, height);
    }
    let scale = f64::from(max_edge) / f64::from(longest);
    (
        ((f64::from(width) * scale).round() as u32).max(1),
        ((f64::from(height) * scale).round() as u32).max(1),
    )
}

fn encode_jpeg(image: RgbaImage, max_edge: u32) -> Result<Vec<u8>, String> {
    let (width, height) = image.dimensions();
    if width == 0 || height == 0 {
        return Err("captured image is empty".to_string());
    }

    let (target_width, target_height) = fitted_dimensions(width, height, max_edge);
    let image = DynamicImage::ImageRgba8(image);
    let rgb = if (target_width, target_height) == (width, height) {
        image.to_rgb8()
    } else {
        image
            .resize_exact(target_width, target_height, FilterType::Triangle)
            .to_rgb8()
    };

    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, JPEG_QUALITY)
        .encode_image(&rgb)
        .map_err(|err| format!("JPEG encoding failed: {err}"))?;

    Ok(jpeg)
}

/// Downscale a single raw capture to `MAX_EDGE` and encode it as JPEG.
pub fn encode_screenshot(image: RgbaImage) -> Result<CapturedScreenshot, String> {
    Ok(CapturedScreenshot {
        jpeg: encode_jpeg(image, MAX_EDGE)?,
        llm_jpegs: Vec::new(),
    })
}

/// Compose monitor captures according to their virtual desktop positions.
/// The canvas is allocated at the final LLM resolution, which avoids creating
/// a very large intermediate image for Retina or many-monitor setups.
fn compose_monitors(monitors: &[MonitorCapture]) -> Result<RgbaImage, String> {
    if monitors.is_empty() {
        return Err("no active monitors found".to_string());
    }

    let min_x = monitors
        .iter()
        .map(|monitor| i64::from(monitor.x))
        .min()
        .unwrap_or_default();
    let min_y = monitors
        .iter()
        .map(|monitor| i64::from(monitor.y))
        .min()
        .unwrap_or_default();
    let max_x = monitors
        .iter()
        .map(|monitor| i64::from(monitor.x) + i64::from(monitor.logical_width))
        .max()
        .unwrap_or_default();
    let max_y = monitors
        .iter()
        .map(|monitor| i64::from(monitor.y) + i64::from(monitor.logical_height))
        .max()
        .unwrap_or_default();
    let virtual_width =
        u32::try_from(max_x - min_x).map_err(|_| "virtual desktop width is invalid".to_string())?;
    let virtual_height = u32::try_from(max_y - min_y)
        .map_err(|_| "virtual desktop height is invalid".to_string())?;
    if virtual_width == 0 || virtual_height == 0 {
        return Err("virtual desktop is empty".to_string());
    }

    let monitor_count = u32::try_from(monitors.len()).unwrap_or(u32::MAX);
    let panorama_max_edge = MAX_EDGE.saturating_mul(monitor_count);
    let (canvas_width, canvas_height) =
        fitted_dimensions(virtual_width, virtual_height, panorama_max_edge);
    let mut canvas = RgbaImage::from_pixel(canvas_width, canvas_height, Rgba([0, 0, 0, 255]));

    for monitor in monitors {
        let left = ((i64::from(monitor.x) - min_x) * i64::from(canvas_width)
            / i64::from(virtual_width)) as u32;
        let top = ((i64::from(monitor.y) - min_y) * i64::from(canvas_height)
            / i64::from(virtual_height)) as u32;
        let right = ((i64::from(monitor.x) - min_x + i64::from(monitor.logical_width))
            * i64::from(canvas_width)
            / i64::from(virtual_width)) as u32;
        let bottom = ((i64::from(monitor.y) - min_y + i64::from(monitor.logical_height))
            * i64::from(canvas_height)
            / i64::from(virtual_height)) as u32;
        let width = right.saturating_sub(left).max(1);
        let height = bottom.saturating_sub(top).max(1);
        if monitor.image.dimensions() == (width, height) {
            replace(&mut canvas, &monitor.image, i64::from(left), i64::from(top));
        } else {
            let normalized = resize(&monitor.image, width, height, FilterType::Triangle);
            replace(&mut canvas, &normalized, i64::from(left), i64::from(top));
        }
    }

    Ok(canvas)
}

/// Downscale a captured monitor image to `MAX_EDGE` ahead of stop time so
/// trail painting, panorama composition, and JPEG encoding run on compact
/// buffers instead of full Retina framebuffers.
fn downscale_monitor_to_max_edge(mut monitor: MonitorCapture) -> MonitorCapture {
    let (width, height) = monitor.image.dimensions();
    let (target_width, target_height) = fitted_dimensions(width, height, MAX_EDGE);
    if (target_width, target_height) != (width, height) {
        monitor.image = resize(
            &monitor.image,
            target_width,
            target_height,
            FilterType::Triangle,
        );
    }
    monitor
}

enum RawScreenshot {
    Single(RgbaImage),
    Multiple(Vec<MonitorCapture>),
}

impl RawScreenshot {
    fn image_count(&self) -> usize {
        match self {
            Self::Single(_) => 1,
            Self::Multiple(monitors) => monitors.len(),
        }
    }
}

fn encode_capture(raw: RawScreenshot) -> Result<CapturedScreenshot, String> {
    match raw {
        RawScreenshot::Single(image) => encode_screenshot(image),
        RawScreenshot::Multiple(monitors) => {
            let monitor_count = u32::try_from(monitors.len()).unwrap_or(u32::MAX);
            let panorama_max_edge = MAX_EDGE.saturating_mul(monitor_count);
            let panorama = compose_monitors(&monitors)?;

            std::thread::scope(|scope| {
                let panorama_handle = scope.spawn(|| encode_jpeg(panorama, panorama_max_edge));
                let monitor_handles: Vec<_> = monitors
                    .into_iter()
                    .map(|monitor| scope.spawn(move || encode_jpeg(monitor.image, MAX_EDGE)))
                    .collect();

                let jpeg = panorama_handle
                    .join()
                    .map_err(|_| "panorama encoding thread panicked".to_string())??;
                let mut llm_jpegs = Vec::with_capacity(monitor_handles.len());
                for handle in monitor_handles {
                    let encoded = handle
                        .join()
                        .map_err(|_| "monitor encoding thread panicked".to_string())??;
                    llm_jpegs.push(encoded);
                }
                Ok(CapturedScreenshot { jpeg, llm_jpegs })
            })
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ClickCounts {
    left: u32,
    right: u32,
    other: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClickKind {
    Left,
    Right,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct CursorClick {
    position: (f64, f64),
    kind: ClickKind,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct CursorSample {
    position: (f64, f64),
    clicks: ClickCounts,
}

#[derive(Default)]
struct CursorTrackState {
    visited: Vec<usize>,
    trail: Vec<(f64, f64)>,
    clicks: Vec<CursorClick>,
    last_click_counts: Option<ClickCounts>,
}

struct CursorTrackResult {
    visited: Vec<usize>,
    trail: Vec<(f64, f64)>,
    clicks: Vec<CursorClick>,
}

impl CursorTrackState {
    fn record_sample(
        &mut self,
        bounds: &[MonitorBounds],
        sample: CursorSample,
        record_trail: bool,
        is_initial: bool,
    ) {
        record_cursor_position(bounds, &mut self.visited, sample.position);
        if !record_trail {
            return;
        }

        let mut click_detected = false;
        if let Some(prev) = self.last_click_counts {
            if !is_initial {
                for (changed, kind) in [
                    (sample.clicks.left != prev.left, ClickKind::Left),
                    (sample.clicks.right != prev.right, ClickKind::Right),
                    (sample.clicks.other != prev.other, ClickKind::Other),
                ] {
                    if changed && self.clicks.len() < MAX_TRAIL_CLICKS {
                        self.clicks.push(CursorClick {
                            position: sample.position,
                            kind,
                        });
                        click_detected = true;
                    }
                }
            }
        }
        self.last_click_counts = Some(sample.clicks);

        if self.trail.len() < MAX_TRAIL_POINTS {
            let should_push = match self.trail.last() {
                None => true,
                Some(&(lx, ly)) => {
                    let dx = sample.position.0 - lx;
                    let dy = sample.position.1 - ly;
                    let dist_sq = dx * dx + dy * dy;
                    dist_sq >= MIN_TRAIL_STEP_SQ || (click_detected && dist_sq > 0.0)
                }
            };
            if should_push {
                self.trail.push(sample.position);
            }
        }
    }
}

struct RawCapture {
    raw: RawScreenshot,
    initial_sample: Option<CursorSample>,
}

#[cfg(target_os = "macos")]
fn current_cursor_sample() -> Option<CursorSample> {
    use objc2_core_graphics::{CGEvent, CGEventSource, CGEventSourceStateID, CGEventType};

    let event = CGEvent::new(None)?;
    let cursor = CGEvent::location(Some(&event));
    let state = CGEventSourceStateID::CombinedSessionState;
    let clicks = ClickCounts {
        left: CGEventSource::counter_for_event_type(state, CGEventType::LeftMouseDown),
        right: CGEventSource::counter_for_event_type(state, CGEventType::RightMouseDown),
        other: CGEventSource::counter_for_event_type(state, CGEventType::OtherMouseDown),
    };
    Some(CursorSample {
        position: (cursor.x, cursor.y),
        clicks,
    })
}

#[cfg(not(target_os = "macos"))]
fn current_cursor_sample() -> Option<CursorSample> {
    None
}

/// Polls the cursor position and click counters during recording.
struct CursorTracker {
    stop_signal: Arc<(Mutex<bool>, Condvar)>,
    state: Arc<Mutex<CursorTrackState>>,
    bounds: Vec<MonitorBounds>,
    record_trail: bool,
    handle: Option<JoinHandle<()>>,
}

impl CursorTracker {
    fn start(
        bounds: Vec<MonitorBounds>,
        initial_sample: Option<CursorSample>,
        record_trail: bool,
    ) -> Self {
        Self::start_with_sampler(
            bounds,
            initial_sample,
            record_trail,
            CURSOR_POLL_INTERVAL,
            current_cursor_sample,
        )
    }

    fn start_with_sampler<F>(
        bounds: Vec<MonitorBounds>,
        initial_sample: Option<CursorSample>,
        record_trail: bool,
        poll_interval: Duration,
        sampler: F,
    ) -> Self
    where
        F: Fn() -> Option<CursorSample> + Send + 'static,
    {
        let mut initial_state = CursorTrackState::default();
        if let Some(sample) = initial_sample {
            initial_state.record_sample(&bounds, sample, record_trail, true);
        }

        let stop_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let state = Arc::new(Mutex::new(initial_state));

        let thread_stop = Arc::clone(&stop_signal);
        let thread_state = Arc::clone(&state);
        let thread_bounds = bounds.clone();
        let handle = std::thread::Builder::new()
            .name("screenshot-cursor-tracker".into())
            .spawn(move || {
                let (lock, cvar) = &*thread_stop;
                let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*stopped {
                    let (guard, _) = cvar
                        .wait_timeout(stopped, poll_interval)
                        .unwrap_or_else(|e| e.into_inner());
                    stopped = guard;
                    if *stopped {
                        break;
                    }
                    drop(stopped);
                    if let Some(sample) = sampler() {
                        let mut guard = thread_state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.record_sample(&thread_bounds, sample, record_trail, false);
                    }
                    stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                }
            })
            .ok();

        Self {
            stop_signal,
            state,
            bounds,
            record_trail,
            handle,
        }
    }

    fn signal_stop(&self) {
        let (lock, cvar) = &*self.stop_signal;
        let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
        *stopped = true;
        cvar.notify_all();
    }

    fn finish(mut self, final_sample: Option<CursorSample>) -> CursorTrackResult {
        self.signal_stop();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sample) = final_sample {
            state.record_sample(&self.bounds, sample, self.record_trail, false);
        }
        CursorTrackResult {
            visited: std::mem::take(&mut state.visited),
            trail: std::mem::take(&mut state.trail),
            clicks: std::mem::take(&mut state.clicks),
        }
    }
}

impl Drop for CursorTracker {
    fn drop(&mut self) {
        self.signal_stop();
    }
}

/// Grab the requested monitor scope as raw RGBA pixels.
///
/// Never prompts for permission: the Screen Recording check is a preflight, so
/// a hotkey press can't surface a system dialog. Permission is requested from
/// the settings UI when the user turns the feature on.
#[cfg(target_os = "macos")]
fn capture_screenshot(
    scope: ScreenshotCaptureScope,
    cursor_highlight: bool,
    cursor_trail: bool,
    focus_highlight: bool,
) -> Result<RawCapture, String> {
    use objc2_core_graphics::CGPreflightScreenCaptureAccess;

    if !CGPreflightScreenCaptureAccess() {
        return Err("Screen Recording permission not granted".to_string());
    }

    let focused_bounds = focus_highlight
        .then(crate::screenshot_focus::focused_text_bounds)
        .flatten();
    let initial_sample = current_cursor_sample();
    let cursor_position = initial_sample.map(|s| s.position).unwrap_or((0.0, 0.0));
    // When the cursor trail is enabled, draw the enlarged start pointer on top
    // of the finished trail at stop time rather than underneath it now.
    let draw_cursor_now = cursor_highlight && !cursor_trail;
    match scope {
        ScreenshotCaptureScope::CurrentMonitor => {
            let monitor =
                xcap::Monitor::from_point(cursor_position.0 as i32, cursor_position.1 as i32)
                    .map_err(|err| format!("no monitor under cursor: {err}"))?;
            let image = monitor
                .capture_image()
                .map_err(|err| format!("monitor capture failed: {err}"))?;
            if !draw_cursor_now && !cursor_trail && focused_bounds.is_none() {
                return Ok(RawCapture {
                    raw: RawScreenshot::Single(image),
                    initial_sample,
                });
            }
            let mut capture = MonitorCapture {
                x: monitor.x().map_err(|err| err.to_string())?,
                y: monitor.y().map_err(|err| err.to_string())?,
                logical_width: monitor.width().map_err(|err| err.to_string())?,
                logical_height: monitor.height().map_err(|err| err.to_string())?,
                image,
            };
            if let Some(bounds) = focused_bounds {
                mark_focused_field(&mut capture, bounds);
            }
            if draw_cursor_now {
                mark_cursor(&mut capture, cursor_position);
            }
            let raw = if cursor_trail {
                RawScreenshot::Multiple(vec![capture])
            } else {
                RawScreenshot::Single(capture.image)
            };
            Ok(RawCapture {
                raw,
                initial_sample,
            })
        }
        ScreenshotCaptureScope::AllMonitors | ScreenshotCaptureScope::VisitedMonitors => {
            let monitors = xcap::Monitor::all()
                .map_err(|err| format!("failed to list active monitors: {err}"))?;
            let mut capture_threads = Vec::with_capacity(monitors.len());
            for monitor in monitors {
                let x = monitor
                    .x()
                    .map_err(|err| format!("failed to read monitor x position: {err}"))?;
                let y = monitor
                    .y()
                    .map_err(|err| format!("failed to read monitor y position: {err}"))?;
                let logical_width = monitor
                    .width()
                    .map_err(|err| format!("failed to read monitor width: {err}"))?;
                let logical_height = monitor
                    .height()
                    .map_err(|err| format!("failed to read monitor height: {err}"))?;
                capture_threads.push(std::thread::spawn(move || {
                    let image = monitor
                        .capture_image()
                        .map_err(|err| format!("monitor capture failed: {err}"))?;
                    let mut capture = MonitorCapture {
                        x,
                        y,
                        logical_width,
                        logical_height,
                        image,
                    };
                    if let Some(bounds) = focused_bounds {
                        mark_focused_field(&mut capture, bounds);
                    }
                    if draw_cursor_now {
                        mark_cursor(&mut capture, cursor_position);
                    }
                    Ok::<_, String>(capture)
                }));
            }

            // Join every worker before returning, even after one failed, so no
            // late capture can include the overlay that appears next.
            let mut captures = Vec::with_capacity(capture_threads.len());
            let mut first_error = None;
            for thread in capture_threads {
                match thread.join() {
                    Ok(Ok(capture)) => captures.push(capture),
                    Ok(Err(err)) => {
                        first_error.get_or_insert(err);
                    }
                    Err(_) => {
                        first_error
                            .get_or_insert_with(|| "monitor capture thread panicked".to_string());
                    }
                }
            }
            match first_error {
                Some(err) => Err(err),
                None => Ok(RawCapture {
                    raw: RawScreenshot::Multiple(captures),
                    initial_sample,
                }),
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn capture_screenshot(
    _scope: ScreenshotCaptureScope,
    _cursor_highlight: bool,
    _cursor_trail: bool,
    _focus_highlight: bool,
) -> Result<RawCapture, String> {
    Err("screenshot capture is not supported on this platform".to_string())
}

fn spawn_encode(raw: RawScreenshot) -> PendingScreenshot {
    let processing_started = Instant::now();
    let handle = std::thread::spawn(move || match encode_capture(raw) {
        Ok(screenshot) => {
            debug!(
                "Screenshot context composed and encoded to {} bytes in {:?}",
                screenshot.jpeg.len(),
                processing_started.elapsed()
            );
            Some(screenshot)
        }
        Err(err) => {
            warn!("Screenshot context dropped: {err}");
            None
        }
    });
    PendingScreenshot(handle)
}

/// Encoding work still running for the current dictation.
pub struct PendingScreenshot(JoinHandle<Option<CapturedScreenshot>>);

impl PendingScreenshot {
    /// Wait for encoding to finish. Blocks the calling thread.
    pub fn wait(self) -> Option<CapturedScreenshot> {
        match self.0.join() {
            Ok(screenshot) => screenshot,
            Err(_) => {
                error!("Screenshot encoding thread panicked");
                None
            }
        }
    }
}

struct DeferredCapture {
    /// Pre-downscaled monitors running in parallel while the user speaks so
    /// stop-time trail painting and JPEG encoding work on 1600px buffers.
    monitors: Vec<JoinHandle<MonitorCapture>>,
    has_all_monitors: bool,
    filter_to_visited: bool,
    draw_cursor_trail: bool,
    cursor_highlight: bool,
    initial_cursor: Option<(f64, f64)>,
    tracker: CursorTracker,
}

enum PendingCapture {
    Encoded {
        pending: PendingScreenshot,
        has_all_monitors: bool,
    },
    Deferred(DeferredCapture),
}

/// Per-dictation screenshot state, managed by Tauri.
///
/// `begin_capture` grabs the displays synchronously so it completes before the
/// overlay shows. Multi-monitor grabs run in parallel. When neither
/// `VisitedMonitors` nor cursor-trail recording is active, composition,
/// resizing, and encoding start immediately on a worker thread. Otherwise raw
/// monitors stay buffered while a lightweight tracker records visited displays,
/// cursor movement, and clicks; on stop, `take_pending` finishes tracking and
/// runs filtering, trail painting, and encoding on a background thread.
/// Cancellation calls `discard`, which stops tracking immediately and drops any
/// unencoded buffers or encoding handle so nothing from an abandoned dictation
/// reaches the LLM or the disk.
#[derive(Default)]
pub struct ScreenshotContext {
    pending: Mutex<Option<PendingCapture>>,
}

impl ScreenshotContext {
    pub fn new() -> Self {
        Self::default()
    }

    /// Capture the requested monitor scope and start encoding or cursor
    /// tracking. Failures are logged and leave no pending capture (text-only
    /// post-processing).
    pub fn begin_capture(
        &self,
        scope: ScreenshotCaptureScope,
        cursor_highlight: bool,
        cursor_trail: bool,
        focus_highlight: bool,
    ) {
        let started = Instant::now();
        let capture =
            match capture_screenshot(scope, cursor_highlight, cursor_trail, focus_highlight) {
                Ok(capture) => capture,
                Err(err) => {
                    warn!("Screenshot context skipped: {err}");
                    self.discard();
                    return;
                }
            };
        debug!(
            "Captured {} raw screenshot image(s) ({scope:?}, cursor_trail={cursor_trail}) in {:?}",
            capture.raw.image_count(),
            started.elapsed()
        );

        let has_all_monitors = scope != ScreenshotCaptureScope::CurrentMonitor;
        let filter_to_visited = scope == ScreenshotCaptureScope::VisitedMonitors;
        let next = match capture.raw {
            RawScreenshot::Multiple(monitors)
                if cursor_trail || (filter_to_visited && monitors.len() > 1) =>
            {
                let bounds: Vec<MonitorBounds> =
                    monitors.iter().map(MonitorCapture::bounds).collect();
                let tracker = CursorTracker::start(bounds, capture.initial_sample, cursor_trail);
                let prescaled: Vec<JoinHandle<MonitorCapture>> = monitors
                    .into_iter()
                    .map(|monitor| {
                        std::thread::spawn(move || downscale_monitor_to_max_edge(monitor))
                    })
                    .collect();
                PendingCapture::Deferred(DeferredCapture {
                    monitors: prescaled,
                    has_all_monitors,
                    filter_to_visited,
                    draw_cursor_trail: cursor_trail,
                    cursor_highlight,
                    initial_cursor: capture.initial_sample.map(|s| s.position),
                    tracker,
                })
            }
            RawScreenshot::Multiple(mut monitors) if filter_to_visited && monitors.len() == 1 => {
                let single = RawScreenshot::Single(monitors.remove(0).image);
                PendingCapture::Encoded {
                    pending: spawn_encode(single),
                    has_all_monitors: true,
                }
            }
            raw => PendingCapture::Encoded {
                pending: spawn_encode(raw),
                has_all_monitors,
            },
        };

        if self.replace_pending(Some(next)).is_some() {
            debug!("Replaced a pending screenshot from a dictation that never stopped");
        }
    }

    /// Whether the active capture already holds every display from before the
    /// overlay appeared (true for both `AllMonitors` and `VisitedMonitors`).
    pub fn has_all_monitors_capture(&self) -> bool {
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        matches!(
            &*pending,
            Some(
                PendingCapture::Encoded {
                    has_all_monitors: true,
                    ..
                } | PendingCapture::Deferred(DeferredCapture {
                    has_all_monitors: true,
                    ..
                })
            )
        )
    }

    /// Hand the pending capture (if any) to the caller. The context is empty
    /// afterwards. For `VisitedMonitors` or cursor-trail captures, tracking
    /// stops here and filtering, trail rendering, and encoding run in the
    /// background.
    pub fn take_pending(&self) -> Option<PendingScreenshot> {
        self.take_pending_inner(false)
    }

    /// Hand the pending capture (if any) to the caller, keeping every captured
    /// monitor if a `VisitedMonitors` capture is active (e.g. after rotating
    /// into T3 Code mode mid-recording).
    pub fn take_pending_all(&self) -> Option<PendingScreenshot> {
        self.take_pending_inner(true)
    }

    fn take_pending_inner(&self, include_all_captured: bool) -> Option<PendingScreenshot> {
        let pending = self.replace_pending(None)?;
        match pending {
            PendingCapture::Encoded { pending, .. } => Some(pending),
            PendingCapture::Deferred(deferred) => {
                let filter_to_visited = deferred.filter_to_visited && !include_all_captured;
                let total = deferred.monitors.len();
                let track_result = if filter_to_visited || deferred.draw_cursor_trail {
                    let final_sample = current_cursor_sample();
                    let result = deferred.tracker.finish(final_sample);
                    debug!(
                        "Finished cursor tracking: visited {}/{} monitor(s), {} trail point(s), {} click(s)",
                        result.visited.len(),
                        total,
                        result.trail.len(),
                        result.clicks.len()
                    );
                    Some(result)
                } else {
                    drop(deferred.tracker);
                    None
                };

                let processing_started = Instant::now();
                let handle = std::thread::spawn(move || {
                    let ready_monitors: Vec<MonitorCapture> = deferred
                        .monitors
                        .into_iter()
                        .filter_map(|handle| match handle.join() {
                            Ok(monitor) => Some(monitor),
                            Err(_) => {
                                error!("Screenshot pre-downscale thread panicked");
                                None
                            }
                        })
                        .collect();
                    let mut monitors = if filter_to_visited {
                        let visited = track_result
                            .as_ref()
                            .map(|r| r.visited.as_slice())
                            .unwrap_or(&[]);
                        filter_monitors_in_visit_order(ready_monitors, visited)
                    } else {
                        ready_monitors
                    };
                    if monitors.is_empty() {
                        return None;
                    }
                    if deferred.draw_cursor_trail {
                        if let Some(ref result) = track_result {
                            for monitor in &mut monitors {
                                mark_cursor_trail(monitor, &result.trail, &result.clicks);
                            }
                        }
                        if deferred.cursor_highlight {
                            if let Some(cursor) = deferred.initial_cursor {
                                for monitor in &mut monitors {
                                    mark_cursor(monitor, cursor);
                                }
                            }
                        }
                    }
                    let raw = if monitors.len() == 1 {
                        RawScreenshot::Single(monitors.into_iter().next().unwrap().image)
                    } else {
                        RawScreenshot::Multiple(monitors)
                    };
                    match encode_capture(raw) {
                        Ok(screenshot) => {
                            debug!(
                                "Screenshot context composed and encoded to {} bytes in {:?}",
                                screenshot.jpeg.len(),
                                processing_started.elapsed()
                            );
                            Some(screenshot)
                        }
                        Err(err) => {
                            warn!("Screenshot context dropped: {err}");
                            None
                        }
                    }
                });
                Some(PendingScreenshot(handle))
            }
        }
    }

    /// Forget any pending capture. Does not wait for the encoder: the thread
    /// detaches and its result is dropped when it finishes.
    pub fn discard(&self) {
        if self.replace_pending(None).is_some() {
            debug!("Discarded pending screenshot context");
        }
    }

    fn replace_pending(&self, next: Option<PendingCapture>) -> Option<PendingCapture> {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::replace(&mut *pending, next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn solid_image(width: u32, height: u32) -> RgbaImage {
        RgbaImage::from_pixel(width, height, Rgba([40, 120, 200, 255]))
    }

    #[test]
    fn monitor_sidecar_roundtrip_and_legacy_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("capture.jpg");
        let capture = CapturedScreenshot {
            jpeg: encode_jpeg(solid_image(200, 100), MAX_EDGE).unwrap(),
            llm_jpegs: vec![encode_jpeg(solid_image(100, 100), MAX_EDGE).unwrap(); 2],
        };
        capture.save_monitor_images(&path).unwrap();
        let mut restored = CapturedScreenshot::from_jpeg(capture.jpeg.clone()).unwrap();
        restored.load_monitor_images(&path);
        assert_eq!(restored, capture);
        assert_eq!(restored.history_data_urls().len(), 3);
        assert!(restored.history_image(3).is_none());
        std::fs::write(path.with_extension("images.json"), b"corrupt").unwrap();
        restored.load_monitor_images(&path);
        assert_eq!(restored.history_data_urls().len(), 1);
        assert_eq!(restored.llm_data_urls(), vec![restored.data_url()]);
        std::fs::remove_file(path.with_extension("images.json")).unwrap();
        restored.load_monitor_images(&path);
        assert_eq!(restored.history_data_urls().len(), 1);
    }

    #[test]
    fn focused_field_clips_to_retina_monitor_without_filling_the_field() {
        let mut monitor = MonitorCapture {
            x: -800,
            y: 0,
            logical_width: 800,
            logical_height: 600,
            image: solid_image(1600, 1200),
        };
        let original = monitor.image.clone();
        mark_focused_field(&mut monitor, (10.0, 20.0, 100.0, 100.0));
        assert_eq!(monitor.image, original);
        mark_focused_field(&mut monitor, (-850.0, 100.0, 200.0, 100.0));
        assert_eq!(monitor.image.get_pixel(100, 200), &Rgba([230, 40, 70, 255]));
        assert_eq!(
            monitor.image.get_pixel(100, 300),
            original.get_pixel(100, 300)
        );
    }

    #[test]
    fn cursor_highlight_maps_retina_and_negative_desktop_coordinates() {
        let mut monitor = MonitorCapture {
            x: -800,
            y: -200,
            logical_width: 800,
            logical_height: 600,
            image: solid_image(1600, 1200),
        };
        let original = monitor.image.clone();
        mark_cursor(&mut monitor, (0.0, 100.0));
        assert_eq!(monitor.image, original, "cursor on another display");
        mark_cursor(&mut monitor, (-600.0, -50.0));
        assert_eq!(
            monitor.image.get_pixel(400, 300),
            &Rgba([255, 255, 255, 255])
        );
        assert_eq!(
            monitor.image.get_pixel(1200, 900),
            original.get_pixel(1200, 900)
        );
    }

    #[test]
    fn cursor_highlight_survives_panorama_and_llm_encoding() {
        let mut monitor = MonitorCapture {
            x: 0,
            y: 0,
            logical_width: 800,
            logical_height: 600,
            image: solid_image(3200, 2400),
        };
        mark_cursor(&mut monitor, (400.0, 300.0));
        let screenshot = encode_capture(RawScreenshot::Multiple(vec![monitor])).unwrap();
        for jpeg in [&screenshot.jpeg, &screenshot.llm_jpegs[0]] {
            let decoded = image::load_from_memory(jpeg).unwrap().to_rgb8();
            assert!(
                decoded
                    .pixels()
                    .filter(|p| p[0] < 40 && p[1] < 40 && p[2] < 40)
                    .count()
                    > 100
            );
            assert!(
                decoded
                    .pixels()
                    .filter(|p| p[0] > 200 && p[1] > 200 && p[2] > 200)
                    .count()
                    > 50
            );
        }
    }

    #[test]
    fn fitted_dimensions_scales_longest_edge_to_max() {
        assert_eq!(fitted_dimensions(3840, 2160, MAX_EDGE), (1600, 900));
        assert_eq!(fitted_dimensions(2000, 4000, MAX_EDGE), (800, 1600));
        assert_eq!(fitted_dimensions(5120, 2880, MAX_EDGE), (1600, 900));
    }

    #[test]
    fn fitted_dimensions_keeps_small_images() {
        assert_eq!(fitted_dimensions(1600, 1000, MAX_EDGE), (1600, 1000));
        assert_eq!(fitted_dimensions(800, 600, MAX_EDGE), (800, 600));
    }

    #[test]
    fn encode_screenshot_downscales_and_produces_jpeg() {
        let screenshot = encode_screenshot(solid_image(3200, 2000)).unwrap();

        assert!(screenshot.jpeg().starts_with(&[0xFF, 0xD8]));
        let decoded =
            image::load_from_memory_with_format(screenshot.jpeg(), ImageFormat::Jpeg).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (1600, 1000));
    }

    #[test]
    fn encode_screenshot_rejects_empty_image() {
        assert!(encode_screenshot(RgbaImage::new(0, 0)).is_err());
    }

    #[test]
    fn compose_monitors_preserves_layout_with_negative_coordinates() {
        let left = MonitorCapture {
            x: -100,
            y: 0,
            logical_width: 100,
            logical_height: 100,
            image: RgbaImage::from_pixel(200, 200, Rgba([255, 0, 0, 255])),
        };
        let right = MonitorCapture {
            x: 0,
            y: 25,
            logical_width: 200,
            logical_height: 100,
            image: RgbaImage::from_pixel(200, 100, Rgba([0, 0, 255, 255])),
        };

        let composed = compose_monitors(&[left, right]).unwrap();

        assert_eq!(composed.dimensions(), (300, 125));
        assert_eq!(composed.get_pixel(50, 50), &Rgba([255, 0, 0, 255]));
        assert_eq!(composed.get_pixel(150, 75), &Rgba([0, 0, 255, 255]));
        assert_eq!(composed.get_pixel(150, 10), &Rgba([0, 0, 0, 255]));
    }

    #[test]
    fn compose_monitors_allocates_one_max_edge_per_display() {
        let monitors = vec![MonitorCapture {
            x: 0,
            y: 0,
            logical_width: 6000,
            logical_height: 2000,
            image: solid_image(3000, 1000),
        }];

        assert_eq!(
            compose_monitors(&monitors).unwrap().dimensions(),
            (1600, 533)
        );

        let monitors = vec![
            MonitorCapture {
                x: 0,
                y: 0,
                logical_width: 3000,
                logical_height: 1000,
                image: solid_image(3000, 1000),
            },
            MonitorCapture {
                x: 3000,
                y: 0,
                logical_width: 3000,
                logical_height: 1000,
                image: solid_image(3000, 1000),
            },
            MonitorCapture {
                x: 6000,
                y: 0,
                logical_width: 3000,
                logical_height: 1000,
                image: solid_image(3000, 1000),
            },
        ];
        assert_eq!(
            compose_monitors(&monitors).unwrap().dimensions(),
            (4800, 533)
        );
    }

    #[test]
    fn multi_monitor_capture_keeps_detailed_panorama_and_separate_llm_images() {
        let raw = RawScreenshot::Multiple(
            [0, 4000, 8000]
                .into_iter()
                .map(|x| MonitorCapture {
                    x,
                    y: 0,
                    logical_width: 4000,
                    logical_height: 3000,
                    image: solid_image(3200, 1800),
                })
                .collect(),
        );

        let screenshot = encode_capture(raw).unwrap();
        let panorama =
            image::load_from_memory_with_format(screenshot.jpeg(), ImageFormat::Jpeg).unwrap();
        assert_eq!((panorama.width(), panorama.height()), (4800, 1200));
        assert_eq!(screenshot.llm_jpegs.len(), 3);
        for jpeg in &screenshot.llm_jpegs {
            let monitor = image::load_from_memory_with_format(jpeg, ImageFormat::Jpeg).unwrap();
            assert_eq!((monitor.width(), monitor.height()), (1600, 900));
        }
    }

    #[test]
    fn data_url_is_base64_jpeg() {
        let screenshot = encode_screenshot(solid_image(10, 10)).unwrap();
        let url = screenshot.data_url();
        let encoded = url.strip_prefix("data:image/jpeg;base64,").unwrap();
        assert_eq!(BASE64.decode(encoded).unwrap(), screenshot.jpeg());
    }

    #[test]
    fn from_jpeg_accepts_encoded_output_and_rejects_garbage() {
        let screenshot = encode_screenshot(solid_image(10, 10)).unwrap();
        assert_eq!(
            CapturedScreenshot::from_jpeg(screenshot.jpeg().to_vec()),
            Some(screenshot)
        );
        assert!(CapturedScreenshot::from_jpeg(b"not a jpeg".to_vec()).is_none());
    }

    #[test]
    fn context_hands_out_pending_capture_once() {
        let context = ScreenshotContext::new();
        assert!(context.take_pending().is_none());

        let handle = std::thread::spawn(|| encode_screenshot(solid_image(10, 10)).ok());
        context.replace_pending(Some(PendingCapture::Encoded {
            pending: PendingScreenshot(handle),
            has_all_monitors: false,
        }));

        let pending = context.take_pending().expect("pending capture");
        assert!(context.take_pending().is_none());
        assert!(pending.wait().is_some());
    }

    #[test]
    fn discard_drops_pending_capture() {
        let context = ScreenshotContext::new();
        let handle = std::thread::spawn(|| encode_screenshot(solid_image(10, 10)).ok());
        context.replace_pending(Some(PendingCapture::Encoded {
            pending: PendingScreenshot(handle),
            has_all_monitors: false,
        }));

        context.discard();
        assert!(context.take_pending().is_none());
    }

    #[test]
    fn monitor_index_at_point_handles_negative_coords_shared_borders_and_outer_edges() {
        let monitors = vec![
            MonitorBounds {
                x: -1440,
                y: 0,
                logical_width: 1440,
                logical_height: 900,
            },
            MonitorBounds {
                x: 0,
                y: 0,
                logical_width: 1920,
                logical_height: 1080,
            },
            MonitorBounds {
                x: 1920,
                y: 0,
                logical_width: 1920,
                logical_height: 1080,
            },
        ];

        assert_eq!(monitor_index_at_point(&monitors, (-720.0, 450.0)), Some(0));
        // Shared border between monitor 0 and monitor 1 belongs to monitor 1
        assert_eq!(monitor_index_at_point(&monitors, (0.0, 450.0)), Some(1));
        assert_eq!(monitor_index_at_point(&monitors, (-0.1, 450.0)), Some(0));
        // Shared border between monitor 1 and monitor 2 belongs to monitor 2
        assert_eq!(monitor_index_at_point(&monitors, (1920.0, 100.0)), Some(2));
        // Outer right edge of monitor 2 falls back to nearest monitor (2)
        assert_eq!(monitor_index_at_point(&monitors, (3840.0, 1080.0)), Some(2));
        assert_eq!(monitor_index_at_point(&[], (10.0, 10.0)), None);
    }

    #[test]
    fn select_visited_monitors_filters_preserves_order_and_collapses_single() {
        let make_monitors = || {
            vec![
                MonitorCapture {
                    x: 0,
                    y: 0,
                    logical_width: 100,
                    logical_height: 100,
                    image: RgbaImage::from_pixel(100, 100, Rgba([255, 0, 0, 255])),
                },
                MonitorCapture {
                    x: 100,
                    y: 0,
                    logical_width: 100,
                    logical_height: 100,
                    image: RgbaImage::from_pixel(100, 100, Rgba([0, 255, 0, 255])),
                },
                MonitorCapture {
                    x: 200,
                    y: 0,
                    logical_width: 100,
                    logical_height: 100,
                    image: RgbaImage::from_pixel(100, 100, Rgba([0, 0, 255, 255])),
                },
            ]
        };

        // Only monitor 1 visited -> single image (no multi-image sidecar)
        let single_raw = select_visited_monitors(make_monitors(), &[1]).unwrap();
        assert_eq!(single_raw.image_count(), 1);
        let single = encode_capture(single_raw).unwrap();
        assert!(single.llm_jpegs.is_empty());

        // Monitor 2 then monitor 0 visited (with duplicates ignored) -> 2 monitors in visit order
        let multi_raw = select_visited_monitors(make_monitors(), &[2, 0, 2]).unwrap();
        assert_eq!(multi_raw.image_count(), 2);
        let multi = encode_capture(multi_raw).unwrap();
        assert_eq!(multi.llm_jpegs.len(), 2);
        let first = image::load_from_memory(&multi.llm_jpegs[0])
            .unwrap()
            .to_rgb8();
        let second = image::load_from_memory(&multi.llm_jpegs[1])
            .unwrap()
            .to_rgb8();
        assert!(
            first.get_pixel(50, 50)[2] > 200,
            "screen 1 should be blue (monitor 2)"
        );
        assert!(
            second.get_pixel(50, 50)[0] > 200,
            "screen 2 should be red (monitor 0)"
        );

        // Empty visited list falls back to first captured monitor rather than dropping capture
        let fallback_raw = select_visited_monitors(make_monitors(), &[]).unwrap();
        assert_eq!(fallback_raw.image_count(), 1);
    }

    #[test]
    fn cursor_tracker_records_initial_polled_and_final_monitors_deduplicated() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let bounds = vec![
            MonitorBounds {
                x: 0,
                y: 0,
                logical_width: 1000,
                logical_height: 1000,
            },
            MonitorBounds {
                x: 1000,
                y: 0,
                logical_width: 1000,
                logical_height: 1000,
            },
            MonitorBounds {
                x: 2000,
                y: 0,
                logical_width: 1000,
                logical_height: 1000,
            },
        ];

        let step = Arc::new(AtomicUsize::new(0));
        let step_clone = Arc::clone(&step);
        let base_clicks = ClickCounts {
            left: 10,
            right: 2,
            other: 0,
        };
        let tracker = CursorTracker::start_with_sampler(
            bounds,
            Some(CursorSample {
                position: (100.0, 100.0),
                clicks: base_clicks,
            }),
            true,
            Duration::from_millis(5),
            move || {
                let n = step_clone.fetch_add(1, Ordering::SeqCst);
                match n {
                    0 => Some(CursorSample {
                        position: (1500.0, 500.0), // monitor 1 + left click
                        clicks: ClickCounts {
                            left: 11,
                            right: 2,
                            other: 0,
                        },
                    }),
                    1 => Some(CursorSample {
                        position: (1500.5, 500.5), // jitter < 2px, no click -> ignored
                        clicks: ClickCounts {
                            left: 11,
                            right: 2,
                            other: 0,
                        },
                    }),
                    _ => Some(CursorSample {
                        position: (200.0, 200.0), // back to monitor 0 + right click
                        clicks: ClickCounts {
                            left: 11,
                            right: 3,
                            other: 0,
                        },
                    }),
                }
            },
        );

        // Wait until at least three polls have run
        let deadline = Instant::now() + Duration::from_secs(1);
        while step.load(Ordering::SeqCst) < 3 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }

        // Final cursor lands on monitor 2
        let result = tracker.finish(Some(CursorSample {
            position: (2500.0, 100.0),
            clicks: ClickCounts {
                left: 11,
                right: 3,
                other: 0,
            },
        }));
        assert_eq!(result.visited, vec![0, 1, 2]);
        assert_eq!(
            result.trail,
            vec![
                (100.0, 100.0),
                (1500.0, 500.0),
                (200.0, 200.0),
                (2500.0, 100.0),
            ]
        );
        assert_eq!(
            result.clicks,
            vec![
                CursorClick {
                    position: (1500.0, 500.0),
                    kind: ClickKind::Left,
                },
                CursorClick {
                    position: (200.0, 200.0),
                    kind: ClickKind::Right,
                },
            ]
        );
    }

    #[test]
    fn cursor_trail_draws_dashed_translucent_segments_and_hollow_clicks() {
        let mut left = MonitorCapture {
            x: -800,
            y: 0,
            logical_width: 800,
            logical_height: 600,
            image: solid_image(1600, 1200),
        };
        let mut right = MonitorCapture {
            x: 0,
            y: 0,
            logical_width: 800,
            logical_height: 600,
            image: solid_image(1600, 1200),
        };
        let bg = *right.image.get_pixel(0, 0);
        let original_right = right.image.clone();

        // Stationary cursor with no clicks leaves the image untouched
        mark_cursor_trail(&mut right, &[(200.0, 200.0)], &[]);
        assert_eq!(right.image, original_right);

        // Path crossing from left monitor (-200, 300) into right monitor (200, 300),
        // with a left click at (-200, 300) and a right click at (200, 100) off the line.
        let trail = vec![(-200.0, 300.0), (200.0, 300.0)];
        let clicks = vec![
            CursorClick {
                position: (-200.0, 300.0),
                kind: ClickKind::Left,
            },
            CursorClick {
                position: (200.0, 100.0),
                kind: ClickKind::Right,
            },
        ];
        mark_cursor_trail(&mut left, &trail, &clicks);
        mark_cursor_trail(&mut right, &trail, &clicks);

        // Along the horizontal line on the right monitor (y = 600), dashing creates
        // BOTH painted translucent pixels (blended with bg, not solid) AND untouched gaps.
        let line_pixels: Vec<Rgba<u8>> =
            (40..360).map(|x| *right.image.get_pixel(x, 600)).collect();
        let painted_count = line_pixels.iter().filter(|&&p| p != bg).count();
        let gap_count = line_pixels.iter().filter(|&&p| p == bg).count();
        assert!(painted_count > 100, "expected visible dashes along trail");
        assert!(gap_count > 80, "expected open gaps between dashes");
        // Translucent blend preserves some of the underlying blue channel (bg[2] == 200)
        let first_painted = line_pixels.into_iter().find(|&p| p != bg).unwrap();
        assert!(
            first_painted[0] > bg[0] && first_painted[2] > 40,
            "trail pixel should be alpha-blended with background: {first_painted:?}"
        );

        // Right-click at (200, 100) -> pixel (400, 200), scale = 2.0:
        // Hollow center stays completely untouched so text underneath stays legible.
        assert_eq!(right.image.get_pixel(400, 200), &bg);
        // Inner ring at radius 9 * scale = 18 px -> pixel (418, 200) is blended with violet.
        let ring_pixel = *right.image.get_pixel(418, 200);
        assert_ne!(ring_pixel, bg);
        assert!(ring_pixel[0] > bg[0] && ring_pixel[2] > bg[2]);

        // Left monitor also receives its half of the cross-monitor trail and left-click ring.
        // Click at (-200, 300) -> pixel (1200, 600), ring at y = 600 - 18 = 582.
        let left_ring = *left.image.get_pixel(1200, 582);
        assert_ne!(left_ring, bg);
        assert!(left_ring[0] > bg[0]);

        // Far away pixel untouched
        assert_eq!(
            right.image.get_pixel(1200, 1000),
            original_right.get_pixel(1200, 1000)
        );
    }

    #[test]
    fn visited_context_reports_all_monitors_and_can_promote_to_all() {
        let context = ScreenshotContext::new();
        let monitors = vec![
            MonitorCapture {
                x: 0,
                y: 0,
                logical_width: 100,
                logical_height: 100,
                image: solid_image(100, 100),
            },
            MonitorCapture {
                x: 100,
                y: 0,
                logical_width: 100,
                logical_height: 100,
                image: solid_image(100, 100),
            },
        ];
        let bounds = monitors.iter().map(MonitorCapture::bounds).collect();
        let sample = CursorSample {
            position: (50.0, 50.0),
            clicks: ClickCounts::default(),
        };
        let tracker = CursorTracker::start_with_sampler(
            bounds,
            Some(sample),
            true,
            Duration::from_millis(50),
            move || Some(sample),
        );
        let prescaled = monitors
            .into_iter()
            .map(|monitor| std::thread::spawn(move || monitor))
            .collect();
        context.replace_pending(Some(PendingCapture::Deferred(DeferredCapture {
            monitors: prescaled,
            has_all_monitors: true,
            filter_to_visited: true,
            draw_cursor_trail: true,
            cursor_highlight: false,
            initial_cursor: Some((50.0, 50.0)),
            tracker,
        })));

        assert!(context.has_all_monitors_capture());
        // Requesting all captured displays (e.g. after cycling to T3 Code mode) keeps both
        let pending = context.take_pending_all().expect("pending capture");
        let screenshot = pending.wait().expect("encoded screenshot");
        assert_eq!(screenshot.llm_jpegs().len(), 2);
    }

    #[test]
    fn dashed_polyline_always_terminates_across_long_multi_screen_paths() {
        let mut mask = TrailMask::new(1600, 900);
        // Simulate a long rapid mouse sweep (> 50,000 px total length) with
        // non-integer coordinates that previously triggered floating-point ULP stalls.
        let mut points = Vec::with_capacity(2000);
        for i in 0..2000 {
            let x = ((i * 73) % 3840) as f64 + 0.137 * f64::from(i % 17);
            let y = ((i * 41) % 2160) as f64 + 0.293 * f64::from(i % 13);
            points.push((x, y));
        }
        let started = Instant::now();
        rasterize_dashed_polyline(&mut mask, &points, 0.85, 7.5, 6.5, LAYER_TRAIL);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "dashed polyline took too long: {:?}",
            started.elapsed()
        );
        assert!(mask.has_dirty);
    }
}
