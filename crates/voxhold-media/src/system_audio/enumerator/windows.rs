//! Thin Windows adapter for [`super::SessionSource`].
//!
//! It reads ToolHelp for the process snapshot (parent, redacted image name,
//! creation time) and `IAudioSessionManager2` for every active render endpoint.
//! All decisions live in the pure modules; this file only calls Win32 and fills
//! the raw records.

use std::{
    collections::{HashMap, HashSet},
    ffi::c_void,
    mem::size_of,
    sync::{Mutex, OnceLock},
};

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

#[derive(Clone, Debug)]
struct CachedProcess {
    parent: u32,
    image_name: Option<String>,
    creation_time: Option<u64>,
}

fn process_cache() -> &'static Mutex<HashMap<u32, CachedProcess>> {
    static CACHE: OnceLock<Mutex<HashMap<u32, CachedProcess>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cached_process_name(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let created = process_creation_time(pid);
    if let Some(created_ts) = created {
        if let Ok(cache) = process_cache().lock() {
            if let Some(entry) = cache.get(&pid) {
                if entry.creation_time == Some(created_ts) {
                    if let Some(name) = &entry.image_name {
                        return Some(name.clone());
                    }
                }
            }
        }
    }
    wasapi::process_name(pid).map(|name| image_name(&name).to_owned())
}

/// Real Windows source. Construct it off the UI thread: ToolHelp reads the
/// process list and caches `(pid, creation_time) -> (parent_pid, image_name)`
/// across snapshots so unchanged background OS processes skip `OpenProcess` and
/// `QueryFullProcessImageNameW`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SystemSessionSource;

impl SessionSource for SystemSessionSource {
    fn capture_snapshot(&self) -> Result<CaptureSnapshot, String> {
        let _com = wasapi::Com::init()?;
        // Read active audio sessions first, then the process snapshot: a
        // process that began playing just before enumeration is then present
        // in `tree` instead of causing a false missing-node race.
        let raw = render_sessions()?;
        let mut priority_pids: HashSet<u32> = raw
            .iter()
            .filter(|session| session.pid != 0)
            .map(|session| session.pid)
            .collect();
        priority_pids.insert(std::process::id());
        let tree = process_snapshot_with_cache(Some(&priority_pids))?;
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
    process_snapshot_with_cache(None)
}

fn process_snapshot_with_cache(
    priority_pids: Option<&HashSet<u32>>,
) -> Result<ProcessTree, String> {
    let handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }
        .map_err(|error| format!("Не удалось создать снимок процессов: {error}"))?;
    let _guard = SnapshotHandle(handle);

    let prev_cache = process_cache()
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default();
    let local_image = std::env::current_exe().ok().and_then(|p| {
        p.file_name()
            .map(|n| image_name(&n.to_string_lossy()).to_owned())
    });

    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut nodes = Vec::with_capacity(prev_cache.len().max(64));
    let mut next_cache = HashMap::with_capacity(prev_cache.len().max(64));
    let mut cache_reused = HashSet::new();
    let mut refreshed_parents = HashSet::new();
    match unsafe { Process32FirstW(handle, &mut entry) } {
        Ok(()) => loop {
            let pid = entry.th32ProcessID;
            if pid != 0 && pid != 4 {
                let parent = entry.th32ParentProcessID;
                let toolhelp_name =
                    entry_image_name(&entry).map(|name| image_name(&name).to_owned());
                let cached = prev_cache.get(&pid);
                let img_for_priority = toolhelp_name
                    .as_deref()
                    .or_else(|| cached.and_then(|c| c.image_name.as_deref()));
                let sensitive_image = img_for_priority.is_some_and(|img| {
                    super::is_known_reoutput_image(img)
                        || local_image
                            .as_deref()
                            .is_some_and(|local| img.eq_ignore_ascii_case(local))
                });
                let must_refresh =
                    sensitive_image || priority_pids.is_none_or(|pids| pids.contains(&pid));
                let (name, creation_time) = if !must_refresh
                    && let Some(prev) = cached
                    && prev.parent == parent
                    && prev.creation_time.is_some()
                    && (toolhelp_name.is_none() || prev.image_name == toolhelp_name)
                {
                    cache_reused.insert(pid);
                    (prev.image_name.clone(), prev.creation_time)
                } else {
                    let created = process_creation_time(pid);
                    let resolved_name = toolhelp_name.or_else(|| {
                        if let Some(prev) = cached {
                            if prev.creation_time == created && created.is_some() {
                                return prev.image_name.clone();
                            }
                        }
                        wasapi::process_name(pid).map(|name| image_name(&name).to_owned())
                    });
                    if cached.and_then(|p| p.creation_time) != created || cached.is_none() {
                        refreshed_parents.insert(pid);
                    }
                    (resolved_name, created)
                };
                next_cache.insert(
                    pid,
                    CachedProcess {
                        parent,
                        image_name: name.clone(),
                        creation_time,
                    },
                );
                nodes.push(ProcessNode {
                    pid,
                    parent,
                    image_name: name,
                    creation_time,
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
    // If a parent restarted, any cached child under the reused parent PID might
    // still hold an older creation time (`parent_created > child_created`) and
    // prematurely terminate ancestry checks. Refresh those children too.
    while !cache_reused.is_empty() {
        let mut refreshed_any = false;
        for idx in 0..nodes.len() {
            let pid = nodes[idx].pid;
            if !cache_reused.contains(&pid) {
                continue;
            }
            let parent = nodes[idx].parent;
            let parent_newer = parent != 0
                && nodes[idx].creation_time.is_some_and(|child_ts| {
                    next_cache
                        .get(&parent)
                        .and_then(|p| p.creation_time)
                        .is_some_and(|parent_ts| parent_ts > child_ts)
                });
            if refreshed_parents.contains(&parent) || parent_newer {
                cache_reused.remove(&pid);
                let created = process_creation_time(pid);
                if nodes[idx].creation_time != created {
                    refreshed_parents.insert(pid);
                }
                nodes[idx].creation_time = created;
                if let Some(entry) = next_cache.get_mut(&pid) {
                    entry.creation_time = created;
                }
                refreshed_any = true;
            }
        }
        if !refreshed_any {
            break;
        }
    }
    if let Ok(mut cache) = process_cache().lock() {
        *cache = next_cache;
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

    let mut pid_names: HashMap<u32, Option<String>> = HashMap::new();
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
            let session_image = pid_names
                .entry(pid)
                .or_insert_with(|| cached_process_name(pid).filter(|name| !name.is_empty()))
                .clone();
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
