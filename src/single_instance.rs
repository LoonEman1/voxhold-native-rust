//! Scoped single-instance guard for desktop launches.
//!
//! Prevents clicking a pinned taskbar icon or shortcut while the window is
//! hidden in the notification area from spawning a duplicate process. Instead,
//! the secondary process grants foreground permission to the existing process,
//! posts a registered activation message to the live HWND, and exits before
//! initializing GPUI.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

#[cfg(windows)]
use std::sync::atomic::AtomicIsize;

/// Normalized single-instance scope derived from CLI arguments and install dir.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LaunchScope {
    pub(crate) key: String,
    pub(crate) bypass: bool,
}

/// Result of attempting to acquire the single-instance lock.
pub(crate) enum InstanceLock {
    Primary(InstanceGuard),
    Secondary,
    Bypassed,
}

/// Primary instance lock + shared window handle slot.
pub(crate) struct InstanceGuard {
    #[cfg(windows)]
    mutex_handle: isize,
    #[cfg(windows)]
    mapping_handle: isize,
    #[cfg(windows)]
    view_ptr: usize,
    activate_msg: u32,
}

impl InstanceGuard {
    #[cfg(not(windows))]
    fn noop() -> Self {
        Self { activate_msg: 0 }
    }

    pub(crate) fn activate_msg(&self) -> u32 {
        self.activate_msg
    }

    /// Publish the live main window HWND into the per-scope shared slot.
    pub(crate) fn publish_window(&self, hwnd: isize) {
        #[cfg(windows)]
        {
            if self.view_ptr == 0 || hwnd == 0 {
                return;
            }
            unsafe {
                write_slot(
                    self.view_ptr as *mut core::ffi::c_void,
                    std::process::id(),
                    hwnd,
                );
            }
        }
        #[cfg(not(windows))]
        {
            let _ = hwnd;
        }
    }

    /// Clear the shared HWND slot so late secondary launches do not post to a
    /// closing or destroyed window.
    pub(crate) fn clear_window(&self) {
        #[cfg(windows)]
        {
            if self.view_ptr == 0 {
                return;
            }
            unsafe {
                write_slot(self.view_ptr as *mut core::ffi::c_void, 0, 0);
            }
        }
    }
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            self.clear_window();
            unsafe {
                if self.view_ptr != 0 {
                    let _ = UnmapViewOfFile(self.view_ptr as *const core::ffi::c_void);
                    self.view_ptr = 0;
                }
                if self.mapping_handle != 0 {
                    let _ = windows_sys::Win32::Foundation::CloseHandle(
                        self.mapping_handle as *mut core::ffi::c_void,
                    );
                    self.mapping_handle = 0;
                }
                if self.mutex_handle != 0 {
                    let _ = ReleaseMutex(self.mutex_handle as *mut core::ffi::c_void);
                    let _ = windows_sys::Win32::Foundation::CloseHandle(
                        self.mutex_handle as *mut core::ffi::c_void,
                    );
                    self.mutex_handle = 0;
                }
            }
        }
    }
}

static PROCESS_GUARD: Mutex<Option<InstanceGuard>> = Mutex::new(None);
static PROCESS_ACTIVATE_MSG: AtomicU32 = AtomicU32::new(0);
#[cfg(windows)]
static PROCESS_HWND: AtomicIsize = AtomicIsize::new(0);

/// Store the active process-level guard so `tray.rs` can publish/clear the HWND
/// and `tray_proc` can match the registered activation message lock-free.
pub(crate) fn install_process_guard(guard: InstanceGuard) {
    PROCESS_ACTIVATE_MSG.store(guard.activate_msg(), Ordering::SeqCst);
    if let Ok(mut slot) = PROCESS_GUARD.lock() {
        *slot = Some(guard);
    }
}

/// Drop the active process-level guard on normal exit from `main`.
pub(crate) fn release_process_guard() {
    PROCESS_ACTIVATE_MSG.store(0, Ordering::SeqCst);
    #[cfg(windows)]
    PROCESS_HWND.store(0, Ordering::SeqCst);
    if let Ok(mut slot) = PROCESS_GUARD.lock() {
        *slot = None;
    }
}

