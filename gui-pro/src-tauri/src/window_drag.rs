//! Moving the main window by the title bar the app draws itself.
//!
//! Tauri offers this as `data-tauri-drag-region`. From tao 0.38 on that way remembers a move it has
//! asked for until Windows reports the end of it. When the press is over before the request arrives (a
//! quick click, a tap of a finger), Windows never starts the move, no end is reported, and every later
//! move is refused until the app restarts. The request itself is one message to our own window, so the
//! app sends it without that memory.

use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, PostMessageW, HTCAPTION, WM_NCLBUTTONDOWN,
};

/// The position of the mouse as a window message carries it: x in the low half, y in the high one, both
/// signed, because a screen to the left of the main one has negative positions.
fn packed(x: i32, y: i32) -> isize {
    (u32::from(x as i16 as u16) | u32::from(y as i16 as u16) << 16) as i32 as isize
}

/// Tells Windows that the button was pressed on a title bar. Windows then moves the window, snaps it to
/// the edges of the screen and ends the move when the button is released.
#[tauri::command]
pub(crate) fn drag_window(window: tauri::WebviewWindow) {
    let Ok(handle) = window.hwnd() else { return };
    let mut at = POINT { x: 0, y: 0 };
    // SAFETY: plain calls with a window of this app and a place on this stack. A command that is not
    // `async` runs on the main thread, the one ReleaseCapture has to be called on.
    unsafe {
        GetCursorPos(&mut at);
        ReleaseCapture();
        PostMessageW(
            handle.0 as HWND,
            WM_NCLBUTTONDOWN,
            HTCAPTION as usize,
            packed(at.x, at.y),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_position_is_packed_as_windows_reads_it() {
        assert_eq!(packed(300, 18), 0x0012_012c);
        // GET_X_LPARAM and GET_Y_LPARAM read signed halves.
        let left_and_above = packed(-1500, -20);
        assert_eq!((left_and_above & 0xffff) as u16 as i16, -1500);
        assert_eq!((left_and_above >> 16) as u16 as i16, -20);
    }

    /// The two repairs that hold only as long as nobody takes them for ornament: the plate that must
    /// not take the keyboard, and the move that must not go through Tauri's own way.
    #[test]
    fn the_windows_are_built_and_moved_as_tried_in_a_real_window() {
        let lib = include_str!("lib.rs").replace('\r', "");
        let plate = lib
            .split("\"notification\",\n                tauri::WebviewUrl")
            .nth(1)
            .and_then(|rest| rest.split(".build()").next())
            .expect("the plate is built in lib.rs");
        assert!(plate.contains(".focusable(false)"), "{plate}");

        let own = include_str!("window_drag.rs");
        let code = own.split("#[cfg(test)]").next().unwrap_or_default();
        assert!(!code.contains("start_dragging"));
    }
}
