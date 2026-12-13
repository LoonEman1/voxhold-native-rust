//! WinMM `waveOut` sink for the software playout mixer.
//!
//! Four 10 ms buffers at 48 kHz PCM 16-bit (mono or stereo); a buffer is only
//! refilled after the driver reports `WHDR_DONE`, with `CALLBACK_EVENT` waking
//! the playout thread instead of fixed-interval polling.
//!
//! Live risk: resolution enumerates the device list, and `waveOutOpen` runs
//! afterwards. Windows may reuse or reorder WinMM indexes between those two
//! calls; a fake device list cannot reproduce that race. A post-open identity
//! check is not available here, so live acceptance must cover a USB change
//! between switching and opening.

#[cfg(not(windows))]
use std::sync::{Condvar, Mutex};
use std::{mem::size_of, ptr, thread::sleep, time::Duration};

const WAVE_FORMAT_PCM: u16 = 1;
const CALLBACK_EVENT: u32 = 0x0005_0000;
const WHDR_DONE: u32 = 0x0000_0001;
#[cfg(windows)]
const WAIT_FAILED: u32 = 0xFFFF_FFFF;
const BUFFERS: usize = 4;
const BLOCK_FRAMES: usize = crate::mixer::BLOCK_SAMPLES;
const CLOSE_RETRIES: usize = 25;

#[repr(C)]
struct WaveFormatEx {
    format_tag: u16,
    channels: u16,
    samples_per_sec: u32,
    avg_bytes_per_sec: u32,
    block_align: u16,
    bits_per_sample: u16,
    cb_size: u16,
}

#[repr(C)]
struct WaveHdr {
    data: *mut u8,
    buffer_length: u32,
    bytes_recorded: u32,
    user: usize,
    flags: u32,
    loops: u32,
    next: *mut WaveHdr,
    reserved: usize,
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
    fn waveOutOpen(
        handle: *mut usize,
        device: u32,
        format: *const WaveFormatEx,
        callback: usize,
        instance: usize,
        flags: u32,
    ) -> u32;
    fn waveOutClose(handle: usize) -> u32;
    fn waveOutPrepareHeader(handle: usize, header: *mut WaveHdr, size: u32) -> u32;
    fn waveOutUnprepareHeader(handle: usize, header: *mut WaveHdr, size: u32) -> u32;
    fn waveOutWrite(handle: usize, header: *mut WaveHdr, size: u32) -> u32;
    fn waveOutReset(handle: usize) -> u32;
    fn waveOutGetNumDevs() -> u32;
    fn waveOutGetDevCapsW(id: usize, caps: *mut WaveOutCaps, size: u32) -> u32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateEventW(
        attributes: *const std::ffi::c_void,
        manual_reset: i32,
        initial_state: i32,
        name: *const u16,
    ) -> usize;
    fn SetEvent(handle: usize) -> i32;
    fn WaitForMultipleObjects(
        count: u32,
        handles: *const usize,
        wait_all: i32,
        milliseconds: u32,
    ) -> u32;
    fn WaitForSingleObject(handle: usize, milliseconds: u32) -> u32;
    fn CloseHandle(handle: usize) -> i32;
}

pub(super) fn wait_millis(timeout: Duration) -> u32 {
    ((timeout.as_nanos() + 999_999) / 1_000_000).min(u128::from(u32::MAX)) as u32
}

/// Cross-thread wakeup signal for event-driven playout threads.
#[cfg(windows)]
pub(crate) struct WakeSignal {
    handle: usize,
}

#[cfg(windows)]
unsafe impl Send for WakeSignal {}
#[cfg(windows)]
unsafe impl Sync for WakeSignal {}

#[cfg(windows)]
impl WakeSignal {
    pub(crate) fn new() -> Self {
        let handle = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
        Self { handle }
    }

    pub(crate) fn signal(&self) {
        if self.handle != 0 {
            unsafe {
                SetEvent(self.handle);
            }
        }
    }

    pub(crate) fn wait(&self, timeout: Duration) {
        if self.handle != 0 {
            unsafe {
                WaitForSingleObject(self.handle, wait_millis(timeout));
            }
        } else if !timeout.is_zero() {
            sleep(timeout);
        }
    }

    pub(crate) fn raw_handle(&self) -> usize {
        self.handle
    }
}

#[cfg(windows)]
impl Drop for WakeSignal {
    fn drop(&mut self) {
        if self.handle != 0 {
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = 0;
        }
    }
}

