//! Windows WinMM device labels, resolved by the engine to Core Audio GUIDs.
#[derive(Clone, Debug)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
    pub input: bool,
}

/// Returns `true` when `name` matches a known virtual audio mixer / DSP router
/// (VoiceMeeter, FxSound, VB-Cable, SteelSeries Sonar, Elgato Wave Link).
pub fn is_virtual_mixer_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("voicemeeter")
        || lower.contains("fxsound")
        || lower.contains("dfx audio")
        || lower.contains("vb-audio")
        || lower.contains("vb-cable")
        || lower.contains("cable input")
        || lower.contains("cable output")
        || lower.contains("steelseries sonar")
        || lower.contains("wave link")
        || lower.contains("wavelink")
        || lower.contains("elgato wave")
}
#[cfg(windows)]
mod windows {
    use super::AudioDevice;
    use std::mem::{size_of, zeroed};
    #[repr(C)]
    struct WaveInCaps {
        manufacturer: u16,
        product: u16,
        version: u32,
        name: [u16; 32],
        formats: u32,
        channels: u16,
        reserved: u16,
    }
    #[repr(C)]
    struct WaveOutCaps {
        manufacturer: u16,
        product: u16,
        version: u32,
        name: [u16; 32],
        formats: u32,
        channels: u16,
        reserved: u16,
        support: u32,
    }
    #[link(name = "winmm")]
    unsafe extern "system" {
        fn waveInGetNumDevs() -> u32;
        fn waveOutGetNumDevs() -> u32;
        fn waveInGetDevCapsW(id: usize, caps: *mut WaveInCaps, size: u32) -> u32;
        fn waveOutGetDevCapsW(id: usize, caps: *mut WaveOutCaps, size: u32) -> u32;
    }
    /// Query one WinMM device id string. The size and id messages come in
    /// pairs; `DRV_QUERYFUNCTIONINSTANCEID` returns the Core Audio endpoint id,
    /// while the older `DRV_QUERYDEVICEINTERFACE` returns a PnP interface path.
    fn query_id(index: u32, size_message: u32, id_message: u32) -> Option<String> {
        use windows::Win32::Media::Audio::{HWAVEIN, waveInMessage};
        let handle = HWAVEIN(index as usize as *mut core::ffi::c_void);
        let mut size = 0_u32;
        unsafe {
            if waveInMessage(
                Some(handle),
                size_message,
                Some(&mut size as *mut u32 as usize),
                None,
            ) != 0
                || size == 0
            {
                return None;
            }
        }
        let mut buffer = vec![0_u16; (size as usize).div_ceil(2)];
        unsafe {
            if waveInMessage(
                Some(handle),
                id_message,
                Some(buffer.as_mut_ptr() as usize),
                Some(size as usize),
            ) != 0
            {
                return None;
            }
        }
        let end = buffer
            .iter()
            .position(|value| *value == 0)
            .unwrap_or(buffer.len());
        let id = String::from_utf16_lossy(&buffer[..end]);
        (!id.is_empty()).then_some(id)
    }

