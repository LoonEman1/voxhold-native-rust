use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use libwebrtc::{
    native::yuv_helper::{i420_to_argb, nv12_to_argb},
    video_frame::{BoxVideoFrame, I420Buffer, NV12Buffer, VideoBuffer},
    video_stream::native::NativeVideoStream,
    video_track::RtcVideoTrack,
};
use tokio::sync::watch;
use tokio_stream::StreamExt;

use crate::{Event, Events};

const MAX_SIDE: u32 = 4096;
const MAX_PIXELS: u64 = 4096 * 2304;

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
    /// Test-only: number of pictures actually scaled and converted. A skipped
    /// identity (same sequence and size, or no frame) does not count.
    #[cfg(test)]
    conversions: AtomicU64,
}

impl VideoStore {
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
        *self.latest.lock().unwrap() = Some(Arc::new(Frame { sequence, video }));
        true
    }

    pub fn clear(&self) {
        self.latest.lock().unwrap().take();
        self.scratch.lock().unwrap().take();
    }

    #[cfg(test)]
    pub fn read(&self, request: &mut VideoRead, output: &mut [u8]) -> isize {
        let Some(frame) = self.latest.lock().unwrap().clone() else {
            return 0;
        };
        self.convert_frame(&frame, request, output)
    }

    /// Single-lock read into a growable BGRA buffer, avoiding the duplicate
    /// mutex lock and size-probe pass when `output` starts empty after swap.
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
        if width == 0
            || height == 0
            || (request.sequence == frame.sequence
                && request.width == width
                && request.height == height)
        {
            return false;
        }
        let len = (width * height * 4) as usize;
        if output.len() < len {
            output.resize(len, 0);
        }
        let written = self.convert_frame(&frame, request, &mut output[..len]);
        if written > 0 {
            let written = written as usize;
            output.truncate(written);
            if output.capacity() > written.saturating_mul(4).max(256 * 1024) {
                output.shrink_to(written);
            }
            true
        } else {
            false
        }
    }

    fn convert_frame(&self, frame: &Frame, request: &mut VideoRead, output: &mut [u8]) -> isize {
        let source = &frame.video.buffer;
        let (width, height) = fit(
            source.width(),
            source.height(),
            request.viewport_width,
            request.viewport_height,
        );
        if width == 0
            || height == 0
            || (request.sequence == frame.sequence
                && request.width == width
                && request.height == height)
        {
            return 0;
        }
        let len = (width * height * 4) as usize;
        if output.len() < len {
            return -(len as isize);
        }

        if width == source.width() && height == source.height() {
            if let Some(nv12) = source.as_nv12() {
                bgra_nv12(nv12, output, width, height);
            } else if let Some(i420) = source.as_i420() {
                bgra(i420, output, width, height);
            } else {
                let converted = source.to_i420();
                bgra(&converted, output, width, height);
            }
        } else if let Some(nv12) = source.as_nv12() {
            let mut scratch = self.nv12_scratch.lock().unwrap();
            scratch.prepare(width, height);
            if !scale_nv12(nv12, &mut scratch) {
                return 0;
            }
            nv12_to_argb(
                &scratch.y,
                scratch.y_stride,
                &scratch.uv,
                scratch.uv_stride,
                output,
                width * 4,
                width as i32,
                height as i32,
            );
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
                return 0;
            }
            bgra(scaled, output, width, height);
        }
        // Count only a picture that really reached the output buffer: a
        // rejected read or a failed scale is not a conversion.
        #[cfg(test)]
        self.conversions.fetch_add(1, Ordering::Relaxed);
        request.sequence = frame.sequence;
        request.width = width;
        request.height = height;
        len as isize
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

fn bgra(source: &I420Buffer, output: &mut [u8], width: u32, height: u32) {
    let (y, u, v) = source.data();
    let (sy, su, sv) = source.strides();
    // libyuv names its fourcc in register order. On little-endian Windows
    // `I420ToARGB` writes B,G,R,A bytes, exactly the BGRA surface GPUI uploads,
    // so the UI no longer swaps every pixel. Rows are written top to bottom and
    // the picture keeps the source orientation.
    i420_to_argb(
        y,
        sy,
        u,
        su,
        v,
        sv,
        output,
        width * 4,
        width as i32,
        height as i32,
    );
}