#[cfg(not(windows))]
pub(crate) struct WakeSignal {
    state: (Mutex<bool>, Condvar),
}

#[cfg(not(windows))]
impl WakeSignal {
    pub(crate) fn new() -> Self {
        Self {
            state: (Mutex::new(false), Condvar::new()),
        }
    }

    pub(crate) fn signal(&self) {
        if let Ok(mut pending) = self.state.0.lock() {
            *pending = true;
            self.state.1.notify_one();
        }
    }

    pub(crate) fn wait(&self, timeout: Duration) {
        let Ok(mut pending) = self.state.0.lock() else {
            return;
        };
        if *pending {
            *pending = false;
            return;
        }
        if timeout.is_zero() {
            return;
        }
        let (mut guard, _) = self
            .state
            .1
            .wait_timeout_while(pending, timeout, |flag| !*flag)
            .unwrap_or_else(|err| err.into_inner());
        *guard = false;
    }
}

impl Default for WakeSignal {
    fn default() -> Self {
        Self::new()
    }
}

/// Windows default endpoint. It is resolved by Windows at open time, so a
/// changed default is followed without rewriting the saved preference.
pub(super) const WAVE_MAPPER: u32 = 0xFFFF_FFFF;

/// One current WinMM render endpoint. `endpoint` is the stable Core Audio id
/// queried through `waveOutMessage`; `None` is the fallback for older drivers
/// that do not answer the query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct OutputDevice {
    pub(super) index: u32,
    pub(super) name: String,
    pub(super) endpoint: Option<String>,
}

impl OutputDevice {
    /// The id preferences store: the stable endpoint when the driver exposes
    /// it, otherwise the legacy `index:name` pair. The legacy form is only a
    /// resolution hint; its numeric part is never trusted on its own.
    pub(super) fn id(&self) -> String {
        self.endpoint
            .clone()
            .unwrap_or_else(|| format!("{}:{}", self.index, self.name))
    }
}

/// A switch that failed before a sink could be opened or queued. Resolution
/// failures carry the user-facing reason so the session can report it instead
/// of a generic "unavailable" notice.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum SwitchFailure {
    Resolve(&'static str),
    Open(String),
}

pub(super) const OUTPUT_NAME_AMBIGUOUS: &str =
    "Несколько устройств воспроизведения с одинаковым именем; выберите устройство повторно.";
pub(super) const OUTPUT_PREFIX_AMBIGUOUS: &str =
    "Не удалось однозначно определить устройство воспроизведения; выберите его повторно.";
pub(super) const OUTPUT_NAME_MISSING: &str =
    "В сохранённых настройках нет имени устройства воспроизведения; выберите его повторно.";
pub(super) const OUTPUT_UNAVAILABLE: &str = "Выбранное устройство воспроизведения недоступно.";

/// A resolved output. `applied` is the stable device id, or `None` for the
/// Windows default. It is not necessarily the requested string: a legacy
/// `index:name` is migrated to the current endpoint id when unambiguous.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ChosenOutput {
    pub(super) index: u32,
    pub(super) applied: Option<String>,
    /// Core Audio endpoint GUID when the chosen device exposes one (`None` for
    /// system default or legacy drivers without Core Audio endpoint IDs).
    pub(super) endpoint: Option<String>,
}

/// Resolve a saved output preference against a device list. New preferences
/// store the endpoint id and match exactly. A legacy `index:name` (or a bare
/// name) is matched by exact name and then by a unique prefix; the numeric
/// index is never trusted because WinMM reuses and reorders it. Two identical
/// names are ambiguous and must never silently open the first one.
pub(super) fn choose_output(
    saved: Option<&str>,
    devices: &[OutputDevice],
) -> Result<ChosenOutput, &'static str> {
    let Some(saved) = saved.filter(|id| !id.is_empty()) else {
        return Ok(ChosenOutput {
            index: WAVE_MAPPER,
            applied: None,
            endpoint: None,
        });
    };
    if let Some(device) = devices
        .iter()
        .find(|device| device.endpoint.as_deref() == Some(saved))
    {
        return Ok(ChosenOutput {
            index: device.index,
            applied: Some(device.id()),
            endpoint: device.endpoint.clone(),
        });
    }
    let name = match saved.split_once(':') {
        Some((index, name)) if index.parse::<u32>().is_ok() => name,
        _ => saved,
    };
    if name.is_empty() {
        return Err(OUTPUT_NAME_MISSING);
    }
    let exact: Vec<_> = devices
        .iter()
        .filter(|device| device.name == name)
        .collect();
    match exact.as_slice() {
        [device] => {
            return Ok(ChosenOutput {
                index: device.index,
                applied: Some(device.id()),
                endpoint: device.endpoint.clone(),
            });
        }
        [] => {}
        _ => return Err(OUTPUT_NAME_AMBIGUOUS),
    }
    let prefix: Vec<_> = devices
        .iter()
        .filter(|device| device.name.starts_with(name))
        .collect();
    match prefix.as_slice() {
        [device] => Ok(ChosenOutput {
            index: device.index,
            applied: Some(device.id()),
            endpoint: device.endpoint.clone(),
        }),
        [] => Err(OUTPUT_UNAVAILABLE),
        _ => Err(OUTPUT_PREFIX_AMBIGUOUS),
    }
}

