//! Window-level state that the media preview request needs.
//!
//! GPUI exposes focus and activation, but not "this window is minimized". On
//! Windows the real answer comes from the raw `HWND` of the GPUI window
//! (`IsIconic`), so a minimized client stops converting its local preview even
//! while the capture keeps publishing. Other platforms answer `false`: the
//! demand then follows the card visibility alone.
//!
//! The helper never panics and never blocks: a window without a raw handle is
//! simply not treated as minimized.

use gpui::Window;

/// Whether `window` is minimized.
pub(crate) fn is_minimized(window: &Window) -> bool {
    #[cfg(windows)]
    {
        #[cfg(test)]
        {
            // A GPUI test window is not backed by a platform window and panics
            // by design when asked for a raw handle. The unit tests therefore
            // cannot exercise `IsIconic`; they cover `preview_request`, which
            // takes the flag directly.
            let _ = window;
            false
        }
        #[cfg(not(test))]
        {
            use raw_window_handle::RawWindowHandle;
            // `Window` has an inherent `window_handle` returning GPUI's own
            // handle, so the raw-window-handle trait is called explicitly.
            let Ok(handle) = raw_window_handle::HasWindowHandle::window_handle(window) else {
                return false;
            };
            let RawWindowHandle::Win32(win32) = handle.as_raw() else {
                return false;
            };
            is_iconic(win32.hwnd.get())
        }
    }
    #[cfg(not(windows))]
    {
        let _ = window;
        false
    }
}

/// Whether the platform window is minimized or hidden to tray (`!IsWindowVisible`).
#[cfg(windows)]
fn is_iconic(hwnd: isize) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindowVisible};
    if hwnd == 0 {
        return false;
    }
    // SAFETY: `IsIconic` and `IsWindowVisible` only query state of the live
    // HWND; a null handle returns `false` above.
    unsafe {
        let raw = hwnd as *mut core::ffi::c_void;
        IsIconic(raw) != 0 || IsWindowVisible(raw) == 0
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::is_iconic;

    #[test]
    fn a_null_handle_is_not_minimized() {
        assert!(!is_iconic(0));
    }
}
