//! One long-lived hardware encoder session of a publication.
//!
//! The probe of [`super`] answers "can this machine encode this pair once".
//! A live publication needs the same transform kept open and driven for its
//! whole duration, so this module owns one encoder thread with its own COM
//! apartment and Media Foundation startup. The publisher engine only submits
//! captured frames and polls encoded access units; it never touches an MFT.
//!
//! The input queue is bounded and the drop happens **before** the encoder:
//! a frame that was never encoded cannot break a reference chain, so an input
//! drop needs no recovery. A dropped **encoded** packet does: the receiver
//! lost a frame later frames refer to, so the session requests a keyframe.
//! The same rule covers a PLI/FIR from the pass-through encoder and a driver
//! error that left the bitstream incomplete.
//!
//! Codec containers produced by Media Foundation here:
//! - H.264: Annex B with SPS/PPS and IDR;
//! - AV1: low-overhead OBU temporal units with the sequence header;
//! - VP8/VP9: the complete access unit.
//!
//! Timestamps are the capture time in microseconds and strictly increase.

use std::{
    fmt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use libwebrtc::{
    native::yuv_helper::i420_to_nv12,
    video_frame::{I420Buffer, VideoBuffer},
};
use tokio::sync::Notify;

use super::{AdapterInfo, Codec, EncodeQuery};
use crate::screen_capture::{
    CaptureFailure, CapturedImage, PreviewDemand, PreviewStore, ScreenSource,
};

/// How many converted pictures one session keeps for reuse. Two frames can be
/// in the input queue and a third can be handed to the driver before the
/// session releases it; the pool never grows beyond this.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const NV12_POOL_LIMIT: usize = 4;

#[cfg(not(windows))]
mod unsupported;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod zero_copy;

#[cfg(test)]
mod fake;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use fake::FakeGpuEncoder;
/// One captured frame in the encoder's input format.
///
/// Media Foundation encoders of the four SDR codecs take NV12. The conversion
/// from the captured I420 happens on the engine's frame thread; no user content
/// is logged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Nv12Frame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    /// Capture time relative to the engine start, in microseconds.
    pub timestamp_us: i64,
}

impl Nv12Frame {
    pub fn from_captured(image: &CapturedImage, timestamp_us: i64) -> Self {
        Self::convert(image, timestamp_us, None)
    }

    /// Convert `image` into a buffer taken from the session's bounded pool.
    /// The buffer is released back only after the encoder thread has copied it
    /// into the Media Foundation sample, so the reader keeps ownership until
    /// it is done.
    pub(crate) fn from_captured_pooled(
        image: &CapturedImage,
        timestamp_us: i64,
        pool: &Nv12Pool,
    ) -> Self {
        Self::convert(image, timestamp_us, Some(pool))
    }

    fn convert(image: &CapturedImage, timestamp_us: i64, pool: Option<&Nv12Pool>) -> Self {
        let buffer = &image.i420;
        let Some(length) = nv12_length(buffer, image.width, image.height) else {
            return Self {
                width: image.width,
                height: image.height,
                data: Vec::new(),
                timestamp_us,
            };
        };
        let mut data = match pool {
            Some(pool) => pool.acquire(image.width, image.height, length),
            None => vec![0u8; length],
        };
        if !write_nv12(buffer, image.width, image.height, &mut data) {
            // A malformed I420 buffer cannot be handed to the encoder; the
            // session reports the failure at input time instead of sending a
            // frame of the wrong size.
            data.clear();
        }
        Self {
            width: image.width,
            height: image.height,
            data,
            timestamp_us,
        }
    }
}

/// A bounded set of converted NV12 buffers of one encoder session.
///
/// A buffer is reused only when width, height and byte length all match, so a
/// resolution change never reinterprets an old stride. Asking for a new size
/// drops every buffer of the previous size; the session also owns a fresh pool
/// when the encoder is reopened for other settings.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct Nv12Pool {
    free: Mutex<Vec<PooledNv12>>,
    limit: usize,
    allocated: AtomicU64,
    reused: AtomicU64,
}