/// Resolve against the live WinMM list. `None` means the saved id names no
/// current device (or is ambiguous), never a guessed numeric index.
pub(super) fn resolve_output(id: &str) -> Option<u32> {
    if id.is_empty() {
        return Some(WAVE_MAPPER);
    }
    choose_output(Some(id), &output_devices())
        .ok()
        .map(|chosen| chosen.index)
}

pub(super) fn output_devices() -> Vec<OutputDevice> {
    let friendly = crate::devices::friendly_names_map();
    let mut devices = Vec::new();
    for index in 0..unsafe { waveOutGetNumDevs() } {
        let mut caps: WaveOutCaps = unsafe { std::mem::zeroed() };
        if unsafe { waveOutGetDevCapsW(index as usize, &mut caps, size_of::<WaveOutCaps>() as u32) }
            == 0
        {
            let end = caps
                .name
                .iter()
                .position(|value| *value == 0)
                .unwrap_or(caps.name.len());
            let winmm_name = String::from_utf16_lossy(&caps.name[..end]);
            let endpoint = crate::devices::output_endpoint_id(index);
            let name = endpoint
                .as_deref()
                .and_then(|eid| friendly.get(eid))
                .cloned()
                .unwrap_or(winmm_name);
            devices.push(OutputDevice {
                index,
                name,
                endpoint,
            });
        }
    }
    devices
}

/// The sink behind the software mixer. A trait so the recovery tests can
/// inject an open sequence without a Windows device.
pub(super) trait Sink: Send {
    fn writable(&self) -> bool;
    fn write(&mut self, block: &[i16]) -> bool;
    fn failed(&self) -> bool;
    /// Whole 10 ms blocks the device still holds (used for the latency report).
    fn buffered_blocks(&self) -> u16;
    fn wait_writable(&mut self, control: &WakeSignal, timeout: Duration) {
        if !self.failed() {
            control.wait(timeout);
        }
    }
    fn close(&mut self);
}

/// Opens one sink. The playout keeps the factory so a resume/device switch uses
/// the same implementation (the unit tests substitute a fake).
#[cfg(test)]
pub(super) type OpenSink = Box<dyn Fn(u32, u32) -> Result<Box<dyn Sink>, String> + Send + Sync>;

/// Endpoint-aware sink opener used by production WASAPI + WinMM fallback.
pub(super) type OpenEndpointSink =
    Box<dyn Fn(Option<&str>, u32, u32) -> Result<Box<dyn Sink>, String> + Send + Sync>;

#[cfg(test)]
#[allow(dead_code)]
pub(super) fn default_open(index: u32, rate: u32) -> Result<Box<dyn Sink>, String> {
    Ok(Box::new(WinOut::open(index, rate)?))
}

impl Sink for WinOut {
    fn writable(&self) -> bool {
        WinOut::writable(self)
    }

    fn write(&mut self, block: &[i16]) -> bool {
        WinOut::write(self, block)
    }

    fn failed(&self) -> bool {
        WinOut::failed(self)
    }

    fn buffered_blocks(&self) -> u16 {
        (0..BUFFERS)
            .filter(|index| {
                self.in_flight[*index] && {
                    let flags =
                        unsafe { ptr::read_volatile(&self.headers[*index].flags as *const u32) };
                    flags & WHDR_DONE == 0
                }
            })
            .count() as u16
    }