fn bgra_nv12(source: &NV12Buffer, output: &mut [u8], width: u32, height: u32) {
    let (y, uv) = source.data();
    let (sy, suv) = source.strides();
    nv12_to_argb(
        y,
        sy,
        uv,
        suv,
        output,
        width * 4,
        width as i32,
        height as i32,
    );
}

unsafe extern "C" {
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
    while tracks.changed().await.is_ok() {
        'current: loop {
            let Some(track) = tracks.borrow_and_update().clone() else {
                break;
            };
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
                    frame = stream.next() => {
                        let Some(frame) = frame else { break 'current };
                        if frames.publish(frame) {
                            events.push(Event::Frame);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fill an I420 frame with two known BT.601 limited-range colours, top and
    /// bottom, so a channel swap or a vertical flip is visible in the bytes.
    fn synthetic(width: u32, height: u32, top: (u8, u8, u8), bottom: (u8, u8, u8)) -> I420Buffer {
        let mut buffer = I420Buffer::new(width, height);
        let (sy, su, sv) = buffer.strides();
        let (y, u, v) = buffer.data_mut();
        for row in 0..height as usize {
            let colour = if row < height as usize / 2 {
                top
            } else {
                bottom
            };
            for column in 0..width as usize {
                y[row * sy as usize + column] = colour.0;
            }
        }
        let chroma_height = height.div_ceil(2) as usize;
        let chroma_width = width.div_ceil(2) as usize;
        for row in 0..chroma_height {
            let colour = if row < chroma_height / 2 { top } else { bottom };
            for column in 0..chroma_width {
                u[row * su as usize + column] = colour.1;
                v[row * sv as usize + column] = colour.2;
            }
        }
        buffer
    }

    /// BT.601 limited-range primaries.
    const RED: (u8, u8, u8) = (81, 90, 240);
    const BLUE: (u8, u8, u8) = (41, 240, 110);

    #[test]
    fn fitted_picture_respects_source_and_viewport() {
        assert_eq!(fit(1920, 1080, 360, 200), (355, 200));
        assert_eq!(fit(480, 640, 1920, 1080), (480, 640));
        assert_eq!(fit(480, 640, 0, 0), (0, 0));
    }

    #[test]
    fn libyuv_scales_into_reusable_bgra_output() {
        let source = I420Buffer::new_black(64, 32);
        let mut target = I420Buffer::new(24, 12);
        assert!(scale_i420(&source, &mut target));
        let mut bytes = [0; 24 * 12 * 4];
        bgra(&target, &mut bytes, 24, 12);
        assert_eq!(&bytes[..4], &[0, 0, 0, 255]);
    }

    #[test]
    fn known_colours_keep_channel_order_and_orientation() {
        // 4x4: the top half is red, the bottom half blue. The output is the
        // BGRA surface GPUI uploads, so red must be `[0, 0, 255, 255]`.
        let source = synthetic(4, 4, RED, BLUE);
        let mut bytes = [0; 4 * 4 * 4];
        bgra(&source, &mut bytes, 4, 4);
        let pixel = |x: usize, y: usize| {
            let at = (y * 4 + x) * 4;
            [bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]
        };
        let red = pixel(0, 0);
        assert!(
            red[0] < 4 && red[1] < 4,
            "top row has no blue/green: {red:?}"
        );
        assert!(red[2] > 250, "top row is red in the BGRA red byte: {red:?}");
        assert_eq!(red[3], 255);
        let blue = pixel(0, 3);
        assert!(
            blue[2] < 4 && blue[1] < 4,
            "bottom row has no red/green: {blue:?}"
        );
        assert!(
            blue[0] > 250,
            "bottom row is blue in the BGRA blue byte: {blue:?}"
        );
        assert_eq!(blue[3], 255);
        assert_eq!(pixel(3, 0), red);
    }

    #[test]
    fn scaling_stretches_without_flipping_or_swapping_colours() {
        let source = synthetic(8, 4, RED, BLUE);
        let mut target = I420Buffer::new(24, 24);
        assert!(scale_i420(&source, &mut target));
        let mut bytes = [0; 24 * 24 * 4];
        bgra(&target, &mut bytes, 24, 24);
        let pixel = |x: usize, y: usize| {
            let at = (y * 24 + x) * 4;
            [bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]
        };
        // Stretch keeps the top row red and the bottom row blue at every x.
        for x in [0, 11, 23] {
            assert!(pixel(x, 1)[2] > 250, "red at x={x}: {:?}", pixel(x, 1));
            assert!(pixel(x, 1)[0] < 4);
            assert!(pixel(x, 22)[0] > 250, "blue at x={x}: {:?}", pixel(x, 22));
            assert!(pixel(x, 22)[2] < 4);
        }
    }

    #[test]
    fn reused_read_reports_the_same_frame_only_once() {
        let store = VideoStore::default();
        let frame = libwebrtc::video_frame::VideoFrame::new(
            libwebrtc::video_frame::VideoRotation::VideoRotation0,
            Box::new(synthetic(8, 8, RED, BLUE)) as Box<dyn VideoBuffer>,
        );
        assert!(store.publish(frame));
        let mut request = VideoRead {
            viewport_width: 8,
            viewport_height: 8,
            ..VideoRead::default()
        };
        let mut output = vec![0; 8 * 8 * 4];
        assert_eq!(store.read(&mut request, &mut output), 8 * 8 * 4);
        assert!(output[2] > 250 && output[0] < 4);
        assert_eq!(store.read(&mut request, &mut output), 0);
    }

    #[test]
    fn a_rejected_read_is_not_a_conversion() {
        let store = VideoStore::default();
        assert!(store.publish_i420(I420Buffer::new_black(320, 180)));
        let mut request = VideoRead {
            viewport_width: 160,
            viewport_height: 90,
            ..VideoRead::default()
        };
        // A surface one pixel row short cannot receive the fitted picture: the
        // read is refused with the required length and nothing is converted.
        let len = (160 * 90 * 4) as isize;
        let mut short = vec![0; len as usize - 4];
        assert_eq!(store.read(&mut request, &mut short), -len);
        assert_eq!(
            store.conversions(),
            0,
            "a rejected read is not a conversion"
        );
        assert_eq!(
            (request.width, request.height),
            (0, 0),
            "no frame was claimed"
        );
        // The same picture in a surface of the right size is converted once,
        // and only then does the counter move.
        let mut output = vec![0; len as usize];
        assert_eq!(store.read(&mut request, &mut output), len);
        assert_eq!(store.conversions(), 1);
    }

    #[test]
    fn a_viewport_change_re_reads_the_static_frame_at_the_fitted_size() {
        let store = VideoStore::default();
        assert!(store.publish_i420(I420Buffer::new_black(320, 180)));
        let mut request = VideoRead {
            viewport_width: 160,
            viewport_height: 90,
            ..VideoRead::default()
        };
        let mut output = vec![0; 160 * 90 * 4];
        assert_eq!(
            store.read(&mut request, &mut output),
            (160 * 90 * 4) as isize
        );
        // Fullscreen changes only the player surface: no new RTP frame is
        // stored, yet the same picture must be scaled to the new size.
        request.viewport_width = 320;
        request.viewport_height = 278;
        output.resize(320 * 180 * 4, 0);
        assert_eq!(
            store.read(&mut request, &mut output),
            (320 * 180 * 4) as isize
        );
        assert_eq!((request.width, request.height), fit(320, 180, 320, 278));
        // A second read at the same viewport and sequence is a no-op, so the
        // UI settles after the repaint instead of forcing another frame.
        assert_eq!(store.read(&mut request, &mut output), 0);
    }

    #[test]
    fn nv12_downscales_directly_via_nv12_scale_and_single_lock_read_into_vec() {
        let store = VideoStore::default();
        let mut nv12 = NV12Buffer::new(16, 8);
        let (sy, suv) = nv12.strides();
        let (y, uv) = nv12.data_mut();
        for row in 0..8usize {
            let luma = if row < 4 { RED.0 } else { BLUE.0 };
            for col in 0..16usize {
                y[row * sy as usize + col] = luma;
            }
        }
        for row in 0..4usize {
            let (u_val, v_val) = if row < 2 {
                (RED.1, RED.2)
            } else {
                (BLUE.1, BLUE.2)
            };
            for col in 0..8usize {
                uv[row * suv as usize + col * 2] = u_val;
                uv[row * suv as usize + col * 2 + 1] = v_val;
            }
        }
        assert!(store.publish(libwebrtc::video_frame::VideoFrame::new(
            libwebrtc::video_frame::VideoRotation::VideoRotation0,
            Box::new(nv12) as Box<dyn VideoBuffer>,
        )));

        let mut request = VideoRead {
            viewport_width: 8,
            viewport_height: 4,
            ..VideoRead::default()
        };
        let mut output = Vec::new();
        assert!(store.read_into_vec(&mut request, &mut output));
        assert_eq!((request.width, request.height), (8, 4));
        assert_eq!(output.len(), 8 * 4 * 4);
        assert_eq!(store.conversions(), 1);
        // Top row must stay red (`R > 250`, `B < 4`), bottom row blue (`B > 250`, `R < 4`).
        assert!(
            output[2] > 250 && output[0] < 4,
            "top red: {:?}",
            &output[..4]
        );
        let bottom = 3 * 8 * 4;
        assert!(
            output[bottom] > 250 && output[bottom + 2] < 4,
            "bottom blue: {:?}",
            &output[bottom..bottom + 4]
        );
        // Repeat with unchanged sequence and viewport does not re-convert.
        assert!(!store.read_into_vec(&mut request, &mut output));
        assert_eq!(store.conversions(), 1);
    }

    #[test]
    #[ignore = "micro-benchmark run explicitly with --ignored --nocapture"]
    fn bench_nv12_direct_scale_vs_legacy_i420_path() {
        use libwebrtc::video_frame::native::VideoFrameBufferExt;

        let mut src_nv12 = NV12Buffer::new(1920, 1080);
        let (_sy, _suv) = src_nv12.strides();
        let (y, uv) = src_nv12.data_mut();
        y.fill(81);
        for chunk in uv.chunks_exact_mut(2) {
            chunk[0] = 90;
            chunk[1] = 240;
        }

        let iters = 100usize;
        let dst_w = 1280u32;
        let dst_h = 720u32;
        let mut out_bgra = vec![0u8; (dst_w * dst_h * 4) as usize];

        // Legacy path: NV12 -> I420 (C++ alloc ~3.11 MB) + I420Scale + i420_to_argb
        let mut scaled_i420 = I420Buffer::new(dst_w, dst_h);
        let t0 = std::time::Instant::now();
        for _ in 0..iters {
            let tmp = src_nv12.to_i420();
            assert!(scale_i420(&tmp, &mut scaled_i420));
            bgra(&scaled_i420, &mut out_bgra, dst_w, dst_h);
        }
        let legacy_us = t0.elapsed().as_micros() / iters as u128;

        // New path: direct libyuv NV12Scale into reusable scratch + nv12_to_argb
        let mut nv12_scratch = Nv12Scratch::default();
        let t1 = std::time::Instant::now();
        for _ in 0..iters {
            nv12_scratch.prepare(dst_w, dst_h);
            assert!(scale_nv12(&src_nv12, &mut nv12_scratch));
            nv12_to_argb(
                &nv12_scratch.y,
                nv12_scratch.y_stride,
                &nv12_scratch.uv,
                nv12_scratch.uv_stride,
                &mut out_bgra,
                dst_w * 4,
                dst_w as i32,
                dst_h as i32,
            );
        }
        let direct_us = t1.elapsed().as_micros() / iters as u128;

        println!(
            "1080p->720p NV12->BGRA avg over {iters} iters: legacy={legacy_us} us/frame (~3.11 MB temp I420/frame), direct={direct_us} us/frame (0 B steady-state temp)"
        );
        assert!(direct_us > 0);
    }
}