struct PooledNv12 {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

impl Nv12Pool {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            free: Mutex::new(Vec::new()),
            limit: limit.max(1),
            allocated: AtomicU64::new(0),
            reused: AtomicU64::new(0),
        }
    }

    fn acquire(&self, width: u32, height: u32, length: usize) -> Vec<u8> {
        if let Ok(mut free) = self.free.lock() {
            // A buffer of another picture size is never reused for this frame.
            free.retain(|buffer| {
                buffer.width == width && buffer.height == height && buffer.data.len() == length
            });
            if let Some(buffer) = free.pop() {
                self.reused.fetch_add(1, Ordering::Relaxed);
                return buffer.data;
            }
        }
        self.allocated.fetch_add(1, Ordering::Relaxed);
        vec![0u8; length]
    }

    pub(crate) fn release(&self, width: u32, height: u32, data: Vec<u8>) {
        let Ok(mut free) = self.free.lock() else {
            return;
        };
        free.retain(|buffer| buffer.width == width && buffer.height == height);
        if free.len() < self.limit {
            free.push(PooledNv12 {
                width,
                height,
                data,
            });
        }
    }

    /// Converted buffers allocated so far (a counter for the measurement test).
    #[cfg(test)]
    fn allocated(&self) -> u64 {
        self.allocated.load(Ordering::Relaxed)
    }

    /// Buffers served from the pool so far (a counter for the measurement test).
    #[cfg(test)]
    fn reused(&self) -> u64 {
        self.reused.load(Ordering::Relaxed)
    }
}

/// Byte length of the NV12 picture of `buffer`, `None` when it cannot be
/// represented as one contiguous slice.
fn nv12_length(buffer: &I420Buffer, width: u32, height: u32) -> Option<usize> {
    let luma = (width as usize).checked_mul(height as usize)?;
    let chroma = (buffer.chroma_width() as usize)
        .checked_mul(buffer.chroma_height() as usize)?
        .checked_mul(2)?;
    luma.checked_add(chroma)
}

/// Repack the captured I420 planes into the NV12 layout an MFT takes.
///
/// This is a bounded copy, not a colour conversion: the screen path already
/// delivers I420 in the target range and the chroma planes are only
/// interleaved U/V, with no BT.601 maths here. The existing libyuv helper does
/// the same pure repack with SIMD; the scalar form of the previous
/// implementation stays in the test module as the byte-for-byte reference.
#[cfg(test)]
fn nv12_from_i420(buffer: &I420Buffer, width: u32, height: u32) -> Vec<u8> {
    let Some(length) = nv12_length(buffer, width, height) else {
        return Vec::new();
    };
    let mut data = vec![0u8; length];
    if !write_nv12(buffer, width, height, &mut data) {
        return Vec::new();
    }
    data
}

/// Write I420 planes into a preallocated NV12 buffer. `data` must already be
/// exactly the size [`nv12_length`] reports; strides of the source are read
/// and every destination row is packed without padding.
fn write_nv12(buffer: &I420Buffer, width: u32, height: u32, data: &mut [u8]) -> bool {
    let (stride_y, stride_u, stride_v) = buffer.strides();
    let (chroma_width, chroma_height) = (buffer.chroma_width(), buffer.chroma_height());
    let expected_cw = width.div_ceil(2);
    let expected_ch = height.div_ceil(2);
    let Some(dst_stride_uv) = chroma_width.checked_mul(2) else {
        return false;
    };
    let Some(luma) = (width as usize).checked_mul(height as usize) else {
        return false;
    };
    let Some(uv) = (chroma_width as usize)
        .checked_mul(chroma_height as usize)
        .and_then(|samples| samples.checked_mul(2))
    else {
        return false;
    };
    let Some(total) = luma.checked_add(uv) else {
        return false;
    };
    if width == 0
        || height == 0
        || buffer.width() != width
        || buffer.height() != height
        || chroma_width != expected_cw
        || chroma_height != expected_ch
        || stride_y < width
        || stride_u < chroma_width
        || stride_v < chroma_width
        || data.len() != total
        || i32::try_from(width).is_err()
        || i32::try_from(height).is_err()
        || i32::try_from(stride_y).is_err()
        || i32::try_from(stride_u).is_err()
        || i32::try_from(stride_v).is_err()
        || i32::try_from(dst_stride_uv).is_err()
    {
        return false;
    }
    let (data_y, data_u, data_v) = buffer.data();
    let (Some(y_bytes), Some(u_bytes), Some(v_bytes)) = (
        (stride_y as usize).checked_mul(height as usize),
        (stride_u as usize).checked_mul(chroma_height as usize),
        (stride_v as usize).checked_mul(chroma_height as usize),
    ) else {
        return false;
    };
    // The libyuv wrapper asserts these bounds before crossing the FFI.
    if data_y.len() < y_bytes || data_u.len() < u_bytes || data_v.len() < v_bytes {
        return false;
    }
    let (dst_y, dst_uv) = data.split_at_mut(luma);
    i420_to_nv12(
        data_y,
        stride_y,
        data_u,
        stride_u,
        data_v,
        stride_v,
        dst_y,
        width,
        dst_uv,
        dst_stride_uv,
        width as i32,
        height as i32,
    );
    true
}