#[cfg(windows)]
#[cfg_attr(test, allow(dead_code))]
pub(crate) fn process_activate_msg() -> u32 {
    PROCESS_ACTIVATE_MSG.load(Ordering::SeqCst)
}

#[cfg(windows)]
#[cfg_attr(test, allow(dead_code))]
pub(crate) fn publish_process_window(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    PROCESS_HWND.store(hwnd, Ordering::SeqCst);
    if let Ok(slot) = PROCESS_GUARD.lock() {
        if let Some(guard) = slot.as_ref() {
            guard.publish_window(hwnd);
        }
    }
}

#[cfg_attr(test, allow(dead_code))]
pub(crate) fn clear_process_window() {
    #[cfg(windows)]
    PROCESS_HWND.store(0, Ordering::SeqCst);
    if let Ok(slot) = PROCESS_GUARD.lock() {
        if let Some(guard) = slot.as_ref() {
            guard.clear_window();
        }
    }
}

#[cfg(windows)]
#[cfg_attr(test, allow(dead_code))]
pub(crate) fn clear_process_window_if(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    if PROCESS_HWND
        .compare_exchange(hwnd, 0, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        if let Ok(slot) = PROCESS_GUARD.lock() {
            if let Some(guard) = slot.as_ref() {
                guard.clear_window();
            }
        }
    }
}

/// Resolve the installation directory the same way `UpdateUi::new` does,
/// without requiring GPUI or `Voxhold` to be initialized yet.
pub(crate) fn current_install_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default()
}

/// Compute the launch scope from CLI arguments and installation directory.
pub(crate) fn scope_from_args<I: Iterator<Item = String>>(
    mut args: I,
    install_dir: &Path,
) -> LaunchScope {
    let mut explicit_layout: Option<PathBuf> = None;
    let mut bypass = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--update-handshake" | "--update-operation" => {
                bypass = true;
                let _ = args.next();
            }
            "-layout" | "--layout" => {
                if let Some(value) = args.next() {
                    explicit_layout = Some(PathBuf::from(value));
                }
            }
            "-server" | "--server" | "-width" | "--width" | "-height" | "--height" => {
                let _ = args.next();
            }
            _ => {
                if arg.starts_with("--update-handshake=") || arg.starts_with("--update-operation=")
                {
                    bypass = true;
                } else if let Some(value) = arg
                    .strip_prefix("-layout=")
                    .or_else(|| arg.strip_prefix("--layout="))
                {
                    explicit_layout = Some(PathBuf::from(value));
                }
            }
        }
    }

    let install_id = voxhold_update::stage::installation_id(install_dir);
    let raw_scope = match explicit_layout {
        Some(layout) => {
            let normalized = normalize_scope_path(&layout);
            format!("layout\0{install_id}\0{normalized}")
        }
        None => format!("default\0{install_id}"),
    };
    let digest = voxhold_update::package::sha256_hex(raw_scope.as_bytes());
    LaunchScope {
        key: digest[..24].to_string(),
        bypass,
    }
}

fn normalize_scope_path(path: &Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_relative() {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        } else {
            path.to_path_buf()
        }
    });
    let text = resolved.to_string_lossy();
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text.into_owned()
    }
}

/// Acquire the single-instance lock for the current process arguments.
pub(crate) fn acquire_current() -> InstanceLock {
    let install_dir = current_install_dir();
    let scope = scope_from_args(std::env::args().skip(1), &install_dir);
    acquire_scope(&scope)
}

/// Acquire the single-instance lock for a computed [`LaunchScope`].
pub(crate) fn acquire_scope(scope: &LaunchScope) -> InstanceLock {
    #[cfg(windows)]
    {
        acquire_windows(scope)
    }
    #[cfg(not(windows))]
    {
        if scope.bypass {
            InstanceLock::Bypassed
        } else {
            InstanceLock::Primary(InstanceGuard::noop())
        }
    }
}

