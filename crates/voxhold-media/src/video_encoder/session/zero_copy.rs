//! Zero-copy Windows GPU hardware encoder session.
//!
//! Owns the WinRT MTA + Media Foundation startup, shared D3D11 device +
//! `IMFDXGIDeviceManager`, Windows Graphics Capture session (`WgcCapture`), GPU
//! `ID3D11VideoProcessor` BGRA->NV12 converter (`D3d11VideoConverter`), and D3D11-aware
//! Media Foundation hardware encoder transform on one dedicated worker thread.
//! Captured textures stay exclusively in GPU VRAM from capture through scaling,
//! color conversion, and hardware encoding; only throttled small previews read
//! pixels back when the on-air card explicitly asks for one.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::Ordering,
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use tokio::sync::Notify;
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE},
        Graphics::Direct3D11::ID3D11Texture2D,
        Media::MediaFoundation::{
            ICodecAPI, IMF2DBuffer, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform,
            METransformHaveOutput, METransformNeedInput, MF_E_NO_EVENTS_AVAILABLE,
            MF_E_NOTACCEPTING, MF_EVENT_FLAG_NO_WAIT, MF_EVENT_MFT_INPUT_STREAM_ID, MF_MT_SUBTYPE,
            MF_SA_D3D11_AWARE, MF_VERSION, MFCreateDXGISurfaceBuffer, MFCreateSample,
            MFSTARTUP_FULL, MFSampleExtension_CleanPoint, MFShutdown, MFStartup,
            MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
            MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
        },
        System::{
            Threading::{
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, SetWaitableTimer,
                TIMER_ALL_ACCESS, WaitForSingleObject,
            },
            WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
        },
    },
    core::{Error, GUID, Interface, PCWSTR, Result as WinResult},
};

use super::windows::{
    Emit, INPUT_QUEUE, OPEN_TIMEOUT, OUTPUT_QUEUE, Shared, apply_bitrate, configure_low_latency,
    emit, fail, force_keyframe, join_bounded, mft_adapter_evidence, shared_bitrate, stop_stream,
};
use super::{
    AdapterEvidence, EncodeSubmit, EncodedAccessUnit, EncoderCounters, GpuEncoder,
    GpuEncoderFailure,
};
use crate::screen_capture::{
    CaptureFailure, PreviewDemand, PreviewStore, PreviewThrottle, ScreenSource, wgc::WgcCapture,
};
use crate::video_encoder::{
    AdapterInfo, Codec, EncodeQuery, EncoderReason,
    d3d11::{D3d11Context, D3d11VideoConverter, is_device_lost_error},
    windows::{
        ReceiveOutcome, Stage, StageError, classify, codec_format, configure_types_for,
        enumerate_mfts, receive_output, sequence_header, unlock_async,
    },
};

const STATIC_KEEPALIVE: Duration = Duration::from_millis(200);
const CAPTURE_WATCHDOG_POLL: Duration = Duration::from_millis(1);

/// High-resolution waitable timer so 60–120 FPS capture loops do not sleep
/// for Windows' default 15.6 ms system clock tick.
struct HighResTimer {
    handle: Option<HANDLE>,
}

