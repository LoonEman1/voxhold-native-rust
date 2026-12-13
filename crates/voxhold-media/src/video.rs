use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Instant,
};

use libwebrtc::{
    video_frame::{BoxVideoFrame, I420Buffer, NV12Buffer, VideoBuffer},
    video_stream::native::NativeVideoStream,
    video_track::RtcVideoTrack,
};
use tokio::sync::watch;
use tokio_stream::StreamExt;

use crate::{Event, Events};

const MAX_SIDE: u32 = 4096;
const MAX_PIXELS: u64 = 4096 * 2304;
const MAX_BURST_DRAIN: usize = 16;

/// Lock-free + async-notifying pause state shared between `VoiceHandle`,
/// `VideoStore`, and `video::consume`.
pub(crate) struct VideoPauseSignal {
    paused: AtomicBool,
    changed: watch::Sender<bool>,
}

impl Default for VideoPauseSignal {
    fn default() -> Self {
        let (changed, _) = watch::channel(false);
        Self {
            paused: AtomicBool::new(false),
            changed,
        }
    }
}

impl VideoPauseSignal {
    pub(crate) fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Update pause state and return the previous value.
    pub(crate) fn set_paused(&self, paused: bool) -> bool {
        let prev = self.paused.swap(paused, Ordering::AcqRel);
        if prev != paused {
            let _ = self.changed.send(paused);
        }
        prev
    }

    fn subscribe(&self) -> watch::Receiver<bool> {
        self.changed.subscribe()
    }
}

#[derive(Default)]
pub struct VideoRead {
    sequence: u64,
    pub(crate) viewport_width: u32,
    pub(crate) viewport_height: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl VideoRead {
    /// Forget which frame was decoded last, but keep the viewport bounds. A
    /// replacement engine has its own frame sequence; its first frame may even
    /// reuse sequence 1 at the same fitted size.
    pub(crate) fn forget_frame(&mut self) {
        self.sequence = 0;
        self.width = 0;
        self.height = 0;
    }
}

struct Frame {
    sequence: u64,
    #[allow(dead_code)]
    decoded_at: Instant,
    video: BoxVideoFrame,
}

#[derive(Default)]
struct Nv12Scratch {
    width: u32,
    height: u32,
    y_stride: u32,
    uv_stride: u32,
    y: Vec<u8>,
    uv: Vec<u8>,
}

impl Nv12Scratch {
    fn prepare(&mut self, width: u32, height: u32) {
        if self.width == width && self.height == height {
            return;
        }
        self.width = width;
        self.height = height;
        self.y_stride = width;
        self.uv_stride = width.div_ceil(2) * 2;
        let y_len = self.y_stride.saturating_mul(height) as usize;
        let uv_len = self.uv_stride.saturating_mul(height.div_ceil(2)) as usize;
        self.y.resize(y_len, 0);
        self.uv.resize(uv_len, 0);
    }
}

#[derive(Default)]
pub struct VideoStore {
    next_sequence: AtomicU64,
    latest: Mutex<Option<Arc<Frame>>>,
    scratch: Mutex<Option<I420Buffer>>,
    nv12_scratch: Mutex<Nv12Scratch>,
    pause: Arc<VideoPauseSignal>,
    /// Test-only: number of pictures actually scaled and converted. A skipped
    /// identity (same sequence and size, or no frame) does not count.
    #[cfg(test)]
    conversions: AtomicU64,
}

impl VideoStore {
    pub(crate) fn with_pause(pause: Arc<VideoPauseSignal>) -> Self {
        Self {
            pause,
            ..Self::default()
        }
    }

    pub fn set_paused(&self, paused: bool) -> bool {
        self.pause.set_paused(paused)
    }

    pub fn is_paused(&self) -> bool {
        self.pause.is_paused()
    }

    fn pause_signal(&self) -> Arc<VideoPauseSignal> {
        self.pause.clone()
    }

    fn publish(&self, video: BoxVideoFrame) -> bool {
        let w = video.buffer.width();
        let h = video.buffer.height();
        if w == 0
            || h == 0
            || w > MAX_SIDE
            || h > MAX_SIDE
            || u64::from(w) * u64::from(h) > MAX_PIXELS
        {
            return false;
        }
        let sequence = self.next_sequence.fetch_add(1, Ordering::Relaxed) + 1;
        *self.latest.lock().unwrap() = Some(Arc::new(Frame {
            sequence,
            decoded_at: Instant::now(),
            video,
        }));
        true
    }