    fn wait_writable(&mut self, control: &WakeSignal, timeout: Duration) {
        WinOut::wait_writable(self, control, timeout);
    }

    fn close(&mut self) {
        WinOut::close(self);
    }
}

pub(super) struct WinOut {
    handle: usize,
    done_event: usize,
    buffers: Vec<Box<[i16]>>,
    headers: Box<[WaveHdr]>,
    /// Header indexes currently owned by the driver.
    in_flight: [bool; BUFFERS],
    prepared: [bool; BUFFERS],
    failed: bool,
}

// The handle and buffers live on the playout thread; the value only moves
// there once.
unsafe impl Send for WinOut {}

impl WinOut {
    pub(super) fn open(index: u32, rate: u32) -> Result<Self, String> {
        Self::open_channels(index, rate, 1)
    }

    pub(super) fn open_channels(index: u32, rate: u32, channels: u16) -> Result<Self, String> {
        if channels == 0 {
            return Err("Некорректное число каналов воспроизведения.".to_owned());
        }
        if rate == 0 {
            return Err("Некорректная частота дискретизации воспроизведения.".to_owned());
        }
        let format = Self::pcm_format(rate, channels);
        let done_event = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
        if done_event == 0 {
            return Err("Не удалось создать событие устройства воспроизведения.".to_owned());
        }
        let mut handle = 0_usize;
        let code =
            unsafe { waveOutOpen(&mut handle, index, &format, done_event, 0, CALLBACK_EVENT) };
        if code != 0 {
            unsafe {
                CloseHandle(done_event);
            }
            return Err(format!(
                "Не удалось открыть устройство воспроизведения Windows ({code})."
            ));
        }
        let mut out = Self {
            handle,
            done_event,
            buffers: Self::allocate_buffers(channels),
            headers: (0..BUFFERS)
                .map(|_| WaveHdr {
                    data: ptr::null_mut(),
                    buffer_length: 0,
                    bytes_recorded: 0,
                    user: 0,
                    flags: 0,
                    loops: 0,
                    next: ptr::null_mut(),
                    reserved: 0,
                })
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            in_flight: [false; BUFFERS],
            prepared: [false; BUFFERS],
            failed: false,
        };
        let size = size_of::<WaveHdr>() as u32;
        for index in 0..BUFFERS {
            let header = &mut out.headers[index] as *mut WaveHdr;
            unsafe {
                (*header).data = out.buffers[index].as_mut_ptr().cast();
                (*header).buffer_length = (out.buffers[index].len() * 2) as u32;
                (*header).bytes_recorded = 0;
                (*header).flags = 0;
            }
            if unsafe { waveOutPrepareHeader(out.handle, header, size) } != 0 {
                out.close();
                return Err("Не удалось подготовить буфер воспроизведения Windows.".to_owned());
            }
            out.prepared[index] = true;
        }
        Ok(out)
    }

    fn pcm_format(rate: u32, channels: u16) -> WaveFormatEx {
        let block_align = channels.saturating_mul(2);
        let avg_bytes_per_sec = rate.saturating_mul(u32::from(block_align));
        WaveFormatEx {
            format_tag: WAVE_FORMAT_PCM,
            channels,
            samples_per_sec: rate,
            avg_bytes_per_sec,
            block_align,
            bits_per_sample: 16,
            cb_size: 0,
        }
    }

    fn allocate_buffers(channels: u16) -> Vec<Box<[i16]>> {
        let samples = BLOCK_FRAMES * usize::from(channels);
        (0..BUFFERS)
            .map(|_| vec![0_i16; samples].into_boxed_slice())
            .collect()
    }

    #[cfg(test)]
    pub(super) fn layout_check(rate: u32, channels: u16) -> LayoutCheck {
        let format = Self::pcm_format(rate, channels);
        let buffers = Self::allocate_buffers(channels);
        LayoutCheck {
            channels: format.channels,
            samples_per_sec: format.samples_per_sec,
            block_align: format.block_align,
            avg_bytes_per_sec: format.avg_bytes_per_sec,
            bits_per_sample: format.bits_per_sample,
            buffer_count: buffers.len(),
            buffer_samples: buffers[0].len(),
            buffer_bytes: buffers[0].len() * size_of::<i16>(),
        }
    }

    fn free_slot(&self) -> Option<usize> {
        for index in 0..BUFFERS {
            if !self.in_flight[index] {
                return Some(index);
            }
            let flags = unsafe { ptr::read_volatile(&self.headers[index].flags as *const u32) };
            if flags & WHDR_DONE != 0 {
                return Some(index);
            }
        }
        None
    }