#[cfg(windows)]
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SharedWindowSlot {
    pid: u32,
    _reserved: u32,
    hwnd: u64,
}

#[cfg(windows)]
const PAGE_READWRITE: u32 = 0x04;
#[cfg(windows)]
const FILE_MAP_WRITE: u32 = 0x0002;
#[cfg(windows)]
const FILE_MAP_READ: u32 = 0x0004;
#[cfg(windows)]
const WAIT_OBJECT_0: u32 = 0x0000_0000;
#[cfg(windows)]
const WAIT_ABANDONED: u32 = 0x0000_0080;
#[cfg(windows)]
const UPDATE_HANDSHAKE_WAIT_MS: u32 = 10_000;

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn ReleaseMutex(mutex: *mut core::ffi::c_void) -> i32;
    fn WaitForSingleObject(handle: *mut core::ffi::c_void, milliseconds: u32) -> u32;
    fn CreateFileMappingW(
        file: *mut core::ffi::c_void,
        security_attributes: *const core::ffi::c_void,
        protect: u32,
        maximum_size_high: u32,
        maximum_size_low: u32,
        name: *const u16,
    ) -> *mut core::ffi::c_void;
    fn OpenFileMappingW(
        desired_access: u32,
        inherit_handle: i32,
        name: *const u16,
    ) -> *mut core::ffi::c_void;
    fn MapViewOfFile(
        file_mapping_object: *mut core::ffi::c_void,
        desired_access: u32,
        file_offset_high: u32,
        file_offset_low: u32,
        number_of_bytes_to_map: usize,
    ) -> *mut core::ffi::c_void;
    fn UnmapViewOfFile(base_address: *const core::ffi::c_void) -> i32;
}

#[cfg(windows)]
#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterWindowMessageW(name: *const u16) -> u32;
    fn AllowSetForegroundWindow(process_id: u32) -> i32;
    fn PostMessageW(hwnd: *mut core::ffi::c_void, msg: u32, wparam: usize, lparam: isize) -> i32;
}

#[cfg(windows)]
fn to_wide_z(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(windows)]
fn mutex_name(key: &str) -> String {
    format!("Local\\VoxholdInstance-{key}")
}

#[cfg(windows)]
fn mapping_name(key: &str) -> String {
    format!("Local\\VoxholdInstanceHwnd-{key}")
}

#[cfg(windows)]
fn activate_message_name(key: &str) -> String {
    format!("Voxhold.ActivateInstance.{key}")
}

#[cfg(windows)]
fn register_activate_message(key: &str) -> u32 {
    let wide = to_wide_z(&activate_message_name(key));
    unsafe { RegisterWindowMessageW(wide.as_ptr()) }
}

/// Write `{pid, hwnd}` with fences so a concurrent reader never observes a
/// non-zero HWND paired with a stale PID.
#[cfg(windows)]
unsafe fn write_slot(ptr: *mut core::ffi::c_void, pid: u32, hwnd: isize) {
    let slot = ptr as *mut SharedWindowSlot;
    unsafe {
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*slot).hwnd), 0);
        std::sync::atomic::fence(Ordering::SeqCst);
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*slot).pid), pid);
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*slot)._reserved), 0);
        std::sync::atomic::fence(Ordering::SeqCst);
        core::ptr::write_volatile(core::ptr::addr_of_mut!((*slot).hwnd), hwnd as i64 as u64);
        std::sync::atomic::fence(Ordering::SeqCst);
    }
}

/// Read `(pid, hwnd)` from the shared mapping view.
#[cfg(windows)]
unsafe fn read_slot(ptr: *const core::ffi::c_void) -> (u32, isize) {
    let slot = ptr as *const SharedWindowSlot;
    unsafe {
        std::sync::atomic::fence(Ordering::SeqCst);
        let hwnd = core::ptr::read_volatile(core::ptr::addr_of!((*slot).hwnd));
        std::sync::atomic::fence(Ordering::SeqCst);
        let pid = core::ptr::read_volatile(core::ptr::addr_of!((*slot).pid));
        (pid, hwnd as i64 as isize)
    }
}

