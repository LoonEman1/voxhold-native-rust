//! System power transitions for the voice session.
//!
//! Windows delivers `WM_POWERBROADCAST` to top-level windows. GPUI has no hook
//! for it, so the main window is subclassed with `SetWindowSubclass`; the
//! callback only records the transition in a process-wide last-value slot. A
//! foreground poller, which exists only while a voice call is active, drains it
//! and applies it through the normal voice path.
//!
//! The subclass has no heap allocation attached: repeated installs are
//! idempotent and `WM_NCDESTROY` only removes the subclass. A suspend releases
//! the software playout sink and closes the capture hold; a resume asks the
//! media worker to reopen the sink and re-check the devices.

use super::*;
use std::sync::{Mutex, OnceLock};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

static CHANNEL: OnceLock<Mutex<Option<UnboundedSender<bool>>>> = OnceLock::new();

fn sender_slot() -> &'static Mutex<Option<UnboundedSender<bool>>> {
    CHANNEL.get_or_init(|| Mutex::new(None))
}

#[cfg_attr(not(feature = "voxhold-media"), allow(dead_code))]
fn push(resumed: bool) {
    if let Ok(guard) = sender_slot().lock() {
        if let Some(sender) = guard.as_ref() {
            let _ = sender.send(resumed);
        }
    }
}

fn install_channel() -> UnboundedReceiver<bool> {
    let (sender, receiver) = unbounded_channel();
    if let Ok(mut guard) = sender_slot().lock() {
        *guard = Some(sender);
    }
    receiver
}

pub(crate) fn clear() {
    if let Ok(mut guard) = sender_slot().lock() {
        *guard = None;
    }
}

/// Install the subclass once. It is idempotent: a second call would fail inside
/// `SetWindowSubclass` for the same id and is ignored.
#[cfg(windows)]
#[cfg_attr(not(feature = "voxhold-media"), allow(dead_code))]
pub(crate) fn install(window: &gpui::Window) {
    use raw_window_handle::RawWindowHandle;
    if cfg!(test) {
        return;
    }
    let Ok(handle) = raw_window_handle::HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return;
    };
    let hwnd = win32.hwnd.get() as *mut core::ffi::c_void;
    if hwnd.is_null() {
        return;
    }
    // Touch the sender slot so the callback never sees an uninitialised OnceLock.
    let _ = sender_slot();
    unsafe {
        let _ = win32_power::SetWindowSubclass(
            hwnd,
            Some(win32_power::power_proc),
            win32_power::SUBCLASS_ID,
            0,
        );
    }
}

#[cfg(not(windows))]
pub(crate) fn install(_window: &gpui::Window) {}

#[cfg(windows)]
#[cfg_attr(not(feature = "voxhold-media"), allow(dead_code))]
mod win32_power {
    use super::push;

    pub const SUBCLASS_ID: usize = 0x5648_5057; // "VHPW"
    const WM_POWERBROADCAST: u32 = 0x0218;
    const PBT_APMSUSPEND: usize = 0x0004;
    const PBT_APMRESUMESUSPEND: usize = 0x0007;
    const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;
    const WM_NCDESTROY: u32 = 0x0082;

    type SubclassProc =
        unsafe extern "system" fn(*mut core::ffi::c_void, u32, usize, isize, usize, usize) -> isize;

    #[link(name = "comctl32")]
    unsafe extern "system" {
        pub fn SetWindowSubclass(
            hwnd: *mut core::ffi::c_void,
            proc_: Option<SubclassProc>,
            id: usize,
            data: usize,
        ) -> i32;
        fn RemoveWindowSubclass(
            hwnd: *mut core::ffi::c_void,
            proc_: Option<SubclassProc>,
            id: usize,
        ) -> i32;
        fn DefSubclassProc(
            hwnd: *mut core::ffi::c_void,
            msg: u32,
            wparam: usize,
            lparam: isize,
        ) -> isize;
    }

    pub unsafe extern "system" fn power_proc(
        hwnd: *mut core::ffi::c_void,
        msg: u32,
        wparam: usize,
        lparam: isize,
        _id: usize,
        _data: usize,
    ) -> isize {
        if msg == WM_POWERBROADCAST {
            match wparam {
                PBT_APMSUSPEND => push(false),
                PBT_APMRESUMESUSPEND | PBT_APMRESUMEAUTOMATIC => push(true),
                _ => {}
            }
        }
        if msg == WM_NCDESTROY {
            unsafe {
                let _ = RemoveWindowSubclass(hwnd, Some(power_proc), SUBCLASS_ID);
            }
        }
        unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
    }
}

pub(super) fn process_random_seed() -> u64 {
    static SEED: OnceLock<u64> = OnceLock::new();
    *SEED.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15);
        nanos ^ (u64::from(std::process::id()).rotate_left(17))
    })
}

impl Voxhold {
    /// Install the window hook. The poller is started once signed in
    /// (`update_power_poll`), so an idle auth window has no timer.
    #[cfg_attr(not(feature = "voxhold-media"), allow(dead_code))]
    pub(crate) fn install_power(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = cx;
        install(window);
    }

    /// Start or stop the event-driven power listener while a session is active.
    pub(super) fn update_power_poll(&mut self, cx: &mut Context<Self>) {
        let active = self.power_poll_active();
        if !active {
            // Dropping the Task and clearing the sender leaves 0 timers while signed out.
            clear();
            self.power_task = None;
            return;
        }
        if self.power_task.is_some() {
            return;
        }
        let mut receiver = install_channel();
        self.power_task = Some(cx.spawn(async move |this, cx| {
            while let Some(resumed) = receiver.recv().await {
                let Some(view) = this.upgrade() else {
                    break;
                };
                let still_active = view
                    .update(cx, |view, cx| {
                        if !view.power_poll_active() {
                            return false;
                        }
                        view.power_event(resumed, cx);
                        true
                    })
                    .unwrap_or(false);
                if !still_active {
                    break;
                }
            }
        }));
    }

    pub(super) fn power_poll_active(&self) -> bool {
        self.client.is_some()
    }

    /// Apply one system power transition: on resume, wake the realtime
    /// reconnect loop and session clock immediately; forward suspend/resume to
    /// the active voice panel so it closes/reopens audio devices cleanly.
    pub(super) fn power_event(&mut self, resumed: bool, cx: &mut Context<Self>) {
        if resumed {
            if let Some(wake) = &self.realtime_wake {
                wake.notify_one();
            }
            self.session_wake.notify_one();
        }
        #[allow(unused_mut)]
        let mut notified = false;
        #[cfg(feature = "voxhold-media")]
        if let Some(panel) = &self.voice {
            panel.update(cx, |panel, cx| panel.power(resumed, cx));
            cx.notify();
            notified = true;
        }
        if resumed && !notified {
            cx.notify();
        }
    }
}