    /// Same query for a render endpoint. `waveOutMessage` takes the device id
    /// cast to a handle, exactly like `waveInMessage` above.
    fn query_output_id(index: u32, size_message: u32, id_message: u32) -> Option<String> {
        use windows::Win32::Media::Audio::{HWAVEOUT, waveOutMessage};
        let handle = HWAVEOUT(index as usize as *mut core::ffi::c_void);
        let mut size = 0_u32;
        unsafe {
            if waveOutMessage(
                Some(handle),
                size_message,
                &mut size as *mut u32 as usize,
                0,
            ) != 0
                || size == 0
            {
                return None;
            }
        }
        let mut buffer = vec![0_u16; (size as usize).div_ceil(2)];
        unsafe {
            if waveOutMessage(
                Some(handle),
                id_message,
                buffer.as_mut_ptr() as usize,
                size as usize,
            ) != 0
            {
                return None;
            }
        }
        let end = buffer
            .iter()
            .position(|value| *value == 0)
            .unwrap_or(buffer.len());
        let id = String::from_utf16_lossy(&buffer[..end]);
        (!id.is_empty()).then_some(id)
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct PropertyKey {
        fmtid: windows::core::GUID,
        pid: u32,
    }

    const PKEY_DEVICE_FRIENDLY_NAME: PropertyKey = PropertyKey {
        fmtid: windows::core::GUID::from_u128(0xa45c_254e_df1c_4efd_8020_67d1_46a8_50e0),
        pid: 14,
    };

    #[windows::core::interface("886d8eeb-8cf2-4446-8d02-cdba1dbdcf99")]
    unsafe trait IPropertyStoreMinimal: windows::core::IUnknown {
        fn get_count(&self, props: *mut u32) -> windows::core::HRESULT;
        fn get_at(&self, index: u32, key: *mut PropertyKey) -> windows::core::HRESULT;
        fn get_value(
            &self,
            key: *const PropertyKey,
            value: *mut windows::Win32::System::Com::StructuredStorage::PROPVARIANT,
        ) -> windows::core::HRESULT;
    }

    unsafe fn read_friendly_name(
        device: &windows::Win32::Media::Audio::IMMDevice,
    ) -> Option<String> {
        use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
        use windows::Win32::System::Variant::VT_LPWSTR;
        use windows::core::Interface;

        unsafe {
            // IMMDevice vtable[4] = OpenPropertyStore(STGM_READ=0, ppProperties)
            type OpenPropertyStoreFn = unsafe extern "system" fn(
                *mut core::ffi::c_void,
                u32,
                *mut *mut core::ffi::c_void,
            )
                -> windows::core::HRESULT;
            let raw = device.as_raw();
            let vtbl = *(raw as *const *const usize);
            let open_store: OpenPropertyStoreFn =
                std::mem::transmute::<usize, OpenPropertyStoreFn>(*vtbl.add(4));
            let mut store_raw: *mut core::ffi::c_void = core::ptr::null_mut();
            if open_store(raw, 0, &mut store_raw).is_err() || store_raw.is_null() {
                return None;
            }
            let store = IPropertyStoreMinimal::from_raw(store_raw);
            let mut prop = PROPVARIANT::default();
            let mut out = None;
            if store
                .get_value(&PKEY_DEVICE_FRIENDLY_NAME, &mut prop)
                .is_ok()
            {
                if prop.Anonymous.Anonymous.vt == VT_LPWSTR {
                    let pwsz = prop.Anonymous.Anonymous.Anonymous.pwszVal;
                    if !pwsz.is_null() {
                        if let Ok(friendly) = pwsz.to_string() {
                            if !friendly.is_empty() {
                                out = Some(friendly);
                            }
                        }
                    }
                }
                let _ = PropVariantClear(&mut prop);
            }
            out
        }
    }

    /// Direct `IMMDeviceEnumerator::GetDevice` lookup for a Core Audio endpoint
    /// GUID without enumerating every endpoint on the system.
    fn friendly_name_for_endpoint(id: &str) -> Option<String> {
        use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
        use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator};
        use windows::Win32::System::Com::{
            CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
        };
        use windows::core::PCWSTR;

        if id.is_empty() {
            return None;
        }
        let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let co = CoInitializeEx(None, COINIT_MULTITHREADED);
            let uninit = co.is_ok();
            if co.is_err() && co != RPC_E_CHANGED_MODE {
                return None;
            }
            let name = (|| -> windows::core::Result<Option<String>> {
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                let device = enumerator.GetDevice(PCWSTR(wide.as_ptr()))?;
                Ok(read_friendly_name(&device))
            })()
            .ok()
            .flatten();
            if uninit {
                CoUninitialize();
            }
            name
        }
    }

    /// Read untruncated Core Audio friendly names keyed by `IMMDevice::GetId()`.
    /// WinMM caps truncate virtual mixer labels at 31 UTF-16 code units, which
    /// makes `VoiceMeeter Input` / `AUX` / `VAIO3` indistinguishable on Russian Windows.
    pub(crate) fn friendly_names_by_endpoint() -> std::collections::HashMap<String, String> {
        use std::collections::HashMap;
        use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
        use windows::Win32::Media::Audio::{
            DEVICE_STATE_ACTIVE, IMMDeviceEnumerator, MMDeviceEnumerator, eAll,
        };
        use windows::Win32::System::Com::{
            CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
            CoUninitialize,
        };

        let mut names = HashMap::new();
        unsafe {
            let co = CoInitializeEx(None, COINIT_MULTITHREADED);
            let uninit = co.is_ok();
            if co.is_err() && co != RPC_E_CHANGED_MODE {
                return names;
            }
            let _ = (|| -> windows::core::Result<()> {
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                let collection = enumerator.EnumAudioEndpoints(eAll, DEVICE_STATE_ACTIVE)?;
                let count = collection.GetCount()?;
                for idx in 0..count {
                    let Ok(device) = collection.Item(idx) else {
                        continue;
                    };
                    let Ok(id_pwstr) = device.GetId() else {
                        continue;
                    };
                    let endpoint_id = id_pwstr.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(id_pwstr.0 as *const core::ffi::c_void));
                    if endpoint_id.is_empty() {
                        continue;
                    }
                    if let Some(friendly) = read_friendly_name(&device) {
                        names.insert(endpoint_id, friendly);
                    }
                }
                Ok(())
            })();
            if uninit {
                CoUninitialize();
            }
        }
        names
    }

    pub(crate) fn default_endpoint_info(
        input: bool,
        communications: bool,
    ) -> Option<(String, String)> {
        use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
        use windows::Win32::Media::Audio::{
            IMMDeviceEnumerator, MMDeviceEnumerator, eCapture, eCommunications, eConsole, eRender,
        };
        use windows::Win32::System::Com::{
            CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
            CoUninitialize,
        };

        unsafe {
            let co = CoInitializeEx(None, COINIT_MULTITHREADED);
            let uninit = co.is_ok();
            if co.is_err() && co != RPC_E_CHANGED_MODE {
                return None;
            }
            let info = (|| -> windows::core::Result<(String, String)> {
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                let flow = if input { eCapture } else { eRender };
                let device = if communications {
                    enumerator
                        .GetDefaultAudioEndpoint(flow, eCommunications)
                        .or_else(|_| enumerator.GetDefaultAudioEndpoint(flow, eConsole))?
                } else {
                    enumerator.GetDefaultAudioEndpoint(flow, eConsole)?
                };
                let id_pwstr = device.GetId()?;
                let guid = id_pwstr.to_string().unwrap_or_default();
                CoTaskMemFree(Some(id_pwstr.0 as *const core::ffi::c_void));
                if guid.is_empty() {
                    return Err(windows::core::Error::empty());
                }
                let friendly = read_friendly_name(&device).unwrap_or_default();
                Ok((guid, friendly))
            })()
            .ok();
            if uninit {
                CoUninitialize();
            }
            info
        }
    }

    pub(crate) fn default_endpoint_guid(input: bool, communications: bool) -> Option<String> {
        default_endpoint_info(input, communications).map(|(guid, _)| guid)
    }

    static ENDPOINT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

    pub(crate) fn bump_endpoint_generation() {
        ENDPOINT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    #[windows::core::implement(windows::Win32::Media::Audio::IMMNotificationClient)]
    struct EndpointNotificationClient;

    impl windows::Win32::Media::Audio::IMMNotificationClient_Impl for EndpointNotificationClient_Impl {
        fn OnDeviceStateChanged(
            &self,
            _pwstrdeviceid: &windows::core::PCWSTR,
            _dwnewstate: windows::Win32::Media::Audio::DEVICE_STATE,
        ) -> windows::core::Result<()> {
            bump_endpoint_generation();
            Ok(())
        }

        fn OnDeviceAdded(
            &self,
            _pwstrdeviceid: &windows::core::PCWSTR,
        ) -> windows::core::Result<()> {
            bump_endpoint_generation();
            Ok(())
        }

        fn OnDeviceRemoved(
            &self,
            _pwstrdeviceid: &windows::core::PCWSTR,
        ) -> windows::core::Result<()> {
            bump_endpoint_generation();
            Ok(())
        }

        fn OnDefaultDeviceChanged(
            &self,
            _flow: windows::Win32::Media::Audio::EDataFlow,
            _role: windows::Win32::Media::Audio::ERole,
            _pwstrdefaultdeviceid: &windows::core::PCWSTR,
        ) -> windows::core::Result<()> {
            bump_endpoint_generation();
            Ok(())
        }

        fn OnPropertyValueChanged(
            &self,
            _pwstrdeviceid: &windows::core::PCWSTR,
            _key: &windows::Win32::Foundation::PROPERTYKEY,
        ) -> windows::core::Result<()> {
            Ok(())
        }
    }

    struct WatcherRegistration {
        _enumerator: windows::Win32::Media::Audio::IMMDeviceEnumerator,
        _client: windows::Win32::Media::Audio::IMMNotificationClient,
    }

    // COM MTA interfaces are agile across threads when MTA usage is incremented.
    unsafe impl Send for WatcherRegistration {}
    unsafe impl Sync for WatcherRegistration {}

    static ENDPOINT_WATCHER: std::sync::OnceLock<Option<WatcherRegistration>> =
        std::sync::OnceLock::new();

    pub(crate) fn ensure_endpoint_watcher() {
        use windows::Win32::Media::Audio::{
            IMMDeviceEnumerator, IMMNotificationClient, MMDeviceEnumerator,
        };
        use windows::Win32::System::Com::{
            CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoIncrementMTAUsage,
            CoInitializeEx, CoUninitialize,
        };

        let _ = ENDPOINT_WATCHER.get_or_init(|| unsafe {
            let _ = CoIncrementMTAUsage();
            let co = CoInitializeEx(None, COINIT_MULTITHREADED);
            let uninit = co.is_ok();
            let reg = (|| -> windows::core::Result<WatcherRegistration> {
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                let client: IMMNotificationClient = EndpointNotificationClient.into();
                enumerator.RegisterEndpointNotificationCallback(&client)?;
                Ok(WatcherRegistration {
                    _enumerator: enumerator,
                    _client: client,
                })
            })()
            .ok();
            if uninit {
                CoUninitialize();
            }
            reg
        });
    }

    pub(crate) fn endpoint_generation() -> u64 {
        ENDPOINT_GENERATION.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Stable Core Audio endpoint id for a WinMM output index. The ADM exposes
    /// this same value as `playout_device_guid`; the saved output preference
    /// must use it because WinMM indexes are reused and reordered.
    pub fn output_endpoint_id(index: u32) -> Option<String> {
        use windows::Win32::Media::Multimedia::{
            DRV_QUERYFUNCTIONINSTANCEID, DRV_QUERYFUNCTIONINSTANCEIDSIZE,
        };
        query_output_id(
            index,
            DRV_QUERYFUNCTIONINSTANCEIDSIZE,
            DRV_QUERYFUNCTIONINSTANCEID,
        )
    }

    /// Stable Core Audio endpoint id for a WinMM input index. This is the
    /// value the ADM exposes as `recording_device_guid`. WinMM indexes are
    /// reused after a USB change, so the saved preference must use this id
    /// whenever the driver exposes it.
    pub fn endpoint_id(index: u32) -> Option<String> {
        use windows::Win32::Media::Multimedia::{
            DRV_QUERYFUNCTIONINSTANCEID, DRV_QUERYFUNCTIONINSTANCEIDSIZE,
        };
        query_id(
            index,
            DRV_QUERYFUNCTIONINSTANCEIDSIZE,
            DRV_QUERYFUNCTIONINSTANCEID,
        )
    }

    /// Legacy id written by builds that queried `DRV_QUERYDEVICEINTERFACE`.
    /// It is kept only to migrate already saved preferences; new choices use
    /// `endpoint_id`.
    pub fn legacy_interface_id(index: u32) -> Option<String> {
        use windows::Win32::Media::Multimedia::{
            DRV_QUERYDEVICEINTERFACE, DRV_QUERYDEVICEINTERFACESIZE,
        };
        query_id(
            index,
            DRV_QUERYDEVICEINTERFACESIZE,
            DRV_QUERYDEVICEINTERFACE,
        )
    }

    /// Rewrite a saved input id to the current Core Audio endpoint id. New ids
    /// pass through unchanged; a legacy PnP interface id is migrated only when
    /// its display name identifies one current microphone.
    pub fn canonical_input_id(id: &str) -> Option<String> {
        if id.is_empty() {
            return None;
        }
        let devices = list();
        if let Some(device) = devices
            .iter()
            .find(|device| device.input && device.id == id)
        {
            return Some(device.id.clone());
        }
        let name = endpoint_name(id)?;
        let mut matches = devices
            .into_iter()
            .filter(|device| device.input && device.name == name);
        let first = matches.next()?;
        matches.next().is_none().then_some(first.id)
    }

    /// WinMM display name for a saved endpoint id, including a legacy PnP
    /// interface id from settings written before the switch to the endpoint
    /// id.
    pub fn endpoint_name(id: &str) -> Option<String> {
        if let Some(name) = friendly_name_for_endpoint(id) {
            return Some(name);
        }
        for index in 0..unsafe { waveInGetNumDevs() } {
            let ep = endpoint_id(index);
            if ep.as_deref() == Some(id) || legacy_interface_id(index).as_deref() == Some(id) {
                if let Some(name) = ep.as_deref().and_then(friendly_name_for_endpoint) {
                    return Some(name);
                }
                let mut caps: WaveInCaps = unsafe { zeroed() };
                if unsafe {
                    waveInGetDevCapsW(index as usize, &mut caps, size_of::<WaveInCaps>() as u32)
                } == 0
                {
                    return Some(label(&caps.name));
                }
            }
        }
        None
    }
    fn label(name: &[u16]) -> String {
        String::from_utf16_lossy(&name[..name.iter().position(|c| *c == 0).unwrap_or(name.len())])
    }
    pub fn list() -> Vec<AudioDevice> {
        let friendly = friendly_names_by_endpoint();
        let mut devices = Vec::new();
        unsafe {
            for index in 0..waveInGetNumDevs() {
                let mut caps: WaveInCaps = zeroed();
                if waveInGetDevCapsW(index as usize, &mut caps, size_of::<WaveInCaps>() as u32) == 0
                {
                    let winmm_name = label(&caps.name);
                    let ep = endpoint_id(index);
                    let name = ep
                        .as_deref()
                        .and_then(|eid| friendly.get(eid))
                        .cloned()
                        .unwrap_or_else(|| winmm_name.clone());
                    let id = ep.unwrap_or_else(|| format!("{index}:{winmm_name}"));
                    devices.push(AudioDevice {
                        id,
                        name,
                        input: true,
                    });
                }
            }
            for index in 0..waveOutGetNumDevs() {
                let mut caps: WaveOutCaps = zeroed();
                if waveOutGetDevCapsW(index as usize, &mut caps, size_of::<WaveOutCaps>() as u32)
                    == 0
                {
                    let winmm_name = label(&caps.name);
                    let ep = output_endpoint_id(index);
                    let name = ep
                        .as_deref()
                        .and_then(|eid| friendly.get(eid))
                        .cloned()
                        .unwrap_or_else(|| winmm_name.clone());
                    let id = ep.unwrap_or_else(|| format!("{index}:{winmm_name}"));
                    devices.push(AudioDevice {
                        id,
                        name,
                        input: false,
                    });
                }
            }
        }
        devices
    }
}
pub fn list_devices() -> Vec<AudioDevice> {
    #[cfg(windows)]
    {
        windows::list()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// Stable endpoint interface id for a WinMM input index. The software capture
/// path uses it to distinguish microphones with identical display names.
#[cfg(windows)]
pub(crate) fn endpoint_id(index: u32) -> Option<String> {
    windows::endpoint_id(index)
}

#[cfg(windows)]
pub(crate) fn output_endpoint_id(index: u32) -> Option<String> {
    windows::output_endpoint_id(index)
}

#[cfg(windows)]
pub(crate) fn legacy_interface_id(index: u32) -> Option<String> {
    windows::legacy_interface_id(index)
}

#[cfg(windows)]
pub(crate) fn endpoint_name(id: &str) -> Option<String> {
    windows::endpoint_name(id)
}

#[cfg(windows)]
pub(crate) fn friendly_names_map() -> std::collections::HashMap<String, String> {
    windows::friendly_names_by_endpoint()
}

#[cfg(windows)]
pub(crate) fn default_endpoint_guid(input: bool, communications: bool) -> Option<String> {
    windows::default_endpoint_guid(input, communications)
}

#[cfg(windows)]
pub(crate) fn default_endpoint_info(input: bool, communications: bool) -> Option<(String, String)> {
    windows::default_endpoint_info(input, communications)
}

#[cfg(windows)]
pub(crate) fn ensure_endpoint_watcher() {
    windows::ensure_endpoint_watcher();
}

#[cfg(windows)]
pub(crate) fn endpoint_generation() -> u64 {
    windows::endpoint_generation()
}

/// Public migration helper for the settings tab: turn an old WinMM interface
/// id into the Core Audio endpoint id that new preferences store.
pub fn canonical_input_id(id: &str) -> Option<String> {
    #[cfg(windows)]
    {
        windows::canonical_input_id(id)
    }
    #[cfg(not(windows))]
    {
        let _ = id;
        None
    }
}

#[cfg(not(windows))]
pub(crate) fn endpoint_id(_index: u32) -> Option<String> {
    None
}

#[cfg(not(windows))]
pub(crate) fn output_endpoint_id(_index: u32) -> Option<String> {
    None
}

#[cfg(not(windows))]
pub(crate) fn legacy_interface_id(_index: u32) -> Option<String> {
    None
}

#[cfg(not(windows))]
pub(crate) fn endpoint_name(_id: &str) -> Option<String> {
    None
}

#[cfg(not(windows))]
pub(crate) fn friendly_names_map() -> std::collections::HashMap<String, String> {
    std::collections::HashMap::new()
}

#[cfg(not(windows))]
pub(crate) fn default_endpoint_guid(_input: bool, _communications: bool) -> Option<String> {
    None
}

#[cfg(not(windows))]
pub(crate) fn default_endpoint_info(
    _input: bool,
    _communications: bool,
) -> Option<(String, String)> {
    None
}

#[cfg(not(windows))]
pub(crate) fn ensure_endpoint_watcher() {}

#[cfg(not(windows))]
pub(crate) fn endpoint_generation() -> u64 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_mixer_names_are_recognized() {
        for name in [
            "VoiceMeeter Input (VB-Audio VoiceMeeter VAIO)",
            "VoiceMeeter Aux Input (VB-Audio VoiceMeeter AUX VAIO)",
            "VoiceMeeter VAIO3 Input",
            "FxSound Speakers (FxSound Audio Enhancer)",
            "CABLE Input (VB-Audio Virtual Cable)",
            "SteelSeries Sonar - Chat",
            "Wave Link System (Elgato Wave:3)",
        ] {
            assert!(is_virtual_mixer_name(name), "expected mixer: {name}");
        }
        assert!(!is_virtual_mixer_name("Speakers (Realtek(R) Audio)"));
        assert!(!is_virtual_mixer_name("Headphones (Sony WH-1000XM5)"));
    }
}
