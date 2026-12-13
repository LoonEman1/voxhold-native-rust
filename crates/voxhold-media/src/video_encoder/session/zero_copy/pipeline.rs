//! Pipeline lifecycle, timers, and dynamic resize helpers for `ZeroCopyGpuEncoder`.

use std::{
    collections::VecDeque,
    ffi::c_void,
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND},
        Graphics::Direct3D11::{
            D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Resource,
            ID3D11Texture2D,
        },
        Media::MediaFoundation::{
            ICodecAPI, IMFMediaEventGenerator, IMFTransform, MF_VERSION, MFSTARTUP_FULL,
            MFShutdown, MFStartup, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
            MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER,
            MFT_OUTPUT_STREAM_INFO, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
        },
        System::{
            Threading::{
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, SetWaitableTimer,
                TIMER_ALL_ACCESS, WaitForSingleObject,
            },
            WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
        },
        UI::WindowsAndMessaging::{IsIconic, IsWindow},
    },
    core::{GUID, Interface, PCWSTR},
};

use super::super::windows::{
    INPUT_QUEUE, Shared, apply_bitrate, configure_low_latency, shared_bitrate, stop_stream,
};
use super::{activate_d3d11, pack_size};
use crate::publisher::Resolution;
use crate::screen_capture::{
    PreviewDemand, PreviewStore, PreviewThrottle, ScreenSource, SourceKind, wgc::WgcCapture,
};
use crate::video_encoder::{
    AdapterEvidence, AdapterInfo, Codec, EncodeQuery,
    d3d11::{D3d11Context, D3d11VideoConverter, is_device_lost_error},
    windows::sequence_header,
};

pub(super) const RESIZE_DEBOUNCE: Duration = Duration::from_millis(500);
pub(super) const TDR_RECOVERY_WAIT: Duration = Duration::from_millis(500);

/// High-resolution waitable timer so 60-120 FPS capture loops do not sleep
/// for Windows' default 15.6 ms system clock tick.
pub(super) struct HighResTimer {
    handle: Option<HANDLE>,
}

impl HighResTimer {
    pub(super) fn new() -> Self {
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        }
        .ok();
        Self { handle }
    }

    pub(super) fn wait(&self, duration: Duration) {
        let Some(handle) = self.handle else {
            thread::sleep(duration);
            return;
        };
        let due_100ns = -((duration.as_nanos() / 100).max(1) as i64);
        let ok = unsafe { SetWaitableTimer(handle, &due_100ns, 0, None, None, false) }.is_ok();
        if ok {
            let timeout_ms = (duration.as_millis() as u32).saturating_add(5).max(1);
            unsafe {
                let _ = WaitForSingleObject(handle, timeout_ms);
            }
        } else {
            thread::sleep(duration);
        }
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
    }
}

pub(super) struct WinRtMfPlatform {
    ro: bool,
    mf: bool,
}

impl WinRtMfPlatform {
    pub(super) fn new() -> Self {
        let ro = unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_ok();
        let mf = if ro {
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.is_ok()
        } else {
            false
        };
        Self { ro, mf }
    }

    pub(super) fn is_ready(&self) -> bool {
        self.ro && self.mf
    }
}

impl Drop for WinRtMfPlatform {
    fn drop(&mut self) {
        if self.mf {
            unsafe {
                let _ = MFShutdown();
            }
        }
        if self.ro {
            unsafe {
                RoUninitialize();
            }
        }
    }
}

/// True when `source` is a live Win32 window currently minimized (`IsIconic`).
pub(super) fn is_window_minimized(source: &ScreenSource) -> bool {
    if source.kind != SourceKind::Window {
        return false;
    }
    let hwnd = HWND(source.id as *mut c_void);
    !hwnd.0.is_null()
        && unsafe { IsWindow(Some(hwnd)).as_bool() }
        && unsafe { IsIconic(hwnd).as_bool() }
}

/// Fit new source dimensions up to the requested quality ceiling (`Resolution`),
/// returning `None` if the fitted size cannot pass `EncodeQuery::validate()`.
pub(super) fn fit_dimensions(
    new_w: u32,
    new_h: u32,
    resolution: Resolution,
    fps: u32,
) -> Option<(u32, u32)> {
    if new_w < 2 || new_h < 2 {
        return None;
    }
    let (w, h) = resolution.capture_size(new_w, new_h);
    EncodeQuery::new(w, h, fps).validate().ok()?;
    Some((w, h))
}

/// Owned GPU capture + converter + MFT pipeline. Dropped in exact dependency
/// order (`wgc` -> `converter` -> `mft` -> `d3d`).
pub(super) struct GpuPipeline {
    pub(super) d3d: D3d11Context,
    pub(super) wgc: Option<WgcCapture>,
    pub(super) converter: Option<D3d11VideoConverter>,
    pub(super) transform: Option<IMFTransform>,
    pub(super) generator: Option<IMFMediaEventGenerator>,
    pub(super) codec_api: Option<ICodecAPI>,
    pub(super) info: MFT_OUTPUT_STREAM_INFO,
    pub(super) provides_samples: bool,
    pub(super) header: Vec<u8>,
    pub(super) initial_retry: Option<u32>,
    pub(super) evidence: AdapterEvidence,
}