    pub fn clear(&self) {
        self.latest.lock().unwrap().take();
        self.scratch.lock().unwrap().take();
        *self.nv12_scratch.lock().unwrap() = Nv12Scratch::default();
    }

    #[cfg(test)]
    pub fn read(&self, request: &mut VideoRead, output: &mut [u8]) -> isize {
        let Some(frame) = self.latest.lock().unwrap().clone() else {
            return 0;
        };
        let source = &frame.video.buffer;
        let (width, height) = fit(
            source.width(),
            source.height(),
            request.viewport_width,
            request.viewport_height,
        );
        let Some((len, dst_stride_i32, width_i32, height_i32)) =
            validate_bgra_target(width, height)
        else {
            return 0;
        };
        if request.sequence == frame.sequence && request.width == width && request.height == height
        {
            return 0;
        }
        if output.len() < len {
            return -(len as isize);
        }
        // SAFETY: `output.len() >= len` was just verified, and `convert_frame_ptr`
        // writes at most `height * width * 4 == len` bytes.
        if unsafe {
            self.convert_frame_ptr(
                &frame,
                request,
                width,
                height,
                output.as_mut_ptr(),
                dst_stride_i32,
                width_i32,
                height_i32,
            )
        } {
            len as isize
        } else {
            0
        }
    }

    /// Single-lock read into a growable BGRA buffer, avoiding the duplicate
    /// mutex lock and size-probe pass as well as any per-frame `memset(0)`
    /// before `libyuv` overwrites 100% of the output bytes.
    pub fn read_into_vec(&self, request: &mut VideoRead, output: &mut Vec<u8>) -> bool {
        let Some(frame) = self.latest.lock().unwrap().clone() else {
            return false;
        };
        let source = &frame.video.buffer;
        let (width, height) = fit(
            source.width(),
            source.height(),
            request.viewport_width,
            request.viewport_height,
        );
        if request.sequence == frame.sequence && request.width == width && request.height == height
        {
            return false;
        }
        let Some((len, dst_stride_i32, width_i32, height_i32)) =
            validate_bgra_target(width, height)
        else {
            return false;
        };
        output.clear();
        if output.capacity() < len {
            output.reserve_exact(len);
        }
        // SAFETY:
        // - `output.clear()` + `output.reserve_exact(len)` guarantees `output.as_mut_ptr()`
        //   points to a writable allocation of at least `len = width * height * 4` bytes.
        // - `convert_frame_ptr` writes all `len` bytes tightly packed (`dst_stride == width * 4`)
        //   and returns `true` ONLY when `libyuv` (`I420ToARGB`/`NV12ToARGB`) returned `0`.
        // - `output.set_len(len)` is only called when `convert_frame_ptr` returns `true`,
        //   so uninitialized bytes can never be exposed on failure.
        let ok = unsafe {
            self.convert_frame_ptr(
                &frame,
                request,
                width,
                height,
                output.as_mut_ptr(),
                dst_stride_i32,
                width_i32,
                height_i32,
            )
        };
        if ok {
            unsafe {
                output.set_len(len);
            }
            if output.capacity() > len.saturating_mul(4).max(256 * 1024) {
                output.shrink_to(len);
            }
            true
        } else {
            false
        }
    }

