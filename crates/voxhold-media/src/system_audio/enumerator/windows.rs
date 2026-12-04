//! Thin Windows adapter for [`super::SessionSource`].
//!
//! It reads ToolHelp for the process snapshot (parent, redacted image name,
//! creation time) and `IAudioSessionManager2` for every active render endpoint.
//! All decisions live in the pure modules; this file only calls Win32 and fills
//! the raw records.

use std::{ffi::c_void, mem::size_of};

use windows::{
    Win32::{
        Foundation::{CloseHandle, ERROR_NO_MORE_FILES, FILETIME, HANDLE, S_OK},
        Media::Audio::{
            AudioSessionState, AudioSessionStateActive, AudioSessionStateExpired,
            DEVICE_STATE_ACTIVE, IAudioSessionControl2, IAudioSessionEnumerator,
            IAudioSessionManager2, IMMDeviceEnumerator, MMDeviceEnumerator, eRender,
        },
        System::{
            Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree},
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        },
    },
    core::{IUnknown, Interface, PWSTR},
};

use super::{CaptureSnapshot, RawSession, RoleMap, SessionSource, snapshot, stable_instance_id};
use crate::system_audio::{
    plan::SessionState,
    process_tree::{ProcessNode, ProcessTree, image_name},
    wasapi,
};

/// Real Windows source. Construct it off the UI thread: ToolHelp opens one
/// handle per process to read the creation time.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SystemSessionSource;

impl SessionSource for SystemSessionSource {
    fn capture_snapshot(&self) -> Result<CaptureSnapshot, String> {
        let _com = wasapi::Com::init()?;
        // Read active audio sessions first, then the process snapshot: a
        // process that began playing just before enumeration is then present
        // in `tree` instead of causing a false missing-node race.
        let raw = render_sessions()?;
        let tree = process_snapshot()?;
        let roles = RoleMap::from_raw_sessions(&raw, &tree);
        let sessions = raw
            .iter()
            .map(|session| snapshot(session, &tree, &roles))
            .collect();
        Ok(CaptureSnapshot { tree, sessions })
    }
}

/// ToolHelp snapshot with a redacted image name and a creation time per PID.
pub(super) fn process_snapshot() -> Result<ProcessTree, String> {
    let handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }
        .map_err(|error| format!("Не удалось создать снимок процессов: {error}"))?;
    let _guard = SnapshotHandle(handle);

    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut nodes = Vec::new();
    match unsafe { Process32FirstW(handle, &mut entry) } {
        Ok(()) => loop {
            let pid = entry.th32ProcessID;
            if pid != 0 && pid != 4 {
                // ToolHelp already provides the redacted executable basename
                // without opening every process twice.
                let name = entry_image_name(&entry).or_else(|| wasapi::process_name(pid));
                nodes.push(ProcessNode {
                    pid,
                    parent: entry.th32ParentProcessID,
                    image_name: name.map(|name| image_name(&name).to_owned()),
                    creation_time: process_creation_time(pid),
                });
            }
            match unsafe { Process32NextW(handle, &mut entry) } {
                Ok(()) => {}
                Err(error) if error.code() == ERROR_NO_MORE_FILES.to_hresult() => break,
                Err(error) => {
                    return Err(format!("Не удалось прочитать снимок процессов: {error}"));
                }
            }
        },
        Err(error) if error.code() == ERROR_NO_MORE_FILES.to_hresult() => {}
        Err(error) => return Err(format!("Не удалось прочитать снимок процессов: {error}")),
    }
    Ok(ProcessTree::new(nodes))
}

fn entry_image_name(entry: &PROCESSENTRY32W) -> Option<String> {
    let length = entry
        .szExeFile
        .iter()
        .position(|character| *character == 0)
        .unwrap_or(entry.szExeFile.len());
    (length > 0).then(|| String::from_utf16_lossy(&entry.szExeFile[..length]))
}

fn process_creation_time(pid: u32) -> Option<u64> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let outcome = GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user);
        let _ = CloseHandle(handle);
        outcome.ok()?;
        Some((u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime))
    }
}

/// Every active render endpoint, every session of each endpoint.
fn render_sessions() -> Result<Vec<RawSession>, String> {
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None::<&IUnknown>, CLSCTX_ALL) }
            .map_err(|error| format!("Не удалось открыть перечислитель устройств: {error}"))?;
    let devices = unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }
        .map_err(|error| format!("Не удалось перечислить устройства вывода: {error}"))?;
    let device_count = unsafe { devices.GetCount() }
        .map_err(|error| format!("Не удалось получить число устройств вывода: {error}"))?;

    let mut sessions = Vec::new();
    for device_index in 0..device_count {
        // A device or session can disappear between two calls. Skip that one
        // entry instead of failing the whole snapshot.
        let Ok(device) = (unsafe { devices.Item(device_index) }) else {
            continue;
        };
        let Ok(endpoint_id) = (unsafe { device.GetId() }) else {
            continue;
        };
        let endpoint_id = take_pwstr(endpoint_id);
        let Ok(manager) = (unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) })
        else {
            continue;
        };
        let enumerator: IAudioSessionEnumerator = match unsafe { manager.GetSessionEnumerator() } {
            Ok(enumerator) => enumerator,
            Err(_) => continue,
        };
        let Ok(session_count) = (unsafe { enumerator.GetCount() }) else {
            continue;
        };
        for session_index in 0..session_count {
            let Ok(control) = (unsafe { enumerator.GetSession(session_index) }) else {
                continue;
            };
            let Ok(control) = control.cast::<IAudioSessionControl2>() else {
                continue;
            };
            let Ok(pid) = (unsafe { control.GetProcessId() }) else {
                continue;
            };
            let Ok(state) = (unsafe { control.GetState() }) else {
                continue;
            };
            let is_system_sounds = unsafe { control.IsSystemSoundsSession() } == S_OK;
            let Ok(instance) = (unsafe { control.GetSessionInstanceIdentifier() }) else {
                continue;
            };
            let instance_text = take_pwstr(instance);
            let instance_id = if instance_text.is_empty() {
                stable_instance_id(&format!("{endpoint_id}:{pid}:{session_index}"))
            } else {
                stable_instance_id(&instance_text)
            };
            let session_image = wasapi::process_name(pid)
                .map(|name| image_name(&name).to_owned())
                .filter(|name| !name.is_empty());
            sessions.push(RawSession {
                endpoint_id: endpoint_id.clone(),
                instance_id,
                pid,
                state: map_state(state),
                is_system_sounds,
                image_name: session_image,
            });
        }
    }
    Ok(sessions)
}

fn map_state(state: AudioSessionState) -> SessionState {
    if state == AudioSessionStateActive {
        SessionState::Active
    } else if state == AudioSessionStateExpired {
        SessionState::Expired
    } else {
        SessionState::Inactive
    }
}

fn take_pwstr(value: PWSTR) -> String {
    if value.is_null() {
        return String::new();
    }
    let text = unsafe { value.to_string() }.unwrap_or_default();
    unsafe { CoTaskMemFree(Some(value.0 as *const c_void)) };
    text
}

/// The ToolHelp handle must be closed on every early return.
struct SnapshotHandle(HANDLE);

impl Drop for SnapshotHandle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}
