//! Is the main window the one the user was in last?
//!
//! A click on the tray icon takes the focus off the main window before the app hears of the click,
//! so the focus cannot tell an open window from one that was left behind other windows. The stacking
//! order can: a window that becomes active goes on top of all ordinary windows, while the taskbar
//! and its list of hidden icons stay in a band of their own above them.

use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, RECT, TRUE};
use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, GWL_EXSTYLE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
};

/// One top-level window of the desktop, as far as the question goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stacked {
    whose: Whose,
    /// On this virtual desktop, neither hidden nor minimized nor empty.
    shown: bool,
    /// Always above the ordinary windows (the taskbar, a pinned player), a helper that no app counts
    /// as its window (the list of hidden icons, a palette), or unable to take the focus: its place
    /// says nothing about what the user was in.
    apart: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Whose {
    Main,
    /// Another window of this app: the notification plate, a file dialog.
    Ours,
    Other,
}

/// `windows` from the top of the desktop down: is the first one the user could have been in ours?
fn main_is_first(windows: &[Stacked]) -> bool {
    windows
        .iter()
        .find(|window| window.shown && !window.apart && window.whose != Whose::Ours)
        .is_some_and(|window| window.whose == Whose::Main)
}

/// True when the user was in the main window last. False when that cannot be told: the caller then
/// shows the window, which is the safe mistake.
pub(crate) fn main_window_was_used_last(main: &tauri::WebviewWindow) -> bool {
    main.hwnd()
        .is_ok_and(|main| main_is_first(&windows_from_the_top(main.0)))
}

struct Walk {
    main: HWND,
    windows: Vec<Stacked>,
}

fn windows_from_the_top(main: HWND) -> Vec<Stacked> {
    let mut walk = Walk {
        main,
        windows: Vec::new(),
    };
    // SAFETY: `add_window` runs only inside this call, and `walk` outlives it.
    unsafe { EnumWindows(Some(add_window), &mut walk as *mut Walk as LPARAM) };
    walk.windows
}

fn stands_apart(style: u32) -> bool {
    style & (WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) != 0
}

unsafe extern "system" fn add_window(window: HWND, walk: LPARAM) -> BOOL {
    let walk = &mut *(walk as *mut Walk);
    let mut process = 0;
    GetWindowThreadProcessId(window, &mut process);
    walk.windows.push(Stacked {
        whose: if window == walk.main {
            Whose::Main
        } else if process == std::process::id() {
            Whose::Ours
        } else {
            Whose::Other
        },
        shown: IsWindowVisible(window) != 0
            && IsIconic(window) == 0
            && has_an_area(window)
            && !is_cloaked(window),
        apart: stands_apart(GetWindowLongPtrW(window, GWL_EXSTYLE) as u32),
    });
    TRUE
}

unsafe fn has_an_area(window: HWND) -> bool {
    let mut area: RECT = std::mem::zeroed();
    GetWindowRect(window, &mut area) != 0 && area.right > area.left && area.bottom > area.top
}

/// Windows keeps the windows of other virtual desktops and of suspended apps "visible" but cloaked.
unsafe fn is_cloaked(window: HWND) -> bool {
    let mut cloaked = 0u32;
    let size = std::mem::size_of::<u32>() as u32;
    let read = DwmGetWindowAttribute(
        window,
        DWMWA_CLOAKED as u32,
        &mut cloaked as *mut u32 as *mut _,
        size,
    );
    read == 0 && cloaked != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn window(whose: Whose) -> Stacked {
        Stacked {
            whose,
            shown: true,
            apart: false,
        }
    }
    const MAIN: Stacked = window(Whose::Main);
    const OTHER: Stacked = window(Whose::Other);
    /// The taskbar has the focus at the moment of a tray click.
    const TASKBAR: Stacked = Stacked {
        apart: true,
        ..OTHER
    };
    const HIDDEN: Stacked = Stacked {
        shown: false,
        ..OTHER
    };

    #[test]
    fn the_window_the_user_was_in_is_the_first_one_under_the_taskbar() {
        assert!(main_is_first(&[TASKBAR, HIDDEN, MAIN, OTHER]));
    }

    #[test]
    fn an_open_window_behind_another_one_was_not_used_last() {
        assert!(!main_is_first(&[TASKBAR, OTHER, MAIN]));
    }

    #[test]
    fn the_other_windows_of_the_app_do_not_count() {
        let plate = window(Whose::Ours);
        assert!(main_is_first(&[plate, MAIN, OTHER]));
        assert!(!main_is_first(&[plate, OTHER, MAIN]));
    }

    #[test]
    fn a_main_window_that_is_not_on_the_screen_was_not_used_last() {
        let away = Stacked {
            shown: false,
            ..MAIN
        };
        assert!(!main_is_first(&[TASKBAR, away, OTHER]));
        assert!(!main_is_first(&[TASKBAR, away]));
        assert!(!main_is_first(&[]));
    }

    #[test]
    fn a_window_that_cannot_be_found_is_shown() {
        let desktop = windows_from_the_top(std::ptr::null_mut());
        assert!(!desktop.is_empty(), "Windows was asked");
        assert!(!main_is_first(&desktop));
    }

    #[test]
    fn windows_on_top_of_everything_and_helpers_stand_apart() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{WS_EX_ACCEPTFILES, WS_EX_APPWINDOW};
        for style in [WS_EX_TOPMOST, WS_EX_TOOLWINDOW, WS_EX_NOACTIVATE] {
            assert!(stands_apart(style | WS_EX_APPWINDOW), "{style:#x}");
        }
        assert!(!stands_apart(WS_EX_APPWINDOW | WS_EX_ACCEPTFILES));
    }
}