    /// Write converted BGRA pixels directly to `dst_ptr`.
    ///
    /// # Safety
    /// `dst_ptr` must be valid for writes of `dst_stride_i32 * height_i32` bytes
    /// (`width * height * 4`), and `validate_bgra_target(width, height)` must have
    /// returned `Some((_, dst_stride_i32, width_i32, height_i32))`.
    #[allow(clippy::too_many_arguments)]
    unsafe fn convert_frame_ptr(
        &self,
        frame: &Frame,
        request: &mut VideoRead,
        width: u32,
        height: u32,
        dst_ptr: *mut u8,
        dst_stride_i32: i32,
        width_i32: i32,
        height_i32: i32,
    ) -> bool {
        let source = &frame.video.buffer;
        let converted = if width == source.width() && height == source.height() {
            if let Some(nv12) = source.as_nv12() {
                unsafe {
                    bgra_nv12_ptr(
                        nv12.data().0,
                        nv12.strides().0,
                        nv12.data().1,
                        nv12.strides().1,
                        dst_ptr,
                        dst_stride_i32,
                        width_i32,
                        height_i32,
                    )
                }
            } else if let Some(i420) = source.as_i420() {
                unsafe { bgra_i420_ptr(i420, dst_ptr, dst_stride_i32, width_i32, height_i32) }
            } else {
                let converted = source.to_i420();
                unsafe { bgra_i420_ptr(&converted, dst_ptr, dst_stride_i32, width_i32, height_i32) }
            }
        } else if let Some(nv12) = source.as_nv12() {
            let mut scratch = self.nv12_scratch.lock().unwrap();
            scratch.prepare(width, height);
            if !scale_nv12(nv12, &mut scratch) {
                return false;
            }
            unsafe {
                bgra_nv12_ptr(
                    &scratch.y,
                    scratch.y_stride,
                    &scratch.uv,
                    scratch.uv_stride,
                    dst_ptr,
                    dst_stride_i32,
                    width_i32,
                    height_i32,
                )
            }
        } else {
            let converted;
            let source = if let Some(buffer) = source.as_i420() {
                buffer
            } else {
                converted = source.to_i420();
                &converted
            };
            let mut scratch = self.scratch.lock().unwrap();
            if scratch
                .as_ref()
                .is_none_or(|image| image.width() != width || image.height() != height)
            {
                *scratch = Some(I420Buffer::new(width, height));
            }
            let scaled = scratch.as_mut().unwrap();
            if !scale_i420(source, scaled) {
                return false;
            }
            unsafe { bgra_i420_ptr(scaled, dst_ptr, dst_stride_i32, width_i32, height_i32) }
        };
        if !converted {
            return false;
        }
        // Count only a picture that really reached the output buffer: a
        // rejected read or a failed scale/convert is not a conversion.
        #[cfg(test)]
        self.conversions.fetch_add(1, Ordering::Relaxed);
        request.sequence = frame.sequence;
        request.width = width;
        request.height = height;
        true
    }
}

#[cfg(test)]
impl VideoStore {
    /// Test-only: publish a frame through the production path so a viewer test
    /// can prove a viewport change re-reads an already decoded picture.
    pub(crate) fn publish_i420(&self, buffer: I420Buffer) -> bool {
        self.publish(libwebrtc::video_frame::VideoFrame::new(
            libwebrtc::video_frame::VideoRotation::VideoRotation0,
            Box::new(buffer) as Box<dyn VideoBuffer>,
        ))
    }

