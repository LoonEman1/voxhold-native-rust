//! Native WASAPI shared-mode event-driven playout sink.
//!
//! Room voice (`DefaultRole::Communications`) opens `eCommunications` with
//! `AudioCategory_Communications` so Windows routes voice directly to the user's
//! communications headset rather than virtual DSP buses (`eConsole` such as
//! VoiceMeeter Input or FxSound Speakers). Stream viewer (`DefaultRole::Multimedia`)
//! opens `eConsole` with `AudioCategory_Media`.
//!
//! Both paths initialize WASAPI in 48 kHz stereo 16-bit PCM shared mode with
//! `AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM |
//! AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY`. Mono blocks from the room mixer are
//! duplicated cleanly (`L = R = s`) so virtual drivers and APOs never mis-upmix
//! 1-channel legacy streams.

use std::time::Duration;

use super::winmm_out::{self, Sink, WAVE_MAPPER, WakeSignal, WinOut};

const BLOCK_FRAMES: usize = crate::mixer::BLOCK_SAMPLES;
const WASAPI_RATE: u32 = 48_000;
const WASAPI_CHANNELS: u16 = 2;
/// 25 ms shared buffer target (100 ns units). Falls back to 0 (engine default)
/// if a driver rejects non-zero aligned buffer duration.
const BUFFER_DURATION_100NS: i64 = 250_000;
/// Cap queued frames at 30 ms (3 x 10 ms blocks) so Bluetooth/virtual drivers
/// with large shared buffers cannot accumulate 100+ ms latency.
const MAX_QUEUED_BLOCKS: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DefaultRole {
    Communications,
    Multimedia,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum WasapiOpenError {
    DeviceInUse(String),
    Other(String),
}

impl std::fmt::Display for WasapiOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DeviceInUse(msg) | Self::Other(msg) => f.write_str(msg),
        }
    }
}

/// Expand mono 480-sample PCM into interleaved stereo (`L = R = s`).
fn write_mono_as_stereo(dst: &mut [i16], mono: &[i16]) {
    for (frame, &sample) in mono.iter().enumerate() {
        let idx = frame * 2;
        if idx + 1 < dst.len() {
            dst[idx] = sample;
            dst[idx + 1] = sample;
        }
    }
}

/// Copy interleaved stereo samples into the render buffer.
fn write_stereo(dst: &mut [i16], stereo: &[i16]) {
    let count = dst.len().min(stereo.len());
    dst[..count].copy_from_slice(&stereo[..count]);
    if count < dst.len() {
        dst[count..].fill(0);
    }
}