#[cfg(windows)]
fn create_shared_slot(name: &str) -> (*mut core::ffi::c_void, *mut core::ffi::c_void) {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};

    let wide = to_wide_z(name);
    let size = core::mem::size_of::<SharedWindowSlot>() as u32;
    let mapping = unsafe {
        CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            std::ptr::null(),
            PAGE_READWRITE,
            0,
            size,
            wide.as_ptr(),
        )
    };
    if mapping.is_null() {
        return (std::ptr::null_mut(), std::ptr::null_mut());
    }
    let view = unsafe { MapViewOfFile(mapping, FILE_MAP_WRITE, 0, 0, size as usize) };
    if view.is_null() {
        unsafe {
            let _ = CloseHandle(mapping);
        }
        return (std::ptr::null_mut(), std::ptr::null_mut());
    }
    unsafe {
        write_slot(view, 0, 0);
    }
    (mapping, view)
}

#[cfg(windows)]
pub(crate) fn read_published_window(key: &str) -> Option<(u32, isize)> {
    use windows_sys::Win32::Foundation::CloseHandle;

    let wide = to_wide_z(&mapping_name(key));
    let mapping = unsafe { OpenFileMappingW(FILE_MAP_READ, 0, wide.as_ptr()) };
    if mapping.is_null() {
        return None;
    }
    let size = core::mem::size_of::<SharedWindowSlot>();
    let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, size) };
    if view.is_null() {
        unsafe {
            let _ = CloseHandle(mapping);
        }
        return None;
    }
    let result = unsafe { read_slot(view) };
    unsafe {
        let _ = UnmapViewOfFile(view);
        let _ = CloseHandle(mapping);
    }
    Some(result)
}

#[cfg(windows)]
fn notify_existing_instance(key: &str, activate_msg: u32) {
    let Some((pid, hwnd)) = read_published_window(key) else {
        return;
    };
    if pid != 0 {
        unsafe {
            let _ = AllowSetForegroundWindow(pid);
        }
    }
    if hwnd != 0 && activate_msg != 0 {
        unsafe {
            let _ = PostMessageW(hwnd as *mut core::ffi::c_void, activate_msg, 0, 0);
        }
    }
}

#[cfg(windows)]
fn acquire_windows(scope: &LaunchScope) -> InstanceLock {
    acquire_windows_with_wait(scope, UPDATE_HANDSHAKE_WAIT_MS)
}