    /// Whether the driver can take another block now.
    pub(super) fn writable(&self) -> bool {
        !self.failed && self.free_slot().is_some()
    }

    pub(super) fn wait_writable(&mut self, control: &WakeSignal, timeout: Duration) {
        if self.failed || self.handle == 0 || self.done_event == 0 || self.writable() {
            return;
        }
        #[cfg(windows)]
        {
            let control_handle = control.raw_handle();
            let handles = [self.done_event, control_handle];
            let count = if control_handle != 0 { 2 } else { 1 };
            let result =
                unsafe { WaitForMultipleObjects(count, handles.as_ptr(), 0, wait_millis(timeout)) };
            if result == WAIT_FAILED {
                self.failed = true;
            }
        }
        #[cfg(not(windows))]
        {
            control.wait(timeout);
        }
    }

    /// Queue one block. Returns false when every buffer is still in flight or
    /// the device failed; the caller counts that as a dropped block.
    pub(super) fn write(&mut self, block: &[i16]) -> bool {
        if self.failed {
            return false;
        }
        let Some(index) = self.free_slot() else {
            return false;
        };
        let size = size_of::<WaveHdr>() as u32;
        let header = &mut self.headers[index] as *mut WaveHdr;
        if !self.prepared[index] {
            unsafe {
                (*header).data = self.buffers[index].as_mut_ptr().cast();
                (*header).buffer_length = (self.buffers[index].len() * 2) as u32;
                (*header).bytes_recorded = 0;
                (*header).flags = 0;
            }
            if unsafe { waveOutPrepareHeader(self.handle, header, size) } != 0 {
                self.failed = true;
                return false;
            }
            self.prepared[index] = true;
        }
        let buffer = &mut self.buffers[index];
        let count = block.len().min(buffer.len());
        buffer[..count].copy_from_slice(&block[..count]);
        for sample in buffer[count..].iter_mut() {
            *sample = 0;
        }
        unsafe {
            (*header).buffer_length = (buffer.len() * 2) as u32;
            // Keep WHDR_PREPARED set: only the completion bit is cleared before
            // the next write. Zeroing the whole field would unprepare the
            // header from the driver's point of view.
            (*header).flags &= !WHDR_DONE;
        }
        if unsafe { waveOutWrite(self.handle, header, size) } != 0 {
            self.failed = true;
            return false;
        }
        self.in_flight[index] = true;
        true
    }

    pub(super) fn failed(&self) -> bool {
        self.failed
    }

    fn close_done_event(&mut self) {
        if self.done_event != 0 {
            unsafe {
                CloseHandle(self.done_event);
            }
            self.done_event = 0;
        }
    }

    pub(super) fn close(&mut self) {
        if self.handle == 0 {
            self.close_done_event();
            return;
        }
        let mut reset = 1;
        for _ in 0..CLOSE_RETRIES {
            reset = unsafe { waveOutReset(self.handle) };
            if reset == 0 {
                break;
            }
            sleep(Duration::from_millis(2));
        }
        if reset != 0 {
            self.failed = true;
            return;
        }
        let mut all_unprepared = true;
        for index in 0..BUFFERS {
            if !self.prepared[index] {
                continue;
            }
            if unsafe {
                waveOutUnprepareHeader(
                    self.handle,
                    &mut self.headers[index],
                    size_of::<WaveHdr>() as u32,
                )
            } == 0
            {
                self.prepared[index] = false;
                self.in_flight[index] = false;
            } else {
                self.failed = true;
                all_unprepared = false;
            }
        }
        if !all_unprepared {
            return;
        }
        if unsafe { waveOutClose(self.handle) } != 0 {
            self.failed = true;
            return;
        }
        self.handle = 0;
        self.close_done_event();
    }
}

impl Drop for WinOut {
    fn drop(&mut self) {
        self.close();
        if self.handle != 0 {
            // The driver still owns the headers, PCM, and callback event.
            // Freeing or closing them now would be a use-after-free inside winmm.
            std::mem::forget(std::mem::take(&mut self.buffers));
            std::mem::forget(std::mem::take(&mut self.headers));
            self.done_event = 0;
        }
    }
}