/// Maximum frames we allow queued in the shared buffer before `writable()`
/// throttles writes.
fn cap_queued_frames(buffer_frames: u32) -> u32 {
    let cap = (BLOCK_FRAMES * MAX_QUEUED_BLOCKS) as u32;
    buffer_frames.min(cap).max(BLOCK_FRAMES as u32)
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::{
        ffi::c_void,
        mem::size_of,
        slice,
        sync::{
            OnceLock,
            atomic::{AtomicBool, Ordering},
        },
    };
    use windows::{
        Win32::{
            Foundation::{CloseHandle, FALSE, HANDLE, RPC_E_CHANGED_MODE, WAIT_FAILED},
            Media::Audio::{
                AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED, AUDCLNT_E_DEVICE_IN_USE,
                AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                AUDCLNT_STREAMOPTIONS_NONE, AudioCategory_Communications, AudioCategory_Media,
                AudioClientProperties, IAudioClient, IAudioClient2, IAudioRenderClient, IMMDevice,
                IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eCommunications, eConsole,
                eRender,
            },
            System::{
                Com::{
                    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoIncrementMTAUsage,
                    CoInitializeEx, CoUninitialize,
                },
                Threading::{CreateEventW, WaitForMultipleObjects},
            },
        },
        core::{Interface, PCWSTR},
    };

    fn ensure_mta() {
        static MTA_COOKIE: OnceLock<()> = OnceLock::new();
        let _ = MTA_COOKIE.get_or_init(|| unsafe {
            let _ = CoIncrementMTAUsage();
        });
    }

    pub(crate) struct ComGuard {
        uninitialize: bool,
    }

    impl ComGuard {
        pub(crate) fn init() -> Self {
            ensure_mta();
            let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            Self {
                uninitialize: result.is_ok(),
            }
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.uninitialize {
                unsafe { CoUninitialize() };
            }
        }
    }

    struct EventHandle(HANDLE);

    unsafe impl Send for EventHandle {}
    unsafe impl Sync for EventHandle {}

    impl EventHandle {
        fn new() -> Result<Self, WasapiOpenError> {
            unsafe { CreateEventW(None, false, false, None) }
                .map(Self)
                .map_err(|err| {
                    WasapiOpenError::Other(format!("Не удалось создать событие WASAPI: {err}"))
                })
        }
    }

    impl Drop for EventHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                let _ = unsafe { CloseHandle(self.0) };
                self.0 = HANDLE::default();
            }
        }
    }

    pub(crate) struct WasapiOut {
        client: Option<IAudioClient>,
        render: Option<IAudioRenderClient>,
        sample_event: Option<EventHandle>,
        buffer_frames: u32,
        max_queued_frames: u32,
        input_channels: u16,
        failed: AtomicBool,
    }

    // Core Audio `IAudioClient` / `IAudioRenderClient` are MTA-agile when MTA
    // usage is kept alive via `CoIncrementMTAUsage` and `ComGuard`.
    unsafe impl Send for WasapiOut {}

    impl WasapiOut {
        pub(crate) fn open(
            endpoint: Option<&str>,
            role: DefaultRole,
            input_channels: u16,
        ) -> Result<Self, WasapiOpenError> {
            if !matches!(input_channels, 1 | 2) {
                return Err(WasapiOpenError::Other(
                    "Некорректное число каналов WASAPI.".to_owned(),
                ));
            }
            let _com = ComGuard::init();
            let enumerator: IMMDeviceEnumerator =
                unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(
                    |err| WasapiOpenError::Other(format!("Core Audio недоступен: {err}")),
                )?;

            let device: IMMDevice = match endpoint.filter(|id| !id.is_empty()) {
                Some(guid) => {
                    let wide: Vec<u16> = guid.encode_utf16().chain(std::iter::once(0)).collect();
                    unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())) }.map_err(|err| {
                        WasapiOpenError::Other(format!(
                            "Устройство вывода WASAPI недоступно: {err}"
                        ))
                    })?
                }
                None => {
                    let erole = match role {
                        DefaultRole::Communications => eCommunications,
                        DefaultRole::Multimedia => eConsole,
                    };
                    let dev = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, erole) };
                    match dev {
                        Ok(dev) => dev,
                        Err(_) if role == DefaultRole::Communications => {
                            unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
                                .map_err(|err| {
                                    WasapiOpenError::Other(format!(
                                        "Системное устройство вывода недоступно: {err}"
                                    ))
                                })?
                        }
                        Err(err) => {
                            return Err(WasapiOpenError::Other(format!(
                                "Системное устройство вывода недоступно: {err}"
                            )));
                        }
                    }
                }
            };

            let client: IAudioClient =
                unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|err| {
                    if err.code() == AUDCLNT_E_DEVICE_IN_USE {
                        WasapiOpenError::DeviceInUse(
                            "Устройство вывода занято в монопольном режиме.".to_owned(),
                        )
                    } else {
                        WasapiOpenError::Other(format!("Не удалось открыть IAudioClient: {err}"))
                    }
                })?;

            // Set stream category before `Initialize` so Windows routes voice
            // communications separately from media streams.
            if let Ok(client2) = client.cast::<IAudioClient2>() {
                let props = AudioClientProperties {
                    cbSize: size_of::<AudioClientProperties>() as u32,
                    bIsOffload: FALSE,
                    eCategory: match role {
                        DefaultRole::Communications => AudioCategory_Communications,
                        DefaultRole::Multimedia => AudioCategory_Media,
                    },
                    Options: AUDCLNT_STREAMOPTIONS_NONE,
                };
                let _ = unsafe { client2.SetClientProperties(&props) };
            }

            let block_align = WASAPI_CHANNELS * 2;
            let wave = WAVEFORMATEX {
                wFormatTag: 1, // WAVE_FORMAT_PCM
                nChannels: WASAPI_CHANNELS,
                nSamplesPerSec: WASAPI_RATE,
                nAvgBytesPerSec: WASAPI_RATE * u32::from(block_align),
                nBlockAlign: block_align,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

            let init_res = unsafe {
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    BUFFER_DURATION_100NS,
                    0,
                    &wave,
                    None,
                )
            };
            if let Err(err) = init_res {
                if err.code() == AUDCLNT_E_DEVICE_IN_USE {
                    return Err(WasapiOpenError::DeviceInUse(
                        "Устройство вывода занято в монопольном режиме.".to_owned(),
                    ));
                }
                if err.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
                    unsafe {
                        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, &wave, None)
                    }
                    .map_err(|err| {
                        if err.code() == AUDCLNT_E_DEVICE_IN_USE {
                            WasapiOpenError::DeviceInUse(
                                "Устройство вывода занято в монопольном режиме.".to_owned(),
                            )
                        } else {
                            WasapiOpenError::Other(format!(
                                "Не удалось инициализировать WASAPI: {err}"
                            ))
                        }
                    })?;
                } else {
                    return Err(WasapiOpenError::Other(format!(
                        "Не удалось инициализировать WASAPI: {err}"
                    )));
                }
            }

            let sample_event = EventHandle::new()?;
            unsafe { client.SetEventHandle(sample_event.0) }.map_err(|err| {
                WasapiOpenError::Other(format!("Не удалось привязать событие WASAPI: {err}"))
            })?;

            let buffer_frames = unsafe { client.GetBufferSize() }.map_err(|err| {
                WasapiOpenError::Other(format!("Не удалось получить размер буфера WASAPI: {err}"))
            })?;
            if buffer_frames < BLOCK_FRAMES as u32 {
                return Err(WasapiOpenError::Other(
                    "Буфер WASAPI меньше 10 мс блока.".to_owned(),
                ));
            }
            let render: IAudioRenderClient = unsafe { client.GetService() }.map_err(|err| {
                WasapiOpenError::Other(format!("Не удалось открыть IAudioRenderClient: {err}"))
            })?;
            unsafe { client.Start() }.map_err(|err| {
                WasapiOpenError::Other(format!("Не удалось запустить WASAPI playout: {err}"))
            })?;

            Ok(Self {
                client: Some(client),
                render: Some(render),
                sample_event: Some(sample_event),
                buffer_frames,
                max_queued_frames: cap_queued_frames(buffer_frames),
                input_channels,
                failed: AtomicBool::new(false),
            })
        }

        fn current_padding(&self) -> Option<u32> {
            let client = self.client.as_ref()?;
            match unsafe { client.GetCurrentPadding() } {
                Ok(padding) => Some(padding),
                Err(_) => {
                    self.failed.store(true, Ordering::Release);
                    None
                }
            }
        }
    }

    impl Sink for WasapiOut {
        fn writable(&self) -> bool {
            if self.failed.load(Ordering::Acquire) {
                return false;
            }
            let Some(padding) = self.current_padding() else {
                return false;
            };
            let available = self.buffer_frames.saturating_sub(padding);
            available >= BLOCK_FRAMES as u32
                && padding.saturating_add(BLOCK_FRAMES as u32) <= self.max_queued_frames
        }

        fn write(&mut self, block: &[i16]) -> bool {
            if self.failed.load(Ordering::Acquire) {
                return false;
            }
            let frames = block.len() / usize::from(self.input_channels);
            if frames == 0 || frames > BLOCK_FRAMES {
                return false;
            }
            let frames_u32 = frames as u32;
            let Some(padding) = self.current_padding() else {
                return false;
            };
            if self.buffer_frames.saturating_sub(padding) < frames_u32 {
                return false;
            }
            let Some(render) = self.render.as_ref() else {
                self.failed.store(true, Ordering::Release);
                return false;
            };
            let ptr = match unsafe { render.GetBuffer(frames_u32) } {
                Ok(ptr) => ptr,
                Err(_) => {
                    self.failed.store(true, Ordering::Release);
                    return false;
                }
            };
            if ptr.is_null() {
                self.failed.store(true, Ordering::Release);
                return false;
            }
            let out = unsafe {
                slice::from_raw_parts_mut(ptr.cast::<i16>(), frames * usize::from(WASAPI_CHANNELS))
            };
            if self.input_channels == 1 {
                write_mono_as_stereo(out, &block[..frames]);
            } else {
                write_stereo(out, block);
            }
            if unsafe { render.ReleaseBuffer(frames_u32, 0) }.is_err() {
                self.failed.store(true, Ordering::Release);
                return false;
            }
            true
        }

        fn failed(&self) -> bool {
            self.failed.load(Ordering::Acquire)
        }

        fn buffered_blocks(&self) -> u16 {
            if self.failed.load(Ordering::Acquire) {
                return 0;
            }
            let Some(padding) = self.current_padding() else {
                return 0;
            };
            padding
                .div_ceil(BLOCK_FRAMES as u32)
                .min(u32::from(u16::MAX)) as u16
        }

        fn wait_writable(&mut self, control: &WakeSignal, timeout: Duration) {
            if self.failed.load(Ordering::Acquire) || self.writable() {
                return;
            }
            let Some(sample_event) = self.sample_event.as_ref() else {
                control.wait(timeout);
                return;
            };
            let control_raw = control.raw_handle();
            let mut handles = [sample_event.0, HANDLE::default()];
            let count = if control_raw != 0 {
                handles[1] = HANDLE(control_raw as *mut c_void);
                2
            } else {
                1
            };
            let millis = winmm_out::wait_millis(timeout);
            let result = unsafe { WaitForMultipleObjects(&handles[..count], false, millis) };
            if result == WAIT_FAILED {
                self.failed.store(true, Ordering::Release);
            }
        }

        fn close(&mut self) {
            if let Some(client) = self.client.as_ref() {
                let _ = unsafe { client.Stop() };
            }
            self.render.take();
            self.client.take();
            self.sample_event.take();
        }
    }

    impl Drop for WasapiOut {
        fn drop(&mut self) {
            self.close();
        }
    }

    #[allow(dead_code)]
    fn _ignore_unused_rpc(hr: windows::core::HRESULT) -> bool {
        hr == RPC_E_CHANGED_MODE
    }
}