#[cfg(windows)]
fn acquire_windows_with_wait(scope: &LaunchScope, wait_ms: u32) -> InstanceLock {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    let activate_msg = register_activate_message(&scope.key);
    let wide_mutex = to_wide_z(&mutex_name(&scope.key));
    let mutex = unsafe { CreateMutexW(std::ptr::null(), 1, wide_mutex.as_ptr()) };
    if mutex.is_null() {
        // Fail-open if the OS denies creating the local mutex.
        return InstanceLock::Bypassed;
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        if scope.bypass {
            let wait = unsafe { WaitForSingleObject(mutex, wait_ms) };
            if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
                let (mapping, view) = create_shared_slot(&mapping_name(&scope.key));
                return InstanceLock::Primary(InstanceGuard {
                    mutex_handle: mutex as isize,
                    mapping_handle: mapping as isize,
                    view_ptr: view as usize,
                    activate_msg,
                });
            }
            unsafe {
                let _ = CloseHandle(mutex);
            }
            return InstanceLock::Bypassed;
        }
        unsafe {
            let _ = CloseHandle(mutex);
        }
        notify_existing_instance(&scope.key, activate_msg);
        return InstanceLock::Secondary;
    }

    let (mapping, view) = create_shared_slot(&mapping_name(&scope.key));
    InstanceLock::Primary(InstanceGuard {
        mutex_handle: mutex as isize,
        mapping_handle: mapping as isize,
        view_ptr: view as usize,
        activate_msg,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir_path(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "voxhold-single-instance-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ))
    }

    #[test]
    fn scope_key_isolates_layout_from_default_and_install_dirs() {
        let install_a = temp_dir_path("a");
        let install_b = temp_dir_path("b");

        let default_a = scope_from_args(std::iter::empty(), &install_a);
        let default_a_with_server = scope_from_args(
            [
                "-server".to_string(),
                "https://chat.example.org".to_string(),
                "-width".to_string(),
                "1440".to_string(),
            ]
            .into_iter(),
            &install_a,
        );
        let layout_a = scope_from_args(
            ["-layout".to_string(), "qa-profile.json".to_string()].into_iter(),
            &install_a,
        );
        let layout_a_eq = scope_from_args(
            ["--layout=qa-profile.json".to_string()].into_iter(),
            &install_a,
        );
        let layout_a_other = scope_from_args(
            ["--layout".to_string(), "qa-other.json".to_string()].into_iter(),
            &install_a,
        );
        let default_b = scope_from_args(std::iter::empty(), &install_b);

        assert!(!default_a.bypass);
        assert_eq!(default_a.key, default_a_with_server.key);
        assert_ne!(default_a.key, layout_a.key);
        assert_eq!(layout_a.key, layout_a_eq.key);
        assert_ne!(layout_a.key, layout_a_other.key);
        assert_ne!(default_a.key, default_b.key);
    }

    #[test]
    fn update_handshake_and_operation_flags_enable_bypass() {
        let install = temp_dir_path("upd");
        let handshake = scope_from_args(
            [
                "--update-handshake".to_string(),
                r"C:\Temp\handshake.ok".to_string(),
            ]
            .into_iter(),
            &install,
        );
        let handshake_eq = scope_from_args(
            [r"--update-handshake=C:\Temp\handshake.ok".to_string()].into_iter(),
            &install,
        );
        let operation = scope_from_args(
            ["--update-operation".to_string(), "op-42".to_string()].into_iter(),
            &install,
        );
        let normal = scope_from_args(std::iter::empty(), &install);

        assert!(handshake.bypass);
        assert!(handshake_eq.bypass);
        assert!(operation.bypass);
        assert!(!normal.bypass);
        assert_eq!(handshake.key, normal.key);
    }

    #[cfg(windows)]
    #[test]
    fn shared_slot_write_and_read_roundtrip() {
        let mut slot = SharedWindowSlot {
            pid: 0,
            _reserved: 0,
            hwnd: 0,
        };
        let ptr = (&mut slot as *mut SharedWindowSlot).cast::<core::ffi::c_void>();
        unsafe {
            assert_eq!(read_slot(ptr), (0, 0));
            write_slot(ptr, 4242, 0x0012_3456);
            assert_eq!(read_slot(ptr), (4242, 0x0012_3456));
            write_slot(ptr, 0, 0);
            assert_eq!(read_slot(ptr), (0, 0));
        }
    }

    #[cfg(windows)]
    #[test]
    fn primary_secondary_layout_and_bypass_behave_without_blocking() {
        let install = temp_dir_path("win");
        let default_scope = scope_from_args(std::iter::empty(), &install);
        let layout_scope = scope_from_args(
            ["-layout".to_string(), "qa-screen.json".to_string()].into_iter(),
            &install,
        );
        let handshake_scope = scope_from_args(
            [
                "--update-handshake".to_string(),
                r"C:\Temp\handshake.ok".to_string(),
            ]
            .into_iter(),
            &install,
        );

        let guard = match acquire_scope(&default_scope) {
            InstanceLock::Primary(guard) => guard,
            _ => panic!("expected first default launch to acquire primary lock"),
        };
        assert_ne!(guard.activate_msg(), 0);
        assert_eq!(read_published_window(&default_scope.key), Some((0, 0)));

        guard.publish_window(0x00AA_BBCC);
        assert_eq!(
            read_published_window(&default_scope.key),
            Some((std::process::id(), 0x00AA_BBCC))
        );

        guard.clear_window();
        assert_eq!(read_published_window(&default_scope.key), Some((0, 0)));

        // Secondary launch with the same default scope exits as Secondary.
        assert!(matches!(
            acquire_scope(&default_scope),
            InstanceLock::Secondary
        ));

        // Explicit `-layout` launch has an isolated scope and gets Primary.
        let layout_guard = match acquire_scope(&layout_scope) {
            InstanceLock::Primary(guard) => guard,
            _ => panic!("expected -layout launch to have its own primary scope"),
        };
        drop(layout_guard);

        drop(guard);
        assert!(matches!(
            acquire_scope(&default_scope),
            InstanceLock::Primary(_)
        ));

        // `--update-handshake` falls back to `Bypassed` if the old owner does
        // not release within the wait timeout.
        let (tx, rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let held_scope = default_scope.clone();
        let holder = std::thread::spawn(move || {
            let held = match acquire_scope(&held_scope) {
                InstanceLock::Primary(guard) => guard,
                _ => panic!("holder thread must acquire primary lock"),
            };
            tx.send(()).unwrap();
            let _ = done_rx.recv();
            drop(held);
        });
        rx.recv().unwrap();
        assert!(matches!(
            acquire_windows_with_wait(&handshake_scope, 30),
            InstanceLock::Bypassed
        ));
        done_tx.send(()).unwrap();
        holder.join().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn update_handshake_waits_for_exiting_primary_and_acquires_single_instance_lock() {
        let install = temp_dir_path("upd-acquire");
        let default_scope = scope_from_args(std::iter::empty(), &install);
        let handshake_scope = scope_from_args(
            [
                "--update-handshake".to_string(),
                r"C:\Temp\handshake.ok".to_string(),
            ]
            .into_iter(),
            &install,
        );

        // Old primary runs on another thread and exits shortly after the new
        // `--update-handshake` launch begins waiting.
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let held_scope = default_scope.clone();
        let old_process = std::thread::spawn(move || {
            let held = match acquire_scope(&held_scope) {
                InstanceLock::Primary(guard) => guard,
                _ => panic!("old primary must acquire lock"),
            };
            ready_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(60));
            drop(held);
        });
        ready_rx.recv().unwrap();

        let new_guard = match acquire_scope(&handshake_scope) {
            InstanceLock::Primary(guard) => guard,
            _ => panic!("--update-handshake must wait and acquire Primary lock"),
        };
        old_process.join().unwrap();

        // A subsequent shortcut click must now see the new process as Primary
        // and exit as Secondary rather than spawning a duplicate instance.
        assert!(matches!(
            acquire_scope(&default_scope),
            InstanceLock::Secondary
        ));
        drop(new_guard);

        // If the exiting thread terminates without explicitly calling ReleaseMutex
        // (`WAIT_ABANDONED`), `--update-handshake` still acquires Primary.
        let abandoned_scope = default_scope.clone();
        let abandoned_key = abandoned_scope.key.clone();
        let abandoned_thread = std::thread::spawn(move || {
            let guard = match acquire_scope(&abandoned_scope) {
                InstanceLock::Primary(guard) => guard,
                _ => panic!("must acquire primary lock"),
            };
            // Leak the guard on thread exit so Windows marks the mutex abandoned
            // when the thread terminates while still owning it.
            std::mem::forget(guard);
        });
        abandoned_thread.join().unwrap();
        let recovered_guard = match acquire_scope(&handshake_scope) {
            InstanceLock::Primary(guard) => guard,
            _ => panic!("--update-handshake must acquire abandoned Primary lock"),
        };
        assert!(matches!(
            acquire_scope(&default_scope),
            InstanceLock::Secondary
        ));
        drop(recovered_guard);
        let _ = abandoned_key;
    }
}
