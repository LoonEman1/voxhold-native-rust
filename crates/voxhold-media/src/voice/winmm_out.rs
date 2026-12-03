//! WinMM `waveOut` sink for the software playout mixer.
//!
//! Four 10 ms buffers at 48 kHz mono 16-bit; a buffer is only refilled after
//! the driver reports `WHDR_DONE`, so the device clock paces the mixer. The
//! same polling style is used by `capture::winmm` for the microphone.
//!
//! Live risk: resolution enumerates the device list, and `waveOutOpen` runs
//! afterwards. Windows may reuse or reorder WinMM indexes between those two
//! calls; a fake device list cannot reproduce that race. A post-open identity
//! check is not available here, so live acceptance must cover a USB change
//! between switching and opening.

use std::{mem::size_of, ptr, thread::sleep, time::Duration};

const WAVE_FORMAT_PCM: u16 = 1;
const CALLBACK_NULL: usize = 0;
const WHDR_DONE: u32 = 0x0000_0001;
const BUFFERS: usize = 4;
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
        });
    };
    if let Some(device) = devices
        .iter()
        .find(|device| device.endpoint.as_deref() == Some(saved))
    {
        return Ok(ChosenOutput {
            index: device.index,
            applied: Some(device.id()),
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
            devices.push(OutputDevice {
                index,
                name: String::from_utf16_lossy(&caps.name[..end]),
                endpoint: crate::devices::output_endpoint_id(index),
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
    fn close(&mut self);
}

/// Opens one sink. The playout keeps the factory so a resume/device switch uses
/// the same implementation (the unit tests substitute a fake).
pub(super) type OpenSink = Box<dyn Fn(u32, u32) -> Result<Box<dyn Sink>, String> + Send + Sync>;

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

    fn close(&mut self) {
        WinOut::close(self);
    }
}

pub(super) struct WinOut {
    handle: usize,
    buffers: Vec<Box<[i16; crate::mixer::BLOCK_SAMPLES]>>,
    headers: Box<[WaveHdr]>,
    /// Header indexes currently owned by the driver.
    in_flight: [bool; BUFFERS],
    prepared: usize,
    failed: bool,
}

// The handle and buffers live on the playout thread; the value only moves
// there once.
unsafe impl Send for WinOut {}

impl WinOut {
    pub(super) fn open(index: u32, rate: u32) -> Result<Self, String> {
        let format = WaveFormatEx {
            format_tag: WAVE_FORMAT_PCM,
            channels: 1,
            samples_per_sec: rate,
            avg_bytes_per_sec: rate * 2,
            block_align: 2,
            bits_per_sample: 16,
            cb_size: 0,
        };
        let mut handle = 0_usize;
        let code = unsafe { waveOutOpen(&mut handle, index, &format, CALLBACK_NULL, 0, 0) };
        if code != 0 {
            return Err(format!(
                "Не удалось открыть устройство воспроизведения Windows ({code})."
            ));
        }
        Ok(Self {
            handle,
            buffers: (0..BUFFERS)
                .map(|_| Box::new([0_i16; crate::mixer::BLOCK_SAMPLES]))
                .collect(),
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
            prepared: 0,
            failed: false,
        })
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
        if self.prepared <= index {
            unsafe {
                (*header).data = self.buffers[index].as_mut_ptr().cast();
                (*header).buffer_length = (crate::mixer::BLOCK_SAMPLES * 2) as u32;
                (*header).bytes_recorded = 0;
                (*header).flags = 0;
            }
            if unsafe { waveOutPrepareHeader(self.handle, header, size) } != 0 {
                self.failed = true;
                return false;
            }
            self.prepared = index + 1;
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

    pub(super) fn close(&mut self) {
        if self.handle == 0 {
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
        for index in 0..self.prepared {
            if unsafe {
                waveOutUnprepareHeader(
                    self.handle,
                    &mut self.headers[index],
                    size_of::<WaveHdr>() as u32,
                )
            } != 0
            {
                self.failed = true;
                self.prepared = 0;
                return;
            }
        }
        if unsafe { waveOutClose(self.handle) } != 0 {
            self.failed = true;
            self.prepared = 0;
            return;
        }
        self.handle = 0;
        self.prepared = 0;
    }
}

impl Drop for WinOut {
    fn drop(&mut self) {
        self.close();
        if self.handle != 0 {
            // The driver still owns the headers and PCM. Freeing them now
            // would be a use-after-free inside winmm.
            std::mem::forget(std::mem::take(&mut self.buffers));
            std::mem::forget(std::mem::take(&mut self.headers));
        }
    }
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
