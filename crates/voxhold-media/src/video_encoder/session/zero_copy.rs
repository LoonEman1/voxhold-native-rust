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
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use tokio::sync::Notify;
use windows::{
    Win32::{
        Graphics::Direct3D11::ID3D11Texture2D,
        Media::MediaFoundation::{
            IMF2DBuffer, IMFMediaType, IMFSample, IMFTransform, METransformHaveOutput,
            METransformNeedInput, MF_E_NO_EVENTS_AVAILABLE, MF_E_NOTACCEPTING,
            MF_EVENT_FLAG_NO_WAIT, MF_EVENT_MFT_INPUT_STREAM_ID, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE,
            MFCreateDXGISurfaceBuffer, MFCreateSample, MFSampleExtension_CleanPoint,
            MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
        },
    },
    core::{Error, GUID, Interface, Result as WinResult},
};

mod pipeline;
use pipeline::{
    GpuPipeline, HighResTimer, RESIZE_DEBOUNCE, TDR_RECOVERY_WAIT, WinRtMfPlatform, fit_dimensions,
    is_window_minimized,
};

use super::windows::{
    Emit, OPEN_TIMEOUT, OUTPUT_QUEUE, Shared, apply_bitrate, emit, fail, force_keyframe,
    join_bounded, mft_adapter_evidence, shared_bitrate,
};
use super::{
    AdapterEvidence, EncodeSubmit, EncodedAccessUnit, EncoderCounters, GpuEncoder,
    GpuEncoderFailure,
};
use crate::publisher::Resolution;
use crate::screen_capture::{
    CaptureFailure, PreviewDemand, PreviewStore, PreviewThrottle, ScreenSource, SourceKind,
};
use crate::video_encoder::{
    AdapterInfo, Codec, EncodeQuery, EncoderReason,
    d3d11::{D3d11Context, is_device_lost_error},
    windows::{
        ReceiveOutcome, Stage, StageError, classify, codec_format, configure_types_for,
        enumerate_mfts, receive_output, sequence_header, unlock_async,
    },
};

const STATIC_KEEPALIVE: Duration = Duration::from_millis(200);
const CAPTURE_WATCHDOG_POLL: Duration = Duration::from_millis(1);

pub(super) fn pack_size(width: u32, height: u32) -> u64 {
    (u64::from(width) << 32) | u64::from(height)
}

fn unpack_size(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, packed as u32)
}

/// Self-capturing zero-copy GPU hardware encoder session.
pub(crate) struct ZeroCopyGpuEncoder {
    packets: Receiver<EncodedAccessUnit>,
    packet_notify: Arc<Notify>,
    shared: Arc<Shared>,
    capture_failure: Arc<Mutex<Option<CaptureFailure>>>,
    adapter: AdapterInfo,
    evidence: AdapterEvidence,
    out_size: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
    released: bool,
}