/// What [`GpuEncoder::submit`] did with one captured frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodeSubmit {
    /// The bounded queue accepted the frame.
    Queued,
    /// The queue was full; the newest frame was dropped before the encoder.
    Dropped,
    /// The session already ended.
    Closed,
}

/// One encoded video access unit, ready for the pass-through encoder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedAccessUnit {
    pub payload: Vec<u8>,
    pub keyframe: bool,
    pub width: u32,
    pub height: u32,
    /// Capture timestamp in microseconds; strictly increasing per session.
    pub timestamp_us: i64,
}

/// Everything a failed session must tell the publisher. `device_lost` selects
/// the one explicit user message; the publisher still never replaces the codec.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuEncoderFailure {
    pub message: String,
    pub device_lost: bool,
}

/// Measured counters of one hardware session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EncoderCounters {
    pub submitted: u64,
    /// Frames rejected by the bounded input queue before encoding.
    pub dropped_input: u64,
    /// Access units the encoder produced.
    pub encoded: u64,
    pub keyframes: u64,
    /// Encoded access units dropped because the output queue was full.
    pub dropped_output: u64,
    /// Keyframe requests the session received (PLI/FIR, driver recovery).
    pub keyframe_requests: u64,
    /// Last bitrate the driver accepted.
    pub bitrate_bps: u32,
    /// The driver confirmed the mean bitrate through its codec API.
    pub bitrate_applied: bool,
}

impl EncoderCounters {
    /// `true` only when frames really left the hardware encoder: the
    /// confirmation the UI and the diagnostics use.
    pub fn delivered(&self) -> bool {
        self.encoded > self.dropped_output
    }
}

/// Parse the vendor part of `MFT_ENUM_HARDWARE_VENDOR_ID_Attribute`.
///
/// NVIDIA reports `"VEN_10DE"` on the transform's attribute store. The value
/// names the hardware vendor, not the adapter, so it is a cross-check that can
/// refuse a transform from another vendor but cannot prove which of several
/// adapters of the same vendor was opened.
pub(crate) fn hardware_vendor(text: &str) -> Option<u32> {
    let rest = text.trim().strip_prefix("VEN_")?;
    u32::from_str_radix(rest.trim_end_matches('\0'), 16)
        .ok()
        .filter(|vendor| *vendor != 0)
}

/// What the open session itself reported about its adapter.
///
/// Media Foundation does not promise that an activation object exposes the
/// adapter it was enumerated for. The session always reads what the open MFT
/// has: the adapter LUID where a driver provides it and the hardware vendor id
/// otherwise. When neither distinguishes the adapter, the session can only
/// repeat the adapter it was asked to open, and that value must not be
/// presented as proof of the open transform.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AdapterEvidence {
    /// The adapter LUID was read from the open MFT (or its activation) and
    /// matched the requested plan.
    MftAttribute,
    /// The driver exposes no adapter LUID; the vendor id was checked where it
    /// exists, but the adapter itself is the plan echoed back by this session,
    /// not evidence about the open transform.
    #[default]
    PlanEcho,
}

