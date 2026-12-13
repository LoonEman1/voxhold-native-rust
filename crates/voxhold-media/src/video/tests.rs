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
fn read_into_vec_matches_reference_for_i420_and_nv12_including_odd_dimensions() {
    use libwebrtc::native::yuv_helper::{i420_to_argb, nv12_to_argb};

    // Odd dimensions: 13x7 direct and 13x7 -> 7x3 scaled.
    let store = VideoStore::default();
    let i420 = synthetic(13, 7, RED, BLUE);
    let mut expected = vec![0u8; 13 * 7 * 4];
    let (y, u, v) = i420.data();
    let (sy, su, sv) = i420.strides();
    i420_to_argb(y, sy, u, su, v, sv, &mut expected, 13 * 4, 13, 7);

    assert!(store.publish_i420(i420));
    // Pre-fill spare capacity with non-zero sentinel bytes to prove the
    // zero-fill-free path writes every byte without relying on prior zeros.
    let mut output = vec![0xAAu8; 13 * 7 * 4];
    output.clear();
    let cap_before = output.capacity();
    let mut request = VideoRead {
        viewport_width: 13,
        viewport_height: 7,
        ..VideoRead::default()
    };
    assert!(store.read_into_vec(&mut request, &mut output));
    assert_eq!(output.capacity(), cap_before);
    assert_eq!(output, expected);

    // Odd NV12 (13x7 -> 13x7 and 13x7 -> 7x4).
    let mut nv12 = NV12Buffer::new(13, 7);
    let (nsy, nsuv) = nv12.strides();
    let (ny, nuv) = nv12.data_mut();
    for row in 0..7usize {
        let luma = if row < 3 { RED.0 } else { BLUE.0 };
        for col in 0..13usize {
            ny[row * nsy as usize + col] = luma;
        }
    }
    for row in 0..4usize {
        let (u_val, v_val) = if row < 2 {
            (RED.1, RED.2)
        } else {
            (BLUE.1, BLUE.2)
        };
        for col in 0..7usize {
            nuv[row * nsuv as usize + col * 2] = u_val;
            nuv[row * nsuv as usize + col * 2 + 1] = v_val;
        }
    }
    let mut nv12_expected = vec![0u8; 13 * 7 * 4];
    nv12_to_argb(ny, nsy, nuv, nsuv, &mut nv12_expected, 13 * 4, 13, 7);

    assert!(store.publish(libwebrtc::video_frame::VideoFrame::new(
        libwebrtc::video_frame::VideoRotation::VideoRotation0,
        Box::new(nv12) as Box<dyn VideoBuffer>,
    )));
    output.clear();
    assert!(store.read_into_vec(&mut request, &mut output));
    assert_eq!(output, nv12_expected);

    // Scaled odd NV12 (13x7 -> 7x4) fills nv12_scratch, then clear() drops it.
    request.viewport_width = 7;
    request.viewport_height = 4;
    assert!(store.read_into_vec(&mut request, &mut output));
    assert_eq!((request.width, request.height), (7, 3));
    assert_eq!(output.len(), 7 * 3 * 4);
    assert!(store.nv12_scratch.lock().unwrap().y.capacity() > 0);
    store.clear();
    assert_eq!(store.nv12_scratch.lock().unwrap().y.capacity(), 0);
    assert_eq!(store.nv12_scratch.lock().unwrap().uv.capacity(), 0);
    assert!(store.scratch.lock().unwrap().is_none());
    assert!(store.latest.lock().unwrap().is_none());
}

#[test]
fn read_into_vec_shrinks_oversized_capacity_and_pause_signal_notifies() {
    let store = VideoStore::default();
    assert!(store.publish_i420(synthetic(16, 16, RED, BLUE)));
    // Oversized buffer (> 256 KiB and > 4 * len) must shrink to `len`.
    let mut output = Vec::with_capacity(512 * 1024);
    let mut request = VideoRead {
        viewport_width: 16,
        viewport_height: 16,
        ..VideoRead::default()
    };
    assert!(store.read_into_vec(&mut request, &mut output));
    assert_eq!(output.len(), 16 * 16 * 4);
    assert_eq!(output.capacity(), 16 * 16 * 4);

    let mut rx = store.pause_signal().subscribe();
    assert!(!store.is_paused());
    assert!(!*rx.borrow_and_update());
    assert!(!store.set_paused(true));
    assert!(store.is_paused());
    assert!(rx.has_changed().unwrap());
    assert!(*rx.borrow_and_update());
    assert!(store.set_paused(false));
    assert!(!store.is_paused());
    assert!(!*rx.borrow_and_update());
}

#[test]
#[ignore = "micro-benchmark run explicitly with --ignored --nocapture"]
fn bench_nv12_direct_scale_vs_legacy_i420_path() {
    use libwebrtc::native::yuv_helper::nv12_to_argb;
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

#[test]
#[ignore = "micro-benchmark run explicitly with --ignored --nocapture"]
fn bench_read_into_vec_zero_fill_vs_uninit() {
    let store = VideoStore::default();
    let src = synthetic(1920, 1080, RED, BLUE);
    assert!(store.publish_i420(src));
    let len = 1920 * 1080 * 4;
    let iters = 120usize;

    let t0 = std::time::Instant::now();
    for i in 0..iters {
        let mut out = Vec::new();
        out.resize(len, 0);
        let mut req = VideoRead {
            viewport_width: 1920,
            viewport_height: 1080,
            ..VideoRead::default()
        };
        let _ = store.read(&mut req, &mut out);
        std::hint::black_box((i, out[0]));
    }
    let zero_fill_us = t0.elapsed().as_micros() / iters as u128;

    let t1 = std::time::Instant::now();
    for i in 0..iters {
        let mut out = Vec::new();
        let mut req = VideoRead {
            viewport_width: 1920,
            viewport_height: 1080,
            ..VideoRead::default()
        };
        assert!(store.read_into_vec(&mut req, &mut out));
        std::hint::black_box((i, out[0]));
    }
    let uninit_us = t1.elapsed().as_micros() / iters as u128;

    println!(
        "1080p fresh-Vec BGRA read avg over {iters} iters: resize(0)={zero_fill_us} us/frame, reserve+set_len={uninit_us} us/frame"
    );
    assert!(uninit_us > 0);
}