    /// Test-only: how many pictures were actually converted. A read that finds
    /// the same sequence and size (or no frame) is not counted.
    pub(crate) fn conversions(&self) -> u64 {
        self.conversions.load(Ordering::Relaxed)
    }
}

fn fit(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if max_w == 0 || max_h == 0 || w == 0 || h == 0 {
        return (0, 0);
    }
    let max_w = u64::from(MAX_SIDE.min(max_w).min(w));
    let max_h = u64::from(2304.min(max_h).min(h));
    let w = u64::from(w);
    let h = u64::from(h);
    if max_w * h <= max_h * w {
        (max_w as u32, (max_w * h / w).max(1) as u32)
    } else {
        ((max_h * w / h).max(1) as u32, max_h as u32)
    }
}

fn validate_bgra_target(width: u32, height: u32) -> Option<(usize, i32, i32, i32)> {
    if width == 0 || height == 0 {
        return None;
    }
    let row_bytes = width.checked_mul(4)?;
    let len = (row_bytes as usize).checked_mul(height as usize)?;
    let dst_stride_i32 = i32::try_from(row_bytes).ok()?;
    let width_i32 = i32::try_from(width).ok()?;
    let height_i32 = i32::try_from(height).ok()?;
    Some((len, dst_stride_i32, width_i32, height_i32))
}

#[cfg(test)]
fn bgra(source: &I420Buffer, output: &mut [u8], width: u32, height: u32) {
    let Some((len, dst_stride_i32, width_i32, height_i32)) = validate_bgra_target(width, height)
    else {
        return;
    };
    assert!(output.len() >= len);
    let ok = unsafe {
        bgra_i420_ptr(
            source,
            output.as_mut_ptr(),
            dst_stride_i32,
            width_i32,
            height_i32,
        )
    };
    assert!(ok, "I420ToARGB failed");
}

/// # Safety
/// `dst_ptr` must be valid for writes of `dst_stride_i32 * height_i32` bytes
/// with positive `width_i32` and `height_i32`.
unsafe fn bgra_i420_ptr(
    source: &I420Buffer,
    dst_ptr: *mut u8,
    dst_stride_i32: i32,
    width_i32: i32,
    height_i32: i32,
) -> bool {
    let (Ok(w), Ok(h)) = (u32::try_from(width_i32), u32::try_from(height_i32)) else {
        return false;
    };
    if w == 0 || h == 0 || source.width() != w || source.height() != h {
        return false;
    }
    let (y, u, v) = source.data();
    let (sy, su, sv) = source.strides();
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);
    if sy < w || su < cw || sv < cw {
        return false;
    }
    let (Ok(sy_i32), Ok(su_i32), Ok(sv_i32)) =
        (i32::try_from(sy), i32::try_from(su), i32::try_from(sv))
    else {
        return false;
    };
    let (Some(y_req), Some(u_req), Some(v_req)) = (
        (sy as usize).checked_mul(h as usize),
        (su as usize).checked_mul(ch as usize),
        (sv as usize).checked_mul(ch as usize),
    ) else {
        return false;
    };
    if y.len() < y_req || u.len() < u_req || v.len() < v_req {
        return false;
    }
    // libyuv names its fourcc in register order. On little-endian Windows
    // `I420ToARGB` writes B,G,R,A bytes, exactly the BGRA surface GPUI uploads,
    // so the UI no longer swaps every pixel. Rows are written top to bottom and
    // the picture keeps the source orientation.
    unsafe {
        I420ToARGB(
            y.as_ptr(),
            sy_i32,
            u.as_ptr(),
            su_i32,
            v.as_ptr(),
            sv_i32,
            dst_ptr,
            dst_stride_i32,
            width_i32,
            height_i32,
        ) == 0
    }
}

/// # Safety
/// `dst_ptr` must be valid for writes of `dst_stride_i32 * height_i32` bytes
/// with positive `width_i32` and `height_i32`.
#[allow(clippy::too_many_arguments)]
unsafe fn bgra_nv12_ptr(
    y: &[u8],
    sy: u32,
    uv: &[u8],
    suv: u32,
    dst_ptr: *mut u8,
    dst_stride_i32: i32,
    width_i32: i32,
    height_i32: i32,
) -> bool {
    let (Ok(w), Ok(h)) = (u32::try_from(width_i32), u32::try_from(height_i32)) else {
        return false;
    };
    if w == 0 || h == 0 {
        return false;
    }
    let uv_min_stride = w.div_ceil(2) * 2;
    let ch = h.div_ceil(2);
    if sy < w || suv < uv_min_stride {
        return false;
    }
    let (Ok(sy_i32), Ok(suv_i32)) = (i32::try_from(sy), i32::try_from(suv)) else {
        return false;
    };
    let (Some(y_req), Some(uv_req)) = (
        (sy as usize).checked_mul(h as usize),
        (suv as usize).checked_mul(ch as usize),
    ) else {
        return false;
    };
    if y.len() < y_req || uv.len() < uv_req {
        return false;
    }
    unsafe {
        NV12ToARGB(
            y.as_ptr(),
            sy_i32,
            uv.as_ptr(),
            suv_i32,
            dst_ptr,
            dst_stride_i32,
            width_i32,
            height_i32,
        ) == 0
    }
}