impl GpuPipeline {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn open(
        source: &ScreenSource,
        adapter: &AdapterInfo,
        codec: Codec,
        subtype: GUID,
        query: EncodeQuery,
        bitrate_override: u32,
        shared: &Shared,
    ) -> Result<Self, String> {
        let d3d = D3d11Context::open(adapter.luid)?;
        let initial_bitrate = if bitrate_override > 0 {
            bitrate_override
        } else {
            shared_bitrate(shared)
        };
        let (transform, asynchronous, evidence) =
            unsafe { activate_d3d11(adapter, codec, subtype, query, initial_bitrate, &d3d) }?;

        let converter = match D3d11VideoConverter::new(
            &d3d.device,
            &d3d.context,
            query.width,
            query.height,
            query.fps,
        ) {
            Ok(conv) => conv,
            Err(message) => {
                unsafe {
                    let _ = transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
                }
                return Err(message);
            }
        };

        let wgc = match WgcCapture::start(source, &d3d.device) {
            Ok(cap) => cap,
            Err(message) => {
                drop(converter);
                unsafe {
                    let _ = transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
                }
                return Err(message);
            }
        };

        let info = match unsafe { transform.GetOutputStreamInfo(0) } {
            Ok(info) => info,
            Err(error) => {
                drop(wgc);
                drop(converter);
                unsafe {
                    let _ = transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
                }
                return Err(format!(
                    "Кодировщик не описал выходной поток: 0x{:08x}",
                    error.code().0 as u32
                ));
            }
        };
        let provides_samples = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
        let header = match unsafe { transform.GetOutputCurrentType(0) } {
            Ok(media_type) => unsafe { sequence_header(&media_type) },
            Err(_) => Vec::new(),
        };
        let generator: Option<IMFMediaEventGenerator> = if asynchronous {
            transform.cast().ok()
        } else {
            None
        };
        let codec_api: Option<ICodecAPI> = transform.cast().ok();
        configure_low_latency(codec_api.as_ref());
        let pending_bitrate = shared.bitrate.swap(0, std::sync::atomic::Ordering::AcqRel);
        let apply_target = if pending_bitrate > 0 {
            pending_bitrate
        } else {
            initial_bitrate
        };
        let initial_retry = (apply_target > 0
            && !apply_bitrate(codec_api.as_ref(), shared, apply_target))
        .then_some(apply_target);

        unsafe {
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        Ok(Self {
            d3d,
            wgc: Some(wgc),
            converter: Some(converter),
            transform: Some(transform),
            generator,
            codec_api,
            info,
            provides_samples,
            header,
            initial_retry,
            evidence,
        })
    }

    /// Recreate only the MFT + `D3d11VideoConverter` output pipeline for a new
    /// fitted resolution while keeping `D3d11Context` and `WgcCapture` running.
    pub(super) fn recreate_output(
        &mut self,
        adapter: &AdapterInfo,
        codec: Codec,
        subtype: GUID,
        query: EncodeQuery,
        bitrate: u32,
        shared: &Shared,
    ) -> Result<(), String> {
        self.codec_api.take();
        self.generator.take();
        if let Some(transform) = self.transform.take() {
            unsafe {
                stop_stream(&transform);
                let _ = transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
            }
        }
        self.converter.take();

        let (transform, asynchronous, evidence) =
            unsafe { activate_d3d11(adapter, codec, subtype, query, bitrate, &self.d3d) }?;
        let converter = match D3d11VideoConverter::new(
            &self.d3d.device,
            &self.d3d.context,
            query.width,
            query.height,
            query.fps,
        ) {
            Ok(conv) => conv,
            Err(message) => {
                unsafe {
                    let _ = transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
                }
                return Err(message);
            }
        };
        let info = match unsafe { transform.GetOutputStreamInfo(0) } {
            Ok(info) => info,
            Err(error) => {
                drop(converter);
                unsafe {
                    let _ = transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
                }
                return Err(format!(
                    "Кодировщик не описал выходной поток: 0x{:08x}",
                    error.code().0 as u32
                ));
            }
        };
        let provides_samples = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
        let header = match unsafe { transform.GetOutputCurrentType(0) } {
            Ok(media_type) => unsafe { sequence_header(&media_type) },
            Err(_) => Vec::new(),
        };
        let generator: Option<IMFMediaEventGenerator> = if asynchronous {
            transform.cast().ok()
        } else {
            None
        };
        let codec_api: Option<ICodecAPI> = transform.cast().ok();
        configure_low_latency(codec_api.as_ref());
        let initial_retry =
            (bitrate > 0 && !apply_bitrate(codec_api.as_ref(), shared, bitrate)).then_some(bitrate);

        unsafe {
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }

        self.converter = Some(converter);
        self.transform = Some(transform);
        self.generator = generator;
        self.codec_api = codec_api;
        self.info = info;
        self.provides_samples = provides_samples;
        self.header = header;
        self.initial_retry = initial_retry;
        self.evidence = evidence;
        let _ = pack_size;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn recreate_output_with_fallback(
        &mut self,
        adapter: &AdapterInfo,
        codec: Codec,
        subtype: GUID,
        desired: (u32, u32),
        current_size: (u32, u32),
        fps: u32,
        bitrate: u32,
        shared: &Shared,
    ) -> Result<(u32, u32), (String, bool)> {
        let new_query = EncodeQuery::new(desired.0, desired.1, fps);
        match self.recreate_output(adapter, codec, subtype, new_query, bitrate, shared) {
            Ok(()) => Ok(desired),
            Err(err) => {
                if is_device_lost_error(&err) {
                    return Err((err, true));
                }
                let restore_query = EncodeQuery::new(current_size.0, current_size.1, fps);
                match self.recreate_output(adapter, codec, subtype, restore_query, bitrate, shared)
                {
                    Ok(()) => Ok(current_size),
                    Err(restore_err) => {
                        if is_device_lost_error(&restore_err) {
                            Err((restore_err, true))
                        } else {
                            Err((err, false))
                        }
                    }
                }
            }
        }
    }

    pub(super) fn snapshot_resize_source(
        &self,
        src: &ID3D11Texture2D,
        content_size: (u32, u32),
    ) -> Option<(ID3D11Texture2D, (u32, u32))> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            src.GetDesc(&mut desc);
        }
        desc.Usage = D3D11_USAGE_DEFAULT;
        desc.BindFlags = D3D11_BIND_SHADER_RESOURCE.0 as u32;
        desc.CPUAccessFlags = 0;
        desc.MiscFlags = 0;
        let mut copy: Option<ID3D11Texture2D> = None;
        unsafe {
            self.d3d
                .device
                .CreateTexture2D(&desc, None, Some(&mut copy))
        }
        .ok()?;
        let copy = copy?;
        let dst_res: ID3D11Resource = copy.cast().ok()?;
        let src_res: ID3D11Resource = src.cast().ok()?;
        unsafe {
            self.d3d.context.CopyResource(&dst_res, &src_res);
        }
        Some((copy, content_size))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn convert_and_enqueue(
        &mut self,
        texture: &ID3D11Texture2D,
        content_size: (u32, u32),
        timestamp: i64,
        now: Instant,
        bgra_gen: u64,
        demand: &PreviewDemand,
        preview: &PreviewStore,
        preview_throttle: &mut PreviewThrottle,
        last_preview_gen: &mut u64,
        last_preview_width: &mut u32,
        pending: &mut VecDeque<(ID3D11Texture2D, i64)>,
        shared: &Shared,
    ) -> Result<bool, (String, bool)> {
        if !demand.is_enabled() {
            let _ = preview_throttle.poll(now, demand);
            *last_preview_gen = 0;
            *last_preview_width = 0;
        } else if let Some(preview_w) = preview_throttle.poll(now, demand)
            && let Some(converter) = self.converter.as_mut()
            && let Some(frame) = demand.published_preview(converter.capture_preview(
                texture,
                content_size,
                preview_w,
            ))
        {
            preview.publish(frame);
            *last_preview_gen = bgra_gen;
            *last_preview_width = preview_w;
        }

        if pending.len() >= INPUT_QUEUE {
            shared
                .counters
                .dropped_input
                .fetch_add(1, Ordering::Relaxed);
            return Ok(false);
        }
        let Some(converter) = self.converter.as_mut() else {
            return Ok(false);
        };
        match converter.convert_bgra_to_nv12(texture, content_size) {
            Ok(Some(nv12)) => {
                pending.push_back((nv12, timestamp));
                Ok(true)
            }
            Ok(None) => {
                shared
                    .counters
                    .dropped_input
                    .fetch_add(1, Ordering::Relaxed);
                Ok(false)
            }
            Err(err) => {
                let tdr = is_device_lost_error(&err);
                Err((err, tdr))
            }
        }
    }
}

impl Drop for GpuPipeline {
    fn drop(&mut self) {
        self.wgc.take();
        self.converter.take();
        self.codec_api.take();
        self.generator.take();
        if let Some(transform) = self.transform.take() {
            unsafe {
                stop_stream(&transform);
                let _ = transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_dimensions_scales_window_up_to_quality_ceiling_on_maximize() {
        // Window starts at 800x600 under 1080p preset -> stays 800x600.
        assert_eq!(
            fit_dimensions(800, 600, Resolution::P1080, 60),
            Some((800, 600))
        );
        // Maximized to 1920x1080 under 1080p -> expands to 1920x1080.
        assert_eq!(
            fit_dimensions(1920, 1080, Resolution::P1080, 60),
            Some((1920, 1080))
        );
        // Maximized to 2560x1440 under 1080p -> capped at 1920x1080.
        assert_eq!(
            fit_dimensions(2560, 1440, Resolution::P1080, 60),
            Some((1920, 1080))
        );
        // Maximized to 2560x1440 under 1440p -> expands to 2560x1440.
        assert_eq!(
            fit_dimensions(2560, 1440, Resolution::P1440, 60),
            Some((2560, 1440))
        );
        assert_eq!(fit_dimensions(1, 100, Resolution::P1080, 60), None);
    }
}