/// The live encoder of one attempt. The engine owns exactly one.
pub trait GpuEncoder: Send {
    /// True when the encoder session owns GPU screen capture directly (WGC ->
    /// D3D11 VideoProcessor -> MF DXGI surface), bypassing CPU frame polling.
    fn self_capturing(&self) -> bool {
        false
    }

    /// Capture-side failure reported by a [`Self::self_capturing`] session.
    fn capture_failure(&self) -> Option<CaptureFailure> {
        None
    }

    /// Configured output `(width, height)` of a [`Self::self_capturing`] session.
    fn capture_size(&self) -> Option<(u32, u32)> {
        None
    }

    /// Wakes when a [`Self::self_capturing`] session enqueues a new encoded
    /// packet so the frame loop forwards it without waiting for the next tick.
    fn packet_notify(&self) -> Option<Arc<Notify>> {
        None
    }

    /// Enqueue a captured frame without blocking.
    fn submit(&mut self, frame: Nv12Frame) -> EncodeSubmit;

    /// The hardware session reserves input space before allocating its NV12
    /// copy. Other encoders can retain the ordinary `submit` implementation.
    fn submit_captured(&mut self, frame: &CapturedImage, timestamp_us: i64) -> EncodeSubmit {
        self.submit(Nv12Frame::from_captured(frame, timestamp_us))
    }

    /// Take the oldest encoded access unit, if any.
    fn next_packet(&mut self) -> Option<EncodedAccessUnit>;

    /// Return a consumed encoded access unit's payload buffer for reuse so
    /// steady-state 60-120 Hz encoding avoids per-packet heap allocations.
    fn recycle_packet(&mut self, _packet: EncodedAccessUnit) {}

    /// The pass-through encoder asked for a keyframe (PLI/FIR or an internal
    /// reconfiguration).
    fn request_keyframe(&mut self);

    /// A new driver-side rate-control target.
    fn set_bitrate(&mut self, target_bps: u32);

    fn counters(&self) -> EncoderCounters;

    /// The adapter the open session really uses. The engine compares it with
    /// the attempt's plan before the GUI may call the stream «GPU».
    fn adapter(&self) -> Option<AdapterInfo>;

    /// Where [`Self::adapter`] came from. The default is the honest answer for
    /// a double: it repeats the plan and proves nothing about a driver.
    fn adapter_evidence(&self) -> AdapterEvidence {
        AdapterEvidence::PlanEcho
    }

    /// The terminal failure of this session, if it already ended.
    fn failure(&self) -> Option<GpuEncoderFailure>;

    /// Stop the encoder thread and release its COM/MFT objects.
    fn shutdown(&mut self);
}

/// Open one hardware session on `adapter` for `codec`. The call returns after
/// the worker activated the transform and configured its types, so an
/// activation failure is reported before any publication is created.
pub fn open_gpu_encoder(
    adapter: &AdapterInfo,
    codec: Codec,
    query: EncodeQuery,
    bitrate_bps: u32,
) -> Result<Box<dyn GpuEncoder>, String> {
    #[cfg(windows)]
    {
        windows::HardwareEncoder::open(adapter, codec, query, bitrate_bps)
            .map(|encoder| Box::new(encoder) as Box<dyn GpuEncoder>)
    }
    #[cfg(not(windows))]
    {
        let _ = (adapter, codec, query, bitrate_bps);
        Err(unsupported::MESSAGE.to_owned())
    }
}

