//! Keeps the main window inside the work area of its monitor.
//!
//! The window opens at its design size (`tauri.conf.json`, 900 x 1000 logical pixels) and the
//! window-state plugin restores the last size and position. On a short screen that window does not
//! fit: a 1366 x 768 laptop leaves a work area of about 728 logical pixels under the taskbar, and
//! 125-150 % scaling leaves less. Every reveal of the main window therefore shrinks it to the work
//! area and moves it back on screen; a screen that already fits the window leaves it unchanged, so
//! large screens keep the design size. The layout itself is height-fluid (each panel scrolls), so a
//! shorter window only shows less at once.
//!
//! All arithmetic is in physical pixels, the unit the monitor's work area and the window's outer
//! rectangle share, so mixed-DPI setups need no conversion beyond the minimum size.

/// A rectangle in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// The smallest window the layout is designed for, in logical pixels. A work area smaller than
/// this lowers the minimum to the work area, so the window can always be shown whole.
pub(crate) const MIN_WIDTH: f64 = 800.0;
pub(crate) const MIN_HEIGHT: f64 = 540.0;

/// Gap left between a shrunk window and the work-area edges, in logical pixels.
const EDGE_MARGIN: f64 = 8.0;

/// The window's minimum size for this work area: the design minimum, capped by the work area.
pub(crate) fn min_size(work: Rect, scale: f64) -> (u32, u32) {
    let width = ((MIN_WIDTH * scale).round() as u32).min(work.width);
    let height = ((MIN_HEIGHT * scale).round() as u32).min(work.height);
    (width.max(1), height.max(1))
}

/// Where the window goes: no larger than the work area (minus a small margin), never below the
/// minimum for this work area, and moved so that it lies wholly inside the work area. A window that
/// already fits is returned unchanged.
pub(crate) fn fit_rect(window: Rect, work: Rect, scale: f64) -> Rect {
    let margin = (EDGE_MARGIN * scale).round() as u32;
    let (min_width, min_height) = min_size(work, scale);
    let width = clamp_length(window.width, work.width, margin, min_width);
    let height = clamp_length(window.height, work.height, margin, min_height);
    let x = clamp_origin(window.x, work.x, work.width, width);
    let y = clamp_origin(window.y, work.y, work.height, height);
    Rect {
        x,
        y,
        width,
        height,
    }
}

/// A length that fits the work-area length: unchanged when it already fits, else the work area
/// minus the margins, but never below `min`.
fn clamp_length(length: u32, available: u32, margin: u32, min: u32) -> u32 {
    if length <= available {
        return length.max(min);
    }
    available.saturating_sub(2 * margin).max(min)
}

/// An origin that keeps `[origin, origin + length)` inside `[start, start + available)`.
fn clamp_origin(origin: i32, start: i32, available: u32, length: u32) -> i32 {
    let last = start + available as i32 - length as i32;
    origin.clamp(start, last.max(start))
}

/// Fit the main window to the work area of the monitor it is on (the primary one when it is on
/// none, for example after a second monitor was unplugged). Best-effort: a window-manager refusal
/// leaves the window as it was.
pub(crate) fn fit_main_window(win: &tauri::WebviewWindow) {
    let monitor = win
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| win.primary_monitor().ok().flatten());
    let (Some(monitor), Ok(position), Ok(size)) = (monitor, win.outer_position(), win.outer_size())
    else {
        return;
    };
    let scale = monitor.scale_factor();
    let area = monitor.work_area();
    let work = Rect {
        x: area.position.x,
        y: area.position.y,
        width: area.size.width,
        height: area.size.height,
    };
    let (min_width, min_height) = min_size(work, scale);
    let _ = win.set_min_size(Some(tauri::PhysicalSize::new(min_width, min_height)));
    let current = Rect {
        x: position.x,
        y: position.y,
        width: size.width,
        height: size.height,
    };
    let fitted = fit_rect(current, work, scale);
    if (fitted.width, fitted.height) != (current.width, current.height) {
        let _ = win.set_size(tauri::PhysicalSize::new(fitted.width, fitted.height));
    }
    if (fitted.x, fitted.y) != (current.x, current.y) {
        let _ = win.set_position(tauri::PhysicalPosition::new(fitted.x, fitted.y));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn a_large_screen_keeps_the_design_size_and_position() {
        let work = rect(0, 0, 1920, 1040);
        let window = rect(500, 20, 900, 1000);
        assert_eq!(fit_rect(window, work, 1.0), window);
    }

    #[test]
    fn a_1366x768_laptop_shrinks_the_window_to_the_work_area() {
        let work = rect(0, 0, 1366, 728);
        let fitted = fit_rect(rect(233, 0, 900, 1000), work, 1.0);
        assert_eq!(fitted, rect(233, 0, 900, 712));
    }

    #[test]
    fn scaling_is_applied_to_the_margin_in_physical_pixels() {
        // 1920 x 1080 at 150 %: the work area is 1032 physical pixels high, the design height
        // is 1500 physical pixels.
        let work = rect(0, 0, 1920, 1032);
        let fitted = fit_rect(rect(100, 0, 1350, 1500), work, 1.5);
        assert_eq!(fitted.height, 1032 - 2 * 12);
        assert_eq!(fitted.width, 1350);
    }

    #[test]
    fn a_window_hanging_below_the_work_area_is_moved_up() {
        let work = rect(0, 0, 1366, 728);
        let fitted = fit_rect(rect(200, 300, 900, 600), work, 1.0);
        assert_eq!(fitted, rect(200, 128, 900, 600));
    }

    #[test]
    fn a_window_left_of_the_work_area_is_moved_onto_it() {
        let work = rect(0, 0, 1366, 728);
        let fitted = fit_rect(rect(-500, -40, 900, 600), work, 1.0);
        assert_eq!(fitted, rect(0, 0, 900, 600));
    }

    #[test]
    fn a_secondary_monitor_with_negative_coordinates_is_respected() {
        let work = rect(-1366, 0, 1366, 728);
        let fitted = fit_rect(rect(-600, 400, 900, 1000), work, 1.0);
        assert_eq!(fitted, rect(-900, 16, 900, 712));
    }

    #[test]
    fn a_work_area_below_the_minimum_takes_the_whole_work_area() {
        // 1366 x 768 at 125 %: about 1093 x 582 logical; a smaller window must still fit whole.
        let work = rect(0, 0, 900, 500);
        assert_eq!(min_size(work, 1.0), (800, 500));
        let fitted = fit_rect(rect(0, 0, 900, 1000), work, 1.0);
        assert_eq!(fitted.height, 500);
        assert_eq!(fitted.y, 0);
    }

    #[test]
    fn a_window_smaller_than_the_minimum_is_grown_to_it() {
        let work = rect(0, 0, 1920, 1040);
        let fitted = fit_rect(rect(10, 10, 600, 300), work, 1.0);
        assert_eq!((fitted.width, fitted.height), (800, 540));
    }

    #[test]
    fn the_minimum_follows_the_scale_factor() {
        assert_eq!(min_size(rect(0, 0, 3840, 2100), 2.0), (1600, 1080));
    }
}