impl ZeroCopyGpuEncoder {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open(
        source: &ScreenSource,
        adapter: &AdapterInfo,
        codec: Codec,
        query: EncodeQuery,
        resolution: Resolution,
        bitrate_bps: u32,
        preview: Arc<PreviewStore>,
        demand: Arc<PreviewDemand>,
    ) -> Result<Self, String> {
        let shared = Arc::new(Shared::new(bitrate_bps));
        let capture_failure = Arc::new(Mutex::new(None));
        let packet_notify = Arc::new(Notify::new());
        let out_size = Arc::new(AtomicU64::new(pack_size(query.width, query.height)));
        let (packet_tx, packets) = mpsc::sync_channel(OUTPUT_QUEUE);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let worker_source = source.clone();
        let worker_adapter = adapter.clone();
        let worker_shared = shared.clone();
        let worker_capture_failure = capture_failure.clone();
        let worker_notify = packet_notify.clone();
        let worker_size = out_size.clone();

        let thread = thread::Builder::new()
            .name("voxhold-hw-zerocopy".into())
            .spawn(move || {
                worker(
                    worker_source,
                    worker_adapter,
                    codec,
                    query,
                    resolution,
                    worker_shared,
                    worker_capture_failure,
                    preview,
                    demand,
                    packet_tx,
                    worker_notify,
                    worker_size,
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
                out_size,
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
        Some(unpack_size(self.out_size.load(Ordering::Acquire)))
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

    fn recycle_packet(&mut self, packet: EncodedAccessUnit) {
        self.shared.release_packet_buf(packet.payload);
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

enum LoopAction {
    Continue,
    Break,
    RecoverTdr(String),
}

#[allow(clippy::too_many_arguments)]
fn worker(
    source: ScreenSource,
    adapter: AdapterInfo,
    codec: Codec,
    query: EncodeQuery,
    resolution: Resolution,
    shared: Arc<Shared>,
    capture_failure: Arc<Mutex<Option<CaptureFailure>>>,
    preview: Arc<PreviewStore>,
    demand: Arc<PreviewDemand>,
    packets: SyncSender<EncodedAccessUnit>,
    packet_notify: Arc<Notify>,
    out_size: Arc<AtomicU64>,
    ready: SyncSender<Result<AdapterEvidence, String>>,
) {
    let platform = WinRtMfPlatform::new();
    if !platform.is_ready() {
        let _ = ready.send(Err(
            "WinRT и Media Foundation не инициализировались на потоке GPU-кодировщика.".into(),
        ));
        return;
    }

    let subtype = codec_format(codec);
    let mut current_bitrate = shared_bitrate(&shared);
    let mut pipeline = Some(
        match GpuPipeline::open(
            &source,
            &adapter,
            codec,
            subtype,
            query,
            current_bitrate,
            &shared,
        ) {
            Ok(p) => p,
            Err(message) => {
                let _ = ready.send(Err(message));
                return;
            }
        },
    );

    if ready.send(Ok(pipeline.as_ref().unwrap().evidence)).is_err() {
        pipeline.take();
        return;
    }

    let timer = HighResTimer::new();
    let frame_interval = Duration::from_secs_f64(
        1.0 / f64::from(query.fps.clamp(1, crate::publisher::MAX_SCREEN_FPS)),
    );
    if let Some(wgc) = pipeline.as_ref().and_then(|p| p.wgc.as_ref()) {
        wgc.set_min_update_interval(frame_interval);
    }
    let mut current_size = (query.width, query.height);
    let mut pending_resize: Option<((u32, u32), Instant)> = None;
    let mut last_resize_src: Option<(ID3D11Texture2D, (u32, u32))> = None;
    let mut tdr_recovered = false;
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
    let mut need_input: u32 = if pipeline.as_ref().is_none_or(|p| p.generator.is_none()) {
        1
    } else {
        0
    };
    let mut have_output: u32 = 0;
    let mut input_stream = 0u32;
    let mut last_timestamp = 0i64;
    let duration = (10_000_000i64 / i64::from(query.fps.max(1))).max(1);

    loop {
        if shared.stop.load(Ordering::Acquire) {
            break;
        }
        let Some(active) = pipeline.as_mut() else {
            break;
        };
        if active.wgc.as_ref().is_some_and(|w| w.is_closed()) {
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
            current_bitrate = requested;
            let applied = apply_bitrate(active.codec_api.as_ref(), &shared, requested);
            let starting = shared.counters.submitted.load(Ordering::Relaxed) == 0;
            active.initial_retry = (!applied && starting).then_some(requested);
        }

        let mut worked = false;
        let mut loop_action = LoopAction::Continue;
        let now = Instant::now();
        if now >= next_capture_at {
            next_capture_at = (next_capture_at + frame_interval).max(now);
            let wgc_res = active
                .wgc
                .as_mut()
                .map(|w| w.try_next_frame())
                .unwrap_or(Err(CaptureFailure::Permanent));
            match wgc_res {
                Err(err) => {
                    record_capture_failure(&capture_failure, err);
                    if matches!(err, CaptureFailure::Permanent | CaptureFailure::Ended) {
                        break;
                    }
                }
                Ok(Some(wgc_frame)) => {
                    worked = true;
                    bgra_gen = bgra_gen.wrapping_add(1);
                    let content_size = wgc_frame.content_size;
                    let mut maybe_frame = Some(wgc_frame);

                    // Dynamic window maximize resolution: debounce 500 ms before
                    // recreating the MFT output pipeline up to the requested quality ceiling.
                    if source.kind == SourceKind::Window {
                        if let Some(desired) =
                            fit_dimensions(content_size.0, content_size.1, resolution, query.fps)
                            && desired != current_size
                        {
                            let ready_to_resize = match pending_resize {
                                Some((target, since)) if target == desired => {
                                    now.saturating_duration_since(since) >= RESIZE_DEBOUNCE
                                }
                                _ => {
                                    pending_resize = Some((desired, now));
                                    false
                                }
                            };
                            if ready_to_resize {
                                pending_resize = None;
                                last_resize_src = None;
                                pending.clear();
                                match active.recreate_output_with_fallback(
                                    &adapter,
                                    codec,
                                    subtype,
                                    desired,
                                    current_size,
                                    query.fps,
                                    current_bitrate,
                                    &shared,
                                ) {
                                    Ok(next_size) => {
                                        current_size = next_size;
                                        out_size.store(
                                            pack_size(current_size.0, current_size.1),
                                            Ordering::Release,
                                        );
                                        key_pending = true;
                                        key_submitted = false;
                                        kicked = false;
                                        need_input = if active.generator.is_none() { 1 } else { 0 };
                                        have_output = 0;
                                        last_preview_gen = 0;
                                    }
                                    Err((err, true)) => {
                                        loop_action = LoopAction::RecoverTdr(err);
                                    }
                                    Err((err, false)) => {
                                        shared.fail(err, false);
                                        loop_action = LoopAction::Break;
                                    }
                                }
                            } else if let Some(wgc_ref) = maybe_frame.as_ref() {
                                last_resize_src =
                                    active.snapshot_resize_source(&wgc_ref.texture, content_size);
                            }
                        } else {
                            pending_resize = None;
                            last_resize_src = None;
                        }
                    }

                    if matches!(loop_action, LoopAction::Continue)
                        && let Some(wgc_frame) = maybe_frame.take()
                    {
                        if let Err((err, tdr)) = active.convert_and_enqueue(
                            &wgc_frame.texture,
                            content_size,
                            wall_micros(),
                            now,
                            bgra_gen,
                            &demand,
                            &preview,
                            &mut preview_throttle,
                            &mut last_preview_gen,
                            &mut last_preview_width,
                            &mut pending,
                            &shared,
                        ) {
                            if tdr {
                                loop_action = LoopAction::RecoverTdr(err);
                            } else {
                                shared.fail(err, false);
                                loop_action = LoopAction::Break;
                            }
                        }
                        drop(wgc_frame);
                    }
                }
                Ok(None) => {
                    if source.kind == SourceKind::Window
                        && let Some((desired, since)) = pending_resize
                        && desired != current_size
                        && now.saturating_duration_since(since) >= RESIZE_DEBOUNCE
                    {
                        pending_resize = None;
                        let saved_src = last_resize_src.take();
                        pending.clear();
                        match active.recreate_output_with_fallback(
                            &adapter,
                            codec,
                            subtype,
                            desired,
                            current_size,
                            query.fps,
                            current_bitrate,
                            &shared,
                        ) {
                            Ok(next_size) => {
                                current_size = next_size;
                                out_size.store(
                                    pack_size(current_size.0, current_size.1),
                                    Ordering::Release,
                                );
                                key_pending = true;
                                key_submitted = false;
                                kicked = false;
                                need_input = if active.generator.is_none() { 1 } else { 0 };
                                have_output = 0;
                                last_preview_gen = 0;
                                if next_size == desired
                                    && let Some((tex, saved_content)) = saved_src
                                {
                                    bgra_gen = bgra_gen.wrapping_add(1);
                                    match active.convert_and_enqueue(
                                        &tex,
                                        saved_content,
                                        wall_micros(),
                                        now,
                                        bgra_gen,
                                        &demand,
                                        &preview,
                                        &mut preview_throttle,
                                        &mut last_preview_gen,
                                        &mut last_preview_width,
                                        &mut pending,
                                        &shared,
                                    ) {
                                        Ok(enqueued) => worked |= enqueued,
                                        Err((err, true)) => {
                                            loop_action = LoopAction::RecoverTdr(err);
                                        }
                                        Err((err, false)) => {
                                            shared.fail(err, false);
                                            loop_action = LoopAction::Break;
                                        }
                                    }
                                }
                            }
                            Err((err, true)) => {
                                loop_action = LoopAction::RecoverTdr(err);
                            }
                            Err((err, false)) => {
                                shared.fail(err, false);
                                loop_action = LoopAction::Break;
                            }
                        }
                    }
                    if !matches!(loop_action, LoopAction::Continue) {
                    } else if !demand.is_enabled() {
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
                        && let Some(converter) = active.converter.as_mut()
                        && let Some(frame) = demand
                            .published_preview(converter.capture_preview_from_last_nv12(preview_w))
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
                    if want_keepalive
                        && pending.is_empty()
                        && let Some(converter) = active.converter.as_mut()
                    {
                        let res = if converter.has_last_frame() {
                            converter.keepalive_nv12()
                        } else if is_window_minimized(&source) {
                            converter.dark_keepalive_nv12()
                        } else {
                            Ok(None)
                        };
                        match res {
                            Ok(Some(nv12)) => {
                                pending.push_back((nv12, wall_micros()));
                                worked = true;
                            }
                            Ok(None) => {}
                            Err(err) => {
                                if is_device_lost_error(&err) {
                                    loop_action = LoopAction::RecoverTdr(err);
                                } else {
                                    shared.fail(err, false);
                                    loop_action = LoopAction::Break;
                                }
                            }
                        }
                    }
                }
            }
        }

        if matches!(loop_action, LoopAction::Continue)
            && let Some(generator) = active.generator.as_ref()
        {
            loop {
                match unsafe { generator.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                    Ok(event) => {
                        if let Ok(status) = unsafe { event.GetStatus() }
                            && status.0 < 0
                        {
                            let reason =
                                classify(Error::from_hresult(status), Stage::Output, &adapter);
                            if matches!(reason, EncoderReason::DeviceDisabled(_)) {
                                loop_action = LoopAction::RecoverTdr(format!("{reason}"));
                            } else {
                                fail(&shared, reason);
                                loop_action = LoopAction::Break;
                            }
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
                        let reason = classify(error, Stage::Output, &adapter);
                        if matches!(reason, EncoderReason::DeviceDisabled(_)) {
                            loop_action = LoopAction::RecoverTdr(format!("{reason}"));
                        } else {
                            fail(&shared, reason);
                            loop_action = LoopAction::Break;
                        }
                        break;
                    }
                }
            }
        }

        if matches!(loop_action, LoopAction::Continue)
            && (active.generator.is_none() || need_input > 0)
            && let Some((nv12_tex, capture_ts)) = pending.front()
            && let Some(transform) = active.transform.as_ref()
        {
            let timestamp = (*capture_ts).max(last_timestamp + 1);
            if key_pending {
                force_keyframe(active.codec_api.as_ref());
            }
            match unsafe { dxgi_input_sample(nv12_tex, timestamp * 10, duration, key_pending) } {
                Ok(sample) => {
                    let mut consumed = false;
                    match unsafe { transform.ProcessInput(input_stream, &sample, 0) } {
                        Ok(()) => {
                            last_timestamp = timestamp;
                            last_submit_at = Instant::now();
                            if key_pending {
                                key_submitted = true;
                            }
                            shared.counters.submitted.fetch_add(1, Ordering::Relaxed);
                            if active.generator.is_some() {
                                need_input = need_input.saturating_sub(1);
                            } else {
                                kicked = true;
                            }
                            worked = true;
                            consumed = true;
                        }
                        Err(error) if error.code() == MF_E_NOTACCEPTING => {
                            if active.generator.is_some() {
                                need_input = 0;
                            }
                        }
                        Err(error) => {
                            let reason = classify(error, Stage::Input, &adapter);
                            if matches!(reason, EncoderReason::DeviceDisabled(_)) {
                                loop_action = LoopAction::RecoverTdr(format!("{reason}"));
                            } else {
                                fail(&shared, reason);
                                loop_action = LoopAction::Break;
                            }
                        }
                    }
                    if consumed {
                        pending.pop_front();
                    }
                }
                Err(error) => {
                    let reason = classify(error, Stage::Input, &adapter);
                    if matches!(reason, EncoderReason::DeviceDisabled(_)) {
                        loop_action = LoopAction::RecoverTdr(format!("{reason}"));
                    } else {
                        fail(&shared, reason);
                        loop_action = LoopAction::Break;
                    }
                }
            }
        }

        if matches!(loop_action, LoopAction::Continue) {
            if active.generator.is_none() && kicked {
                have_output = have_output.max(1);
            }
            if let Some(target) = active.initial_retry
                && shared.counters.submitted.load(Ordering::Relaxed) > 0
            {
                active.initial_retry = None;
                let _ = apply_bitrate(active.codec_api.as_ref(), &shared, target);
            }

            let mut outputs_drained = 0u32;
            while have_output > 0 && outputs_drained < 8 {
                outputs_drained += 1;
                let Some(transform) = active.transform.as_ref() else {
                    break;
                };
                match unsafe {
                    receive_output(
                        transform,
                        active.info.cbSize,
                        active.provides_samples,
                        &adapter,
                    )
                } {
                    Ok(ReceiveOutcome::Sample(sample)) => {
                        have_output = have_output.saturating_sub(1);
                        worked = true;
                        match emit(
                            codec,
                            &active.header,
                            current_size.0,
                            current_size.1,
                            &sample,
                            &packets,
                            &shared,
                        ) {
                            Emit::Stop => {
                                shared.stop.store(true, Ordering::Release);
                                loop_action = LoopAction::Break;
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
                            active.info = updated;
                            active.provides_samples =
                                updated.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
                        }
                        if let Ok(media_type) = unsafe { transform.GetOutputCurrentType(0) } {
                            active.header = unsafe { sequence_header(&media_type) };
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
                        have_output = 0;
                        if matches!(reason, EncoderReason::DeviceDisabled(_)) {
                            loop_action = LoopAction::RecoverTdr(format!("{reason}"));
                        } else {
                            fail(&shared, reason);
                            loop_action = LoopAction::Break;
                        }
                        break;
                    }
                    Err(StageError::Cancelled) => {
                        have_output = 0;
                        break;
                    }
                }
            }
        }

        match loop_action {
            LoopAction::Break => break,
            LoopAction::RecoverTdr(err) => {
                if tdr_recovered || shared.stop.load(Ordering::Acquire) {
                    shared.fail(err, true);
                    break;
                }
                tdr_recovered = true;
                pending.clear();
                pipeline.take();

                // Wait ~500 ms for the GPU driver reset to settle, checking stop.
                let wait_until = Instant::now() + TDR_RECOVERY_WAIT;
                while Instant::now() < wait_until && !shared.stop.load(Ordering::Acquire) {
                    timer.wait(Duration::from_millis(50));
                }
                if shared.stop.load(Ordering::Acquire) {
                    break;
                }
                let reopen_query = EncodeQuery::new(current_size.0, current_size.1, query.fps);
                match GpuPipeline::open(
                    &source,
                    &adapter,
                    codec,
                    subtype,
                    reopen_query,
                    current_bitrate,
                    &shared,
                ) {
                    Ok(reopened) => {
                        if let Some(wgc) = reopened.wgc.as_ref() {
                            wgc.set_min_update_interval(frame_interval);
                        }
                        need_input = if reopened.generator.is_none() { 1 } else { 0 };
                        pipeline = Some(reopened);
                        key_pending = true;
                        key_submitted = false;
                        kicked = false;
                        have_output = 0;
                        bgra_gen = 0;
                        last_preview_gen = 0;
                        next_capture_at = Instant::now();
                        continue;
                    }
                    Err(reopen_err) => {
                        shared.fail(reopen_err, true);
                        break;
                    }
                }
            }
            LoopAction::Continue => {}
        }

        if shared.stop.load(Ordering::Acquire) || shared.failure.lock().unwrap().is_some() {
            break;
        }

        if !worked {
            let mft_busy = !pending.is_empty()
                || pipeline
                    .as_ref()
                    .and_then(|p| p.converter.as_ref())
                    .is_some_and(|c| c.has_in_flight_slots())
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

    pending.clear();
    pipeline.take();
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