#[cfg(windows)]
pub(crate) use platform::ComGuard;
#[cfg(windows)]
use platform::WasapiOut;

#[cfg(not(windows))]
pub(crate) struct ComGuard;

#[cfg(not(windows))]
impl ComGuard {
    pub(crate) fn init() -> Self {
        Self
    }
}

/// Primary room playout opener: WASAPI shared mode (`eCommunications` +
/// `AudioCategory_Communications`), falling back to `WinOut` only if WASAPI
/// fails on a legacy/non-WASAPI driver.
pub(super) fn open_room_sink(
    endpoint: Option<&str>,
    winmm_index: u32,
    rate: u32,
) -> Result<Box<dyn Sink>, String> {
    #[cfg(windows)]
    if rate == WASAPI_RATE && (endpoint.is_some() || winmm_index == WAVE_MAPPER) {
        match WasapiOut::open(endpoint, DefaultRole::Communications, 1) {
            Ok(sink) => return Ok(Box::new(sink)),
            Err(WasapiOpenError::DeviceInUse(msg)) => {
                if let Some(selected_guid) = endpoint {
                    if let Some((comm_guid, comm_name)) =
                        crate::devices::default_endpoint_info(false, true)
                    {
                        if comm_guid != selected_guid
                            && !crate::devices::is_virtual_mixer_name(&comm_name)
                        {
                            if let Ok(sink) =
                                WasapiOut::open(Some(&comm_guid), DefaultRole::Communications, 1)
                            {
                                return Ok(Box::new(sink));
                            }
                        }
                    }
                    // Try WinMM on the explicit index only (never silently dump
                    // an exclusively locked headset onto WAVE_MAPPER / eConsole).
                    if winmm_index != WAVE_MAPPER {
                        if let Ok(sink) = WinOut::open(winmm_index, rate) {
                            return Ok(Box::new(sink));
                        }
                    }
                    return Err(msg);
                }
            }
            Err(WasapiOpenError::Other(_)) => {}
        }
    }
    #[cfg(not(windows))]
    let _ = endpoint;
    Ok(Box::new(WinOut::open(winmm_index, rate)?))
}