/// Open a zero-copy GPU capture + hardware encoder session (WGC -> D3D11
/// VideoProcessor -> MF DXGI surface) on Windows. Returns an error when D3D11,
/// WGC, or `MF_SA_D3D11_AWARE` is unavailable so the caller can fall back cleanly.
pub fn open_zero_copy_gpu_encoder(
    source: &ScreenSource,
    adapter: &AdapterInfo,
    codec: Codec,
    query: EncodeQuery,
    bitrate_bps: u32,
    preview: Arc<PreviewStore>,
    demand: Arc<PreviewDemand>,
) -> Result<Box<dyn GpuEncoder>, String> {
    open_zero_copy_gpu_encoder_for_resolution(
        source,
        adapter,
        codec,
        query,
        crate::publisher::Resolution::Native,
        bitrate_bps,
        preview,
        demand,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn open_zero_copy_gpu_encoder_for_resolution(
    source: &ScreenSource,
    adapter: &AdapterInfo,
    codec: Codec,
    query: EncodeQuery,
    resolution: crate::publisher::Resolution,
    bitrate_bps: u32,
    preview: Arc<PreviewStore>,
    demand: Arc<PreviewDemand>,
) -> Result<Box<dyn GpuEncoder>, String> {
    #[cfg(windows)]
    {
        zero_copy::ZeroCopyGpuEncoder::open(
            source,
            adapter,
            codec,
            query,
            resolution,
            bitrate_bps,
            preview,
            demand,
        )
        .map(|encoder| Box::new(encoder) as Box<dyn GpuEncoder>)
    }
    #[cfg(not(windows))]
    {
        let _ = (
            source,
            adapter,
            codec,
            query,
            resolution,
            bitrate_bps,
            preview,
            demand,
        );
        Err(unsupported::MESSAGE.to_owned())
    }
}

impl fmt::Display for GpuEncoderFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

#[cfg(test)]
mod conversion_tests {
    use std::time::Instant;

    use super::*;
    use libwebrtc::video_frame::I420Buffer;

    /// A synthetic I420 picture with colour bars, thin lines and a chroma
    /// gradient. `padded` makes every source stride wider than the logical
    /// width, the case a real capture delivers.
    fn synthetic(width: u32, height: u32, padded: bool) -> I420Buffer {
        let chroma_width = width.div_ceil(2);
        let mut buffer = if padded {
            I420Buffer::with_strides(
                width,
                height,
                width + 16,
                chroma_width + 8,
                chroma_width + 24,
            )
        } else {
            I420Buffer::new(width, height)
        };
        let (stride_y, stride_u, stride_v) = buffer.strides();
        let (chroma_width, chroma_height) = (buffer.chroma_width(), buffer.chroma_height());
        let (y, u, v) = buffer.data_mut();
        // Fill every byte, including the row padding, so no test reads
        // uninitialised memory.
        for (index, byte) in y.iter_mut().enumerate() {
            *byte = (index.wrapping_mul(13) % 256) as u8;
        }
        for (index, byte) in u.iter_mut().enumerate() {
            *byte = (index.wrapping_mul(7) % 256) as u8;
        }
        for (index, byte) in v.iter_mut().enumerate() {
            *byte = (index.wrapping_mul(11) % 256) as u8;
        }
        for row in 0..height as usize {
            for column in 0..width as usize {
                let bar = (column * 8 / width.max(1) as usize) as u8;
                let base = match bar {
                    0 => 16,
                    1 => 235,
                    2 => 81,
                    3 => 145,
                    4 => 41,
                    5 => 170,
                    6 => 100,
                    _ => 200,
                };
                // Thin one-pixel rules stand in for text/edges.
                let value = if column % 37 == 0 || row % 31 == 0 {
                    235
                } else {
                    base
                };
                y[row * stride_y as usize + column] = value;
            }
        }
        for row in 0..chroma_height as usize {
            for column in 0..chroma_width as usize {
                u[row * stride_u as usize + column] = ((column * 7 + row * 13) % 224 + 16) as u8;
                v[row * stride_v as usize + column] = ((column * 11 + row * 5) % 224 + 16) as u8;
            }
        }
        buffer
    }

    /// The scalar implementation this change replaces, kept as the exact byte
    /// reference for the SIMD repack.
    fn reference_nv12_into(buffer: &I420Buffer, width: u32, height: u32, data: &mut [u8]) {
        let (stride_y, stride_u, stride_v) = buffer.strides();
        let (chroma_width, chroma_height) = (buffer.chroma_width(), buffer.chroma_height());
        let luma = width as usize * height as usize;
        let (data_y, data_u, data_v) = buffer.data();
        for row in 0..height as usize {
            let source = row * stride_y as usize;
            let target = row * width as usize;
            let count = width.min(stride_y) as usize;
            data[target..target + count].copy_from_slice(&data_y[source..source + count]);
        }
        let uv = luma;
        for row in 0..chroma_height as usize {
            let source_u = row * stride_u as usize;
            let source_v = row * stride_v as usize;
            let target = uv + row * chroma_width as usize * 2;
            for column in 0..chroma_width as usize {
                data[target + column * 2] = data_u[source_u + column];
                data[target + column * 2 + 1] = data_v[source_v + column];
            }
        }
    }

    fn reference_nv12(buffer: &I420Buffer, width: u32, height: u32) -> Vec<u8> {
        let length = nv12_length(buffer, width, height).expect("a valid NV12 size");
        let mut data = vec![0u8; length];
        reference_nv12_into(buffer, width, height, &mut data);
        data
    }

    #[test]
    fn i420_converts_to_a_packed_nv12_frame() {
        let mut buffer = I420Buffer::new(4, 2);
        let chroma = (
            buffer.chroma_width() as usize,
            buffer.chroma_height() as usize,
        );
        let (stride_y, stride_u, stride_v) = buffer.strides();
        {
            let (y, u, v) = buffer.data_mut();
            for row in 0..2 {
                for column in 0..4 {
                    y[row * stride_y as usize + column] = (row * 4 + column) as u8;
                }
            }
            for row in 0..chroma.1 {
                for column in 0..chroma.0 {
                    u[row * stride_u as usize + column] = 10 + column as u8;
                    v[row * stride_v as usize + column] = 20 + column as u8;
                }
            }
        }
        let data = nv12_from_i420(&buffer, 4, 2);
        assert_eq!(data.len(), 4 * 2 + 2 * 2);
        assert_eq!(&data[..8], &[0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(&data[8..], &[10, 20, 11, 21]);
    }

    /// The SIMD repack must be byte-for-byte identical to the scalar one at
    /// both standard resolutions, with padded strides, and at odd sizes.
    #[test]
    fn simd_repack_matches_the_scalar_reference() {
        for (width, height, padded) in [
            (1280, 720, false),
            (1280, 720, true),
            (1920, 1080, false),
            (1920, 1080, true),
            (641, 361, false),
            (641, 361, true),
            (5, 3, false),
            (2, 2, false),
        ] {
            let buffer = synthetic(width, height, padded);
            let expected = reference_nv12(&buffer, width, height);
            let actual = nv12_from_i420(&buffer, width, height);
            assert_eq!(
                actual, expected,
                "repack differs at {width}x{height}, padded={padded}"
            );
        }
    }

    /// A buffer is reused only for the exact same picture size. Two different
    /// resolutions with the same byte length must not share a buffer.
    #[test]
    fn the_pool_reuses_only_the_same_picture_size() {
        let pool = Nv12Pool::new(4);
        let hd = CapturedImage {
            width: 1280,
            height: 720,
            i420: synthetic(1280, 720, false),
            preview: None,
        };
        let first = Nv12Frame::from_captured_pooled(&hd, 1, &pool);
        assert_eq!(pool.allocated(), 1);
        assert_eq!(pool.reused(), 0);
        let (width, height, length) = (first.width, first.height, first.data.len());
        pool.release(width, height, first.data);

        let second = Nv12Frame::from_captured_pooled(&hd, 2, &pool);
        assert_eq!(second.data.len(), length);
        assert_eq!(pool.allocated(), 1);
        assert_eq!(pool.reused(), 1);
        pool.release(second.width, second.height, second.data);

        let full_hd = CapturedImage {
            width: 1920,
            height: 1080,
            i420: synthetic(1920, 1080, false),
            preview: None,
        };
        let third = Nv12Frame::from_captured_pooled(&full_hd, 3, &pool);
        assert_eq!(pool.allocated(), 2, "a new size needs a new buffer");
        assert_eq!(pool.reused(), 1);
        pool.release(third.width, third.height, third.data);

        // 1920x1080 and 1440x1440 have the same NV12 byte length. The key
        // includes both dimensions, so they cannot share a buffer.
        let same_length = 1920 * 1080 + 2 * 960 * 540;
        assert_eq!(same_length, 1440 * 1440 + 2 * 720 * 720);
        let square = pool.acquire(1440, 1440, same_length);
        assert_eq!(pool.allocated(), 3);
        pool.release(1440, 1440, square);

        let fourth = Nv12Frame::from_captured_pooled(&hd, 4, &pool);
        assert_eq!(
            pool.allocated(),
            4,
            "the old 1280x720 buffer was invalidated by the resize"
        );
        assert_eq!(fourth.data.len(), length);
    }

    /// Conversion, allocation and the Media Foundation memcpy measured
    /// separately. The test only reports numbers; it makes no timing claim on
    /// hardware it did not run on.
    #[test]
    fn synthetic_nv12_measurements() {
        let iterations = 60u32;
        for (width, height) in [(1280, 720), (1920, 1080)] {
            let source = synthetic(width, height, false);
            let expected = reference_nv12(&source, width, height);
            let length = expected.len();
            assert_eq!(nv12_from_i420(&source, width, height), expected);

            let mut destination = vec![0u8; length];
            let scalar = Instant::now();
            for _ in 0..iterations {
                reference_nv12_into(&source, width, height, &mut destination);
                std::hint::black_box(&destination);
            }
            let scalar = scalar.elapsed().as_secs_f64() * 1000.0 / f64::from(iterations);
            let simd = Instant::now();
            for _ in 0..iterations {
                assert!(write_nv12(&source, width, height, &mut destination));
                std::hint::black_box(&destination);
            }
            let simd = simd.elapsed().as_secs_f64() * 1000.0 / f64::from(iterations);

            let allocation = Instant::now();
            for _ in 0..iterations {
                let buffer = vec![0u8; length];
                std::hint::black_box(&buffer);
            }
            let allocation = allocation.elapsed().as_secs_f64() * 1000.0 / f64::from(iterations);

            let pool = Nv12Pool::new(NV12_POOL_LIMIT);
            let pooled = Instant::now();
            for _ in 0..iterations {
                let buffer = pool.acquire(width, height, length);
                pool.release(width, height, buffer);
            }
            let pooled = pooled.elapsed().as_secs_f64() * 1000.0 / f64::from(iterations);

            let mut copied = vec![0u8; length];
            let copy = Instant::now();
            for _ in 0..iterations {
                // The same memcpy `input_sample` performs into the locked
                // Media Foundation buffer.
                unsafe {
                    std::ptr::copy_nonoverlapping(expected.as_ptr(), copied.as_mut_ptr(), length);
                }
                std::hint::black_box(&copied);
            }
            let copy = copy.elapsed().as_secs_f64() * 1000.0 / f64::from(iterations);

            eprintln!(
                "[nv12] {width}x{height}: scalar {scalar:.3} ms/frame, simd {simd:.3} ms/frame, \
                 allocate {allocation:.3} ms/frame, pool {pooled:.3} ms/frame, \
                 mf-memcpy {copy:.3} ms/frame, pool alloc/reuse {}/{}",
                pool.allocated(),
                pool.reused()
            );
        }
    }

    #[test]
    fn write_nv12_rejects_mismatched_dimensions_and_pool_evicts_stale_sizes() {
        let small = synthetic(64, 64, false);
        let small_len = nv12_length(&small, 64, 64).unwrap();
        let mut small_buf = vec![0u8; small_len];
        assert!(write_nv12(&small, 64, 64, &mut small_buf));
        // Asking `write_nv12` to treat a 64x64 buffer as 128x64 or 64x128 must
        // fail cleanly before crossing the FFI boundary.
        let mut large_buf = vec![0u8; 128 * 64 * 3 / 2];
        assert!(!write_nv12(&small, 128, 64, &mut large_buf));
        assert!(!write_nv12(&small, 64, 128, &mut large_buf));

        // Pool release at a new resolution evicts full stale buffers first.
        let pool = Nv12Pool::new(2);
        let a1 = pool.acquire(64, 64, small_len);
        let a2 = pool.acquire(64, 64, small_len);
        pool.release(64, 64, a1);
        pool.release(64, 64, a2);
        let b1 = pool.acquire(128, 128, 128 * 128 * 3 / 2);
        pool.release(128, 128, b1);
        let reused = pool.acquire(128, 128, 128 * 128 * 3 / 2);
        assert_eq!(reused.len(), 128 * 128 * 3 / 2);
        assert_eq!(pool.reused(), 1);
    }
}