unsafe extern "C" {
    fn I420ToARGB(
        src_y: *const u8,
        src_stride_y: i32,
        src_u: *const u8,
        src_stride_u: i32,
        src_v: *const u8,
        src_stride_v: i32,
        dst_argb: *mut u8,
        dst_stride_argb: i32,
        width: i32,
        height: i32,
    ) -> i32;
    fn NV12ToARGB(
        src_y: *const u8,
        src_stride_y: i32,
        src_uv: *const u8,
        src_stride_uv: i32,
        dst_argb: *mut u8,
        dst_stride_argb: i32,
        width: i32,
        height: i32,
    ) -> i32;
    fn I420Scale(
        src_y: *const u8,
        sy: i32,
        src_u: *const u8,
        su: i32,
        src_v: *const u8,
        sv: i32,
        source_width: i32,
        source_height: i32,
        dst_y: *mut u8,
        dy: i32,
        dst_u: *mut u8,
        du: i32,
        dst_v: *mut u8,
        dv: i32,
        output_width: i32,
        output_height: i32,
        filter: i32,
    ) -> i32;
    fn NV12Scale(
        src_y: *const u8,
        src_stride_y: i32,
        src_uv: *const u8,
        src_stride_uv: i32,
        src_width: i32,
        src_height: i32,
        dst_y: *mut u8,
        dst_stride_y: i32,
        dst_uv: *mut u8,
        dst_stride_uv: i32,
        dst_width: i32,
        dst_height: i32,
        filter: i32,
    ) -> i32;
}

fn scale_nv12(source: &NV12Buffer, output: &mut Nv12Scratch) -> bool {
    let (sy, suv) = source.strides();
    let (src_y, src_uv) = source.data();
    unsafe {
        NV12Scale(
            src_y.as_ptr(),
            sy as i32,
            src_uv.as_ptr(),
            suv as i32,
            source.width() as i32,
            source.height() as i32,
            output.y.as_mut_ptr(),
            output.y_stride as i32,
            output.uv.as_mut_ptr(),
            output.uv_stride as i32,
            output.width as i32,
            output.height as i32,
            2, // kFilterBilinear
        ) == 0
    }
}

fn scale_i420(source: &I420Buffer, output: &mut I420Buffer) -> bool {
    let (width, height) = (output.width(), output.height());
    let (sy, su, sv) = source.strides();
    let (dy, du, dv) = output.strides();
    let (src_y, src_u, src_v) = source.data();
    let (dst_y, dst_u, dst_v) = output.data_mut();
    // Each plane and its stride come from matching WebRTC buffers.
    unsafe {
        I420Scale(
            src_y.as_ptr(),
            sy as i32,
            src_u.as_ptr(),
            su as i32,
            src_v.as_ptr(),
            sv as i32,
            source.width() as i32,
            source.height() as i32,
            dst_y.as_mut_ptr(),
            dy as i32,
            dst_u.as_mut_ptr(),
            du as i32,
            dst_v.as_mut_ptr(),
            dv as i32,
            width as i32,
            height as i32,
            2, // kFilterBilinear
        ) == 0
    }
}

pub async fn consume(
    mut tracks: watch::Receiver<Option<RtcVideoTrack>>,
    frames: Arc<VideoStore>,
    events: Arc<Events>,
) {
    let pause = frames.pause_signal();
    let mut pause_rx = pause.subscribe();
    loop {
        'current: loop {
            let Some(track) = tracks.borrow_and_update().clone() else {
                break;
            };
            let mut last_paused = *pause_rx.borrow_and_update();
            track.set_enabled(!last_paused);
            let track_ctrl = track.clone();
            let mut stream = NativeVideoStream::new(track);
            loop {
                tokio::select! {
                    biased;
                    changed = tracks.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        continue 'current;
                    }
                    changed = pause_rx.changed() => {
                        if changed.is_ok() {
                            let paused = *pause_rx.borrow_and_update();
                            if paused != last_paused {
                                last_paused = paused;
                                track_ctrl.set_enabled(!paused);
                            }
                        }
                    }
                    frame = stream.next() => {
                        let Some(first) = frame else { break 'current };
                        let mut newest = first;
                        let mut ended = false;
                        // Drain any burst of frames queued during a CPU/scheduling
                        // spike without yielding so only the freshest picture is kept.
                        for _ in 0..MAX_BURST_DRAIN {
                            let next = tokio::select! {
                                biased;
                                f = stream.next() => f,
                                _ = std::future::ready(()) => break,
                            };
                            match next {
                                Some(f) => newest = f,
                                None => {
                                    ended = true;
                                    break;
                                }
                            }
                        }
                        if !frames.is_paused() && frames.publish(newest) {
                            events.push(Event::Frame);
                        }
                        if ended {
                            break 'current;
                        }
                    }
                }
            }
        }
        tokio::select! {
            biased;
            changed = tracks.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            _ = pause_rx.changed() => {
                let _ = *pause_rx.borrow_and_update();
            }
        }
    }
}

#[cfg(test)]
mod tests;