/// Primary stream-viewer playout opener: WASAPI shared mode (`eConsole` +
/// `AudioCategory_Media`), falling back to `WinOut::open_channels` only if
/// WASAPI fails on a legacy/non-WASAPI driver.
pub(super) fn open_viewer_sink(
    endpoint: Option<&str>,
    winmm_index: u32,
    rate: u32,
    channels: u16,
) -> Result<Box<dyn Sink>, String> {
    #[cfg(windows)]
    if rate == WASAPI_RATE
        && channels == WASAPI_CHANNELS
        && (endpoint.is_some() || winmm_index == WAVE_MAPPER)
    {
        if let Ok(sink) = WasapiOut::open(endpoint, DefaultRole::Multimedia, channels) {
            return Ok(Box::new(sink));
        }
    }
    #[cfg(not(windows))]
    let _ = endpoint;
    Ok(Box::new(WinOut::open_channels(
        winmm_index,
        rate,
        channels,
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mono_blocks_expand_cleanly_to_stereo_pairs() {
        let mono: Vec<i16> = (0..BLOCK_FRAMES).map(|i| (i as i16) - 200).collect();
        let mut stereo = vec![0_i16; BLOCK_FRAMES * 2];
        write_mono_as_stereo(&mut stereo, &mono);
        for (frame, &sample) in mono.iter().enumerate() {
            assert_eq!(stereo[frame * 2], sample);
            assert_eq!(stereo[frame * 2 + 1], sample);
        }
    }

    #[test]
    fn stereo_blocks_copy_verbatim() {
        let mut src = vec![0_i16; BLOCK_FRAMES * 2];
        for frame in 0..BLOCK_FRAMES {
            src[frame * 2] = frame as i16;
            src[frame * 2 + 1] = -(frame as i16);
        }
        let mut dst = vec![0_i16; BLOCK_FRAMES * 2];
        write_stereo(&mut dst, &src);
        assert_eq!(dst, src);
    }

    #[test]
    fn large_driver_buffers_are_capped_at_thirty_milliseconds() {
        assert_eq!(cap_queued_frames(960), 960);
        assert_eq!(cap_queued_frames(1_440), 1_440);
        assert_eq!(cap_queued_frames(4_800), (BLOCK_FRAMES * 3) as u32);
    }
}