impl HighResTimer {
    fn new() -> Self {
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

    fn wait(&self, duration: Duration) {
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

struct WinRtMfPlatform {
    ro: bool,
    mf: bool,
}

impl WinRtMfPlatform {
    fn new() -> Self {
        let ro = unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_ok();
        let mf = if ro {
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.is_ok()
        } else {
            false
        };
        Self { ro, mf }
    }

    fn is_ready(&self) -> bool {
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

/// Self-capturing zero-copy GPU hardware encoder session.
pub(crate) struct ZeroCopyGpuEncoder {
    packets: Receiver<EncodedAccessUnit>,
    packet_notify: Arc<Notify>,
    shared: Arc<Shared>,
    capture_failure: Arc<Mutex<Option<CaptureFailure>>>,
    adapter: AdapterInfo,
    evidence: AdapterEvidence,
    size: (u32, u32),
    thread: Option<JoinHandle<()>>,
    released: bool,
}

impl ZeroCopyGpuEncoder {
    pub(crate) fn open(
        source: &ScreenSource,
        adapter: &AdapterInfo,
        codec: Codec,
        query: EncodeQuery,
        bitrate_bps: u32,
        preview: Arc<PreviewStore>,
        demand: Arc<PreviewDemand>,
    ) -> Result<Self, String> {
        let shared = Arc::new(Shared::new(bitrate_bps));
        let capture_failure = Arc::new(Mutex::new(None));
        let packet_notify = Arc::new(Notify::new());
        let (packet_tx, packets) = mpsc::sync_channel(OUTPUT_QUEUE);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let worker_source = source.clone();
        let worker_adapter = adapter.clone();
        let worker_shared = shared.clone();
        let worker_capture_failure = capture_failure.clone();
        let worker_notify = packet_notify.clone();

        let thread = thread::Builder::new()
            .name("voxhold-hw-zerocopy".into())
            .spawn(move || {
                worker(
                    worker_source,
                    worker_adapter,
                    codec,
                    query,
                    worker_shared,
                    worker_capture_failure,
                    preview,
                    demand,
                    packet_tx,
                    worker_notify,
                    ready_tx,
                );
            })
            .map_err(|error| format!("Не удалось запустить поток GPU-захвата: {error}"))?;

        match ready_rx.recv_timeout(OPEN_TIMEOUT) {
            Ok(Ok(evidence)) => Ok(Self {
                packets,
                packet_notify,
                shared,
                capture_failure,
                adapter: adapter.clone(),
                evidence,
                size: (query.width, query.height),
                thread: Some(thread),
                released: false,
            }),
            Ok(Err(message)) => {
                join_bounded(thread);
                Err(message)
            }
            Err(_) => {
                shared.stop.store(true, Ordering::Release);
                join_bounded(thread);
                Err("GPU-захват и кодировщик не открылись за 10 секунд.".into())
            }
        }
    }
}

impl GpuEncoder for ZeroCopyGpuEncoder {
    fn self_capturing(&self) -> bool {
        true
    }

    fn capture_failure(&self) -> Option<CaptureFailure> {
        self.capture_failure.lock().ok().and_then(|guard| *guard)
    }

    fn capture_size(&self) -> Option<(u32, u32)> {
        Some(self.size)
    }

    fn packet_notify(&self) -> Option<Arc<Notify>> {
        Some(self.packet_notify.clone())
    }

    fn submit(&mut self, _frame: super::Nv12Frame) -> EncodeSubmit {
        EncodeSubmit::Closed
    }

    fn next_packet(&mut self) -> Option<EncodedAccessUnit> {
        match self.packets.try_recv() {
            Ok(packet) => Some(packet),
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => None,
        }
    }

    fn request_keyframe(&mut self) {
        self.shared.force_key.store(true, Ordering::Release);
    }

    fn set_bitrate(&mut self, target_bps: u32) {
        if target_bps > 0 {
            self.shared.bitrate.store(target_bps, Ordering::Release);
        }
    }

    fn counters(&self) -> EncoderCounters {
        self.shared.counters()
    }

    fn adapter(&self) -> Option<AdapterInfo> {
        Some(self.adapter.clone())
    }

    fn adapter_evidence(&self) -> AdapterEvidence {
        self.evidence
    }

    fn failure(&self) -> Option<GpuEncoderFailure> {
        self.shared.failure.lock().unwrap().clone()
    }

    fn shutdown(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        self.shared.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            join_bounded(thread);
        }
    }
}

impl Drop for ZeroCopyGpuEncoder {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[allow(clippy::too_many_arguments)]
fn worker(
    source: ScreenSource,
    adapter: AdapterInfo,
    codec: Codec,
    query: EncodeQuery,
    shared: Arc<Shared>,
    capture_failure: Arc<Mutex<Option<CaptureFailure>>>,
    preview: Arc<PreviewStore>,
    demand: Arc<PreviewDemand>,
    packets: SyncSender<EncodedAccessUnit>,
    packet_notify: Arc<Notify>,
    ready: SyncSender<Result<AdapterEvidence, String>>,
) {
    let platform = WinRtMfPlatform::new();
    if !platform.is_ready() {
        let _ = ready.send(Err(
            "WinRT и Media Foundation не инициализировались на потоке GPU-кодировщика.".into(),
        ));
        return;
    }

    let d3d = match D3d11Context::open(adapter.luid) {
        Ok(ctx) => ctx,
        Err(message) => {
            let _ = ready.send(Err(message));
            return;
        }
    };

    let subtype = codec_format(codec);
    let (transform, asynchronous, evidence) = match unsafe {
        activate_d3d11(
            &adapter,
            codec,
            subtype,
            query,
            shared_bitrate(&shared),
            &d3d,
        )
    } {
        Ok(tuple) => tuple,
        Err(message) => {
            let _ = ready.send(Err(message));
            return;
        }
    };

    let mut converter = match D3d11VideoConverter::new(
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
            let _ = ready.send(Err(message));
            return;
        }
    };

    let mut wgc = match WgcCapture::start(&source, &d3d.device) {
        Ok(cap) => cap,
        Err(message) => {
            drop(converter);
            unsafe {
                let _ = transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
            }
            let _ = ready.send(Err(message));
            return;
        }
    };

    let mut info = match unsafe { transform.GetOutputStreamInfo(0) } {
        Ok(info) => info,
        Err(error) => {
            drop(wgc);
            drop(converter);
            unsafe {
                let _ = transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
            }
            let _ = ready.send(Err(format!(
                "Кодировщик не описал выходной поток: 0x{:08x}",
                error.code().0 as u32
            )));
            return;
        }
    };
    let mut provides_samples = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
    let mut header = match unsafe { transform.GetOutputCurrentType(0) } {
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
    let initial = shared.bitrate.swap(0, Ordering::AcqRel);
    let mut initial_retry =
        (initial > 0 && !apply_bitrate(codec_api.as_ref(), &shared, initial)).then_some(initial);

    unsafe {
        let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
    }

    if ready.send(Ok(evidence)).is_err() {
        drop(wgc);
        drop(converter);
        drop(codec_api);
        drop(generator);
        unsafe {
            stop_stream(&transform);
            let _ = transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
        }
        drop(transform);
        drop(d3d);
        return;
    }

    let timer = HighResTimer::new();
    let frame_interval = Duration::from_secs_f64(
        1.0 / f64::from(query.fps.clamp(1, crate::publisher::MAX_SCREEN_FPS)),
    );
    wgc.set_min_update_interval(frame_interval);
    let mut next_capture_at = Instant::now();
    let mut last_submit_at = Instant::now();
    let mut preview_throttle = PreviewThrottle::default();
    let mut bgra_gen = 0u64;
    let mut last_preview_gen = 0u64;
    let mut last_preview_width = 0u32;
    let mut pending: VecDeque<(ID3D11Texture2D, i64)> = VecDeque::new();
    let mut key_pending = true;
    let mut key_submitted = false;
    let mut kicked = false;
    let mut need_input: u32 = if generator.is_none() { 1 } else { 0 };
    let mut have_output: u32 = 0;
    let mut input_stream = 0u32;
    let mut last_timestamp = 0i64;
    let duration = (10_000_000i64 / i64::from(query.fps.max(1))).max(1);

    loop {
        if shared.stop.load(Ordering::Acquire) {
            break;
        }
        if wgc.is_closed() {
            record_capture_failure(&capture_failure, CaptureFailure::Permanent);
            break;
        }
        if shared.force_key.swap(false, Ordering::AcqRel) {
            shared
                .counters
                .keyframe_requests
                .fetch_add(1, Ordering::Relaxed);
            key_pending = true;
            key_submitted = false;
        }
        let requested = shared.bitrate.swap(0, Ordering::AcqRel);
        if requested > 0 {
            let applied = apply_bitrate(codec_api.as_ref(), &shared, requested);
            let starting = shared.counters.submitted.load(Ordering::Relaxed) == 0;
            initial_retry = (!applied && starting).then_some(requested);
        }

        let mut worked = false;
        let now = Instant::now();
        if now >= next_capture_at {
            next_capture_at = (next_capture_at + frame_interval).max(now);
            match wgc.try_next_frame() {
                Err(err) => {
                    record_capture_failure(&capture_failure, err);
                    if matches!(err, CaptureFailure::Permanent | CaptureFailure::Ended) {
                        break;
                    }
                }
                Ok(Some(wgc_frame)) => {
                    worked = true;
                    bgra_gen = bgra_gen.wrapping_add(1);
                    let cached = converter.update_last_bgra(&wgc_frame.texture);
                    drop(wgc_frame);
                    if let Err(err) = cached {
                        let lost = is_device_lost_error(&err);
                        shared.fail(err, lost);
                        break;
                    }
                    if let Some(tex) = converter.last_bgra_texture() {
                        let tex_owned = tex.clone();
                        if !demand.is_enabled() {
                            let _ = preview_throttle.poll(now, &demand);
                            last_preview_gen = 0;
                            last_preview_width = 0;
                        } else if let Some(preview_w) = preview_throttle.poll(now, &demand)
                            && let Some(frame) = demand
                                .published_preview(converter.capture_preview(&tex_owned, preview_w))
                        {
                            preview.publish(frame);
                            last_preview_gen = bgra_gen;
                            last_preview_width = preview_w;
                        }
                        if pending.len() >= INPUT_QUEUE {
                            shared
                                .counters
                                .dropped_input
                                .fetch_add(1, Ordering::Relaxed);
                        } else {
                            match converter.convert_bgra_to_nv12(&tex_owned) {
                                Ok(Some(nv12)) => {
                                    pending.push_back((nv12, wall_micros()));
                                }
                                Ok(None) => {
                                    shared
                                        .counters
                                        .dropped_input
                                        .fetch_add(1, Ordering::Relaxed);
                                }
                                Err(err) => {
                                    let lost = is_device_lost_error(&err);
                                    shared.fail(err, lost);
                                    break;
                                }
                            }
                        }
                    }
                }
                Ok(None) => {
                    if let Some(tex) = converter.last_bgra_texture() {
                        let tex_owned = tex.clone();
                        if !demand.is_enabled() {
                            let _ = preview_throttle.poll(now, &demand);
                            last_preview_gen = 0;
                            last_preview_width = 0;
                        } else if bgra_gen != 0
                            && (bgra_gen != last_preview_gen
                                || demand
                                    .width()
                                    .clamp(2, crate::screen_capture::MAX_PREVIEW_WIDTH)
                                    != last_preview_width)
                            && let Some(preview_w) = preview_throttle.poll(now, &demand)
                            && let Some(frame) = demand
                                .published_preview(converter.capture_preview(&tex_owned, preview_w))
                        {
                            preview.publish(frame);
                            last_preview_gen = bgra_gen;
                            last_preview_width = preview_w;
                        }
                        let timed_keepalive = last_submit_at.elapsed() >= STATIC_KEEPALIVE;
                        if timed_keepalive && key_pending {
                            key_submitted = false;
                        }
                        let want_keepalive = (key_pending && !key_submitted) || timed_keepalive;
                        if want_keepalive && pending.is_empty() {
                            match converter.convert_bgra_to_nv12(&tex_owned) {
                                Ok(Some(nv12)) => {
                                    pending.push_back((nv12, wall_micros()));
                                    worked = true;
                                }
                                Ok(None) => {}
                                Err(err) => {
                                    let lost = is_device_lost_error(&err);
                                    shared.fail(err, lost);
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }

        if let Some(generator) = generator.as_ref() {
            loop {
                match unsafe { generator.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                    Ok(event) => {
                        if let Ok(status) = unsafe { event.GetStatus() }
                            && status.0 < 0
                        {
                            fail(
                                &shared,
                                classify(Error::from_hresult(status), Stage::Output, &adapter),
                            );
                            break;
                        }
                        if let Ok(kind) = unsafe { event.GetType() } {
                            if kind == METransformNeedInput.0 as u32 {
                                input_stream =
                                    unsafe { event.GetUINT32(&MF_EVENT_MFT_INPUT_STREAM_ID) }
                                        .unwrap_or(0);
                                need_input = need_input.saturating_add(1);
                            } else if kind == METransformHaveOutput.0 as u32 {
                                have_output = have_output.saturating_add(1);
                            }
                        }
                    }
                    Err(error) if error.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                    Err(error) => {
                        fail(&shared, classify(error, Stage::Output, &adapter));
                        break;
                    }
                }
            }
        }
        if shared.failure.lock().unwrap().is_some() {
            break;
        }

        if (generator.is_none() || need_input > 0)
            && let Some((nv12_tex, capture_ts)) = pending.front()
        {
            let timestamp = (*capture_ts).max(last_timestamp + 1);
            if key_pending {
                force_keyframe(codec_api.as_ref());
            }
            let sample =
                match unsafe { dxgi_input_sample(nv12_tex, timestamp * 10, duration, key_pending) }
                {
                    Ok(sample) => sample,
                    Err(error) => {
                        fail(&shared, classify(error, Stage::Input, &adapter));
                        break;
                    }
                };
            let mut consumed = false;
            match unsafe { transform.ProcessInput(input_stream, &sample, 0) } {
                Ok(()) => {
                    last_timestamp = timestamp;
                    last_submit_at = Instant::now();
                    if key_pending {
                        key_submitted = true;
                    }
                    shared.counters.submitted.fetch_add(1, Ordering::Relaxed);
                    if generator.is_some() {
                        need_input = need_input.saturating_sub(1);
                    } else {
                        kicked = true;
                    }
                    worked = true;
                    consumed = true;
                }
                Err(error) if error.code() == MF_E_NOTACCEPTING => {
                    if generator.is_some() {
                        need_input = 0;
                    }
                }
                Err(error) => {
                    fail(&shared, classify(error, Stage::Input, &adapter));
                    break;
                }
            }
            if consumed {
                pending.pop_front();
            }
        }

        if generator.is_none() && kicked {
            have_output = have_output.max(1);
        }
        if let Some(target) = initial_retry
            && shared.counters.submitted.load(Ordering::Relaxed) > 0
        {
            initial_retry = None;
            let _ = apply_bitrate(codec_api.as_ref(), &shared, target);
        }

        let mut outputs_drained = 0u32;
        while have_output > 0 && outputs_drained < 8 {
            outputs_drained += 1;
            match unsafe { receive_output(&transform, info.cbSize, provides_samples, &adapter) } {
                Ok(ReceiveOutcome::Sample(sample)) => {
                    have_output = have_output.saturating_sub(1);
                    worked = true;
                    match emit(
                        codec,
                        &header,
                        query.width,
                        query.height,
                        &sample,
                        &packets,
                        &shared,
                    ) {
                        Emit::Stop => {
                            shared.stop.store(true, Ordering::Release);
                            break;
                        }
                        Emit::Encoded { keyframe } => {
                            packet_notify.notify_one();
                            if keyframe {
                                key_pending = false;
                                key_submitted = false;
                            }
                        }
                        Emit::Empty => {}
                    }
                }
                Ok(ReceiveOutcome::StreamChanged) => {
                    worked = true;
                    if let Ok(updated) = unsafe { transform.GetOutputStreamInfo(0) } {
                        info = updated;
                        provides_samples =
                            info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
                    }
                    if let Ok(media_type) = unsafe { transform.GetOutputCurrentType(0) } {
                        header = unsafe { sequence_header(&media_type) };
                    }
                }
                Ok(ReceiveOutcome::Empty) => {
                    have_output = 0;
                    break;
                }
                Err(StageError::Reason(EncoderReason::ProbeFailed(detail)))
                    if detail.contains("0x8000ffff") =>
                {
                    have_output = 0;
                    break;
                }
                Err(StageError::Reason(reason)) => {
                    fail(&shared, reason);
                    have_output = 0;
                    break;
                }
                Err(StageError::Cancelled) => {
                    have_output = 0;
                    break;
                }
            }
        }
        if shared.stop.load(Ordering::Acquire) || shared.failure.lock().unwrap().is_some() {
            break;
        }

        if !worked {
            let mft_busy = !pending.is_empty()
                || converter.has_in_flight_slots()
                || (shared.counters.submitted.load(Ordering::Relaxed)
                    > shared.counters.encoded.load(Ordering::Relaxed)
                    && last_submit_at.elapsed() < Duration::from_millis(25));
            if mft_busy {
                timer.wait(CAPTURE_WATCHDOG_POLL);
            } else {
                let wait = next_capture_at
                    .saturating_duration_since(Instant::now())
                    .clamp(CAPTURE_WATCHDOG_POLL, Duration::from_millis(8));
                timer.wait(wait);
            }
        }
    }

    drop(pending);
    drop(wgc);
    drop(converter);
    drop(codec_api);
    drop(generator);
    unsafe {
        stop_stream(&transform);
        let _ = transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
    }
    drop(transform);
    drop(d3d);
}

fn record_capture_failure(slot: &Arc<Mutex<Option<CaptureFailure>>>, failure: CaptureFailure) {
    if let Ok(mut guard) = slot.lock() {
        let replace = matches!(
            (&*guard, failure),
            (None, _)
                | (
                    Some(CaptureFailure::Temporary),
                    CaptureFailure::Permanent | CaptureFailure::Ended
                )
        );
        if replace {
            *guard = Some(failure);
        }
    }
}

fn wall_micros() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_micros() as i64)
        .unwrap_or(0)
}

unsafe fn activate_d3d11(
    adapter: &AdapterInfo,
    codec: Codec,
    subtype: GUID,
    query: EncodeQuery,
    bitrate: u32,
    d3d: &D3d11Context,
) -> Result<(IMFTransform, bool, AdapterEvidence), String> {
    let activates = unsafe { enumerate_mfts(adapter, subtype) }.map_err(|error| {
        format!(
            "Не удалось перечислить аппаратные кодировщики {}: 0x{:08x}",
            codec.label(),
            error.code().0 as u32
        )
    })?;
    if activates.is_empty() {
        return Err(EncoderReason::EncoderNotProvided(format!(
            "{} на адаптере {}",
            codec.label(),
            adapter.name
        ))
        .to_string());
    }
    let mut last = None;
    for activate in &activates {
        let result = (|| -> Result<(IMFTransform, bool, AdapterEvidence), EncoderReason> {
            let transform: IMFTransform = unsafe { activate.ActivateObject() }
                .map_err(|error| classify(error, Stage::Activate, adapter))?;
            let asynchronous = unsafe { unlock_async(&transform, activate) }
                .map_err(|error| classify(error, Stage::Activate, adapter))?;

            let d3d_aware = unsafe { transform.GetAttributes() }
                .ok()
                .and_then(|attrs| unsafe { attrs.GetUINT32(&MF_SA_D3D11_AWARE).ok() })
                .unwrap_or(0)
                != 0;
            if !d3d_aware {
                return Err(EncoderReason::ProbeFailed(
                    "кодировщик не поддерживает MF_SA_D3D11_AWARE".into(),
                ));
            }
            unsafe {
                transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, d3d.manager.as_raw() as usize)
            }
            .map_err(|error| classify(error, Stage::Activate, adapter))?;

            unsafe { configure_types_for(&transform, codec, subtype, query, bitrate, adapter) }
                .map_err(|error| match error {
                    StageError::Reason(reason) => reason,
                    StageError::Cancelled => {
                        EncoderReason::ProbeFailed("активация отменена".into())
                    }
                })?;
            let current: IMFMediaType = unsafe { transform.GetOutputCurrentType(0) }
                .map_err(|error| classify(error, Stage::Profile, adapter))?;
            let chosen = unsafe { current.GetGUID(&MF_MT_SUBTYPE) }
                .map_err(|error| classify(error, Stage::Profile, adapter))?;
            if chosen != subtype {
                return Err(EncoderReason::ProbeFailed(
                    "кодировщик сменил выходной формат".into(),
                ));
            }
            let evidence = unsafe { mft_adapter_evidence(&transform, activate, adapter) }?;
            Ok((transform, asynchronous, evidence))
        })();
        match result {
            Ok(pair) => return Ok(pair),
            Err(reason) => last = Some(reason),
        }
    }
    Err(last
        .map(|reason| reason.to_string())
        .unwrap_or_else(|| "Ни один D3D11-совместимый аппаратный кодировщик не открылся.".into()))
}

unsafe fn dxgi_input_sample(
    texture: &ID3D11Texture2D,
    sample_time: i64,
    duration: i64,
    key: bool,
) -> WinResult<IMFSample> {
    let buffer = unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false) }?;
    if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>()
        && let Ok(len) = unsafe { buf2d.GetContiguousLength() }
    {
        unsafe { buffer.SetCurrentLength(len) }?;
    }
    let sample = unsafe { MFCreateSample() }?;
    unsafe {
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(sample_time)?;
        sample.SetSampleDuration(duration)?;
        if key {
            let _ = sample.SetUINT32(&MFSampleExtension_CleanPoint, 1);
        }
    }
    Ok(sample)
}