#[cfg(test)]
pub(super) struct LayoutCheck {
    pub(super) channels: u16,
    pub(super) samples_per_sec: u32,
    pub(super) block_align: u16,
    pub(super) avg_bytes_per_sec: u32,
    pub(super) bits_per_sample: u16,
    pub(super) buffer_count: usize,
    pub(super) buffer_samples: usize,
    pub(super) buffer_bytes: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(index: u32, name: &str, endpoint: Option<&str>) -> OutputDevice {
        OutputDevice {
            index,
            name: name.to_owned(),
            endpoint: endpoint.map(str::to_owned),
        }
    }

    #[test]
    fn an_empty_saved_output_is_the_windows_default() {
        let chosen = choose_output(None, &[]).expect("the default needs no device");
        assert_eq!(chosen.index, WAVE_MAPPER);
        assert_eq!(chosen.applied, None);
        let chosen = choose_output(Some(""), &[]).expect("an empty id is the default");
        assert_eq!(chosen.index, WAVE_MAPPER);
        assert_eq!(chosen.applied, None);
    }

    #[test]
    fn two_identical_short_names_are_ambiguous_and_never_open_the_first() {
        let devices = [
            device(0, "Speakers", Some("endpoint-a")),
            device(1, "Speakers", Some("endpoint-b")),
        ];
        for saved in ["0:Speakers", "Speakers", "Speak"] {
            let error = choose_output(Some(saved), &devices)
                .expect_err("two identical names must not pick one");
            assert!(
                error == OUTPUT_NAME_AMBIGUOUS || error == OUTPUT_PREFIX_AMBIGUOUS,
                "{saved} must report the duplicate-name cause"
            );
        }
    }

    #[test]
    fn a_legacy_index_permutation_resolves_by_its_unique_name() {
        let devices = [
            device(0, "Headset", Some("endpoint-headset")),
            device(5, "Speakers", Some("endpoint-speakers")),
        ];
        let chosen = choose_output(Some("0:Speakers"), &devices).expect("unique name");
        assert_eq!(chosen.index, 5, "the saved index is not trusted");
        assert_eq!(chosen.applied.as_deref(), Some("endpoint-speakers"));
        let chosen = choose_output(Some("Speakers"), &devices).expect("bare unique name");
        assert_eq!(chosen.index, 5);
    }

    #[test]
    fn a_unique_prefix_migrates_but_a_shared_prefix_does_not() {
        let devices = [device(2, "USB Headset", Some("endpoint-usb"))];
        let chosen = choose_output(Some("1:USB Head"), &devices).expect("unique prefix");
        assert_eq!(chosen.index, 2);
        assert_eq!(chosen.applied.as_deref(), Some("endpoint-usb"));

        let ambiguous = [
            device(0, "USB Headset A", None),
            device(1, "USB Headset B", None),
        ];
        assert!(choose_output(Some("9:USB Headset"), &ambiguous).is_err());
    }

    #[test]
    fn an_empty_legacy_name_is_refused() {
        let devices = [device(0, "Speakers", Some("endpoint-speakers"))];
        assert_eq!(
            choose_output(Some("0:"), &devices),
            Err(OUTPUT_NAME_MISSING),
            "an empty name cannot select the first row"
        );
    }

    #[test]
    fn a_removed_selected_device_does_not_fall_back_to_its_numeric_index() {
        let devices = [device(0, "Speakers", Some("endpoint-speakers"))];
        assert!(
            choose_output(Some("7:USB DAC"), &devices).is_err(),
            "a missing device is a reason to report, not another device to open"
        );
        assert!(choose_output(Some("7"), &devices).is_err());
    }

    #[test]
    fn an_exact_endpoint_id_wins_over_a_duplicate_name() {
        let devices = [
            device(0, "Speakers", Some("endpoint-a")),
            device(1, "Speakers", Some("endpoint-b")),
        ];
        let chosen = choose_output(Some("endpoint-b"), &devices).expect("exact endpoint");
        assert_eq!(chosen.index, 1);
        assert_eq!(chosen.applied.as_deref(), Some("endpoint-b"));
    }

    #[test]
    fn a_driver_without_endpoint_ids_keeps_the_legacy_id() {
        let devices = [device(4, "Speakers", None)];
        let chosen = choose_output(Some("0:Speakers"), &devices).expect("legacy name");
        assert_eq!(chosen.index, 4);
        assert_eq!(chosen.applied.as_deref(), Some("4:Speakers"));
    }
}
