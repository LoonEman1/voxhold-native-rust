//! Windows desktop capture for one screen-share attempt.
//!
//! The capture source is the desktop capturer that ships with the linked
//! WebRTC build (`libwebrtc::desktop_capturer`). A spike on this host proved
//! that it lists both monitors and windows and delivers real BGRA frames, so
//! no second capture stack is used.
//!
//! Layout of the module:
//! - [`list_sources`] enumerates monitors or top-level windows. Windows of this
//!   process are filtered out so the picker cannot offer a mirror of itself.
//! - [`ScreenCapture`] owns one capture thread per publishing attempt. The
//!   capturer is created on that thread; creation failures are reported back
//!   before `start` returns.
//! - the frame callback converts BGRA to I420 through libyuv (directly via
//!   `argb_to_i420` when the picture is not rescaled, or `ARGBScale` +
//!   `argb_to_i420` into a reusable scratch buffer when scaling; the raw frame
//!   is only valid during the callback) and stores only the newest image. A
//!   slower consumer drops frames instead of growing a queue. The local preview
//!   is a second, throttled copy that is only prepared while the on-air card
//!   asks for it ([`PreviewDemand`], [`PreviewThrottle`]); the published I420
//!   frame and its rate never depend on it.
//! - [`PreviewStore`] keeps one small BGRA picture for the local on-air card.
//!   It is bounded by [`MAX_PREVIEW_BYTES`] and never grows while idle.
//! - [`capture_thumbnail`] grabs one bounded BGRA picture for the picker grid.
//!   It creates its own capturer, resolves a monitor through its confirmed
//!   Windows identity in the fresh list and gives up after
//!   [`THUMBNAIL_TIMEOUT`]; it never queues more than one frame.
//!
//! The `libwebrtc 0.4.0` desktop capturer has no Windows system picker:
//! `DesktopCapturerOptions::set_sck_system_picker` is compiled only for macOS.
//! The picker therefore lists `get_source_list` itself and the local grid is
//! the only chooser on Windows.

#[cfg(test)]
use std::ops::Range;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;

use libwebrtc::{
    native::yuv_helper::{argb_to_i420, i420_to_argb},
    video_frame::{I420Buffer, VideoBuffer},
};
use tokio::sync::Notify;

mod preview_demand;
mod topology;
#[cfg(windows)]
pub(crate) mod wgc;

pub use preview_demand::{PREVIEW_INTERVAL, PreviewDemand, PreviewThrottle};

#[cfg_attr(not(windows), allow(unused_imports))]
pub(crate) use topology::{
    CapturerMonitor, ResolveError, confirm_prepared, confirmed_mapping, resolve_monitor,
};
pub use topology::{MonitorIdentity, MonitorRect};

/// The largest side of the local preview. The on-air card is a room tile.
pub const MAX_PREVIEW_WIDTH: u32 = 640;
/// Upper bound of one stored preview picture. A bigger picture is rejected.
pub const MAX_PREVIEW_BYTES: usize = 4 * 1024 * 1024;
/// The picker thumbnail is never wider than this. A 620 px dialog gives a
/// 286 px card, so 480 px still covers the card at 150% Windows scaling
/// without upscaling the source.
pub const MAX_THUMBNAIL_WIDTH: u32 = 480;
/// The picker thumbnail is also bounded vertically. Together with
/// [`MAX_THUMBNAIL_WIDTH`] this is the `480×270` request rectangle: a 21:9
/// source becomes 480×205, a 9:16 source 152×270, and neither is stretched.
pub const MAX_THUMBNAIL_HEIGHT: u32 = 270;
/// One thumbnail attempt gives up after this long without a frame. The whole
/// call is synchronous and meant for a background thread.
pub const THUMBNAIL_TIMEOUT: Duration = Duration::from_millis(900);
/// The same limits the viewer accepts; a captured frame is not bigger.
const MAX_CAPTURE_SIDE: u32 = 4096;

/// What kind of source is captured.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SourceKind {
    Monitor,
    Window,
}

impl SourceKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Monitor => "Мониторы",
            Self::Window => "Окна",
        }
    }
}

/// One entry of the picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenSource {
    /// Capturer id from the enumeration that produced this row. For a window
    /// this is its `HWND`; for a monitor it is only the current lookup key and
    /// may move to another display after a re-enumeration.
    pub id: u64,
    pub kind: SourceKind,
    pub title: String,
    /// `-1` when the pinned capturer does not report it (verified on this
    /// host: both monitor sources reported `-1`).
    pub display_id: i64,
    /// Best known size; `0` when the platform did not report one.
    pub width: u32,
    pub height: u32,
    /// Confirmed Windows display this monitor row names. `None` for a window
    /// (its `id` is the `HWND`) and for a monitor whose row could not be
    /// matched uniquely; such a monitor is never selectable.
    pub monitor: Option<MonitorIdentity>,
}

impl ScreenSource {
    /// Text of the picker row: title plus a size when one is known.
    pub fn describe(&self) -> String {
        if self.width > 0 && self.height > 0 {
            format!("{} · {}×{}", self.title, self.width, self.height)
        } else {
            self.title.clone()
        }
    }

    /// The identity the picker binds to: a monitor surface or a window
    /// `HWND`. The numeric capturer id is never an identity by itself.
    pub fn identity(&self) -> Option<SourceIdentity> {
        match self.kind {
            SourceKind::Monitor => self.monitor.clone().map(SourceIdentity::Monitor),
            SourceKind::Window => Some(SourceIdentity::Window(self.id)),
        }
    }

    /// Key of the painted card and its focus handle. A monitor keeps the key
    /// across a capturer reorder; a window keys on its `HWND`.
    pub fn focus_key(&self) -> u64 {
        match (&self.monitor, self.kind) {
            (Some(monitor), SourceKind::Monitor) => monitor.focus_key(),
            _ => self.id,
        }
    }

    /// The enumeration key of this row. Used for the current list lookup and
    /// the keyboard action, not for the publication request.
    pub fn source_id(&self) -> SourceId {
        SourceId {
            kind: self.kind,
            id: self.id,
        }
    }
}

/// Stable identity of a capture source for the whole picker lifetime.
///
/// A window is its `HWND`. A monitor is the Windows display identity, so a
/// capturer reorder still resolves to the same screen and a reused capturer
/// number resolves to nothing.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SourceIdentity {
    Monitor(MonitorIdentity),
    Window(u64),
}

/// Current enumeration key of one picker row.
///
/// A window id is its `HWND`, a durable identity. A monitor id is only the
/// capturer's number in one list and may move to another display after a
/// re-enumeration, so selection and the publish request bind to [`SourceId`]
/// plus [`SourceIdentity`]. The id is used for the painted element and the
/// current-list lookup.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SourceId {
    pub kind: SourceKind,
    pub id: u64,
}

impl std::fmt::Debug for SourceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self.kind {
            SourceKind::Monitor => "monitor",
            SourceKind::Window => "window",
        };
        write!(f, "{kind}:{}", self.id)
    }
}

/// One monitor as Windows enumerates it (the device name is the durable part).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) type MonitorDescriptor = MonitorIdentity;

/// Enumerate monitors or windows for the picker.
///
/// The list is read on a worker thread, not on the UI thread. An empty list is
/// a valid answer (a locked-down session can hide every window); a missing
/// capturer is an explicit error, never a silent empty success.
pub fn list_sources(kind: SourceKind) -> Result<Vec<ScreenSource>, &'static str> {
    #[cfg(windows)]
    {
        windows::list_sources(kind)
    }
    #[cfg(not(windows))]
    {
        let _ = kind;
        Err("Захват экрана поддерживается только в Windows.")
    }
}

/// Capture one small BGRA thumbnail for the picker card of `source`.
///
/// A monitor row is resolved through its confirmed [`MonitorIdentity`], never
/// its number: the fresh list is mapped against the current Windows monitors
/// and only a unique match is captured. A missing display is
/// [`ThumbnailError::Missing`]; a reused number or an ambiguous list is
/// [`ThumbnailError::Changed`], never a neighbour. A window keeps its `HWND`.
/// The call is bounded by [`THUMBNAIL_TIMEOUT`], includes no cursor and is
/// safe to run on a background thread; it logs no title or picture content.
pub fn capture_thumbnail(
    source: &ScreenSource,
    max_width: u32,
) -> Result<PreviewFrame, ThumbnailError> {
    let max_width = max_width.clamp(2, MAX_THUMBNAIL_WIDTH);
    #[cfg(windows)]
    {
        windows::capture_thumbnail(source, max_width)
    }
    #[cfg(not(windows))]
    {
        let _ = (source, max_width);
        Err(ThumbnailError::Unavailable)
    }
}

/// Confirm that the selected display still matches the one the picker recorded
/// when the source was chosen.
///
/// The capturer is still addressed by a numeric id for the moment the capture
/// starts. If Windows reorders or replaces displays between the selection and
/// the first frame, that id can name another screen, so a prepared result is
/// discarded instead of published. Only the chosen surface is checked: another
/// monitor being plugged in or changing its work area does not invalidate the
/// preparation. A source without a confirmed monitor (a window) has nothing to
/// compare.
pub(crate) fn confirm_source_topology(source: &ScreenSource) -> Result<(), ResolveError> {
    let Some(selected) = source.monitor.as_ref() else {
        return Ok(());
    };
    #[cfg(windows)]
    {
        confirm_prepared(Some(selected), &windows::monitor_descriptors())
    }
    #[cfg(not(windows))]
    {
        let _ = selected;
        Ok(())
    }
}

/// Whether this build can capture the desktop at all. It does not prove that
/// the session has a monitor, so the picker still handles an empty list.
pub fn capability() -> Result<(), &'static str> {
    #[cfg(windows)]
    {
        if windows::capturer_available() {
            Ok(())
        } else {
            Err("Системный захват экрана недоступен.")
        }
    }
    #[cfg(not(windows))]
    {
        Err("Захват экрана поддерживается только в Windows.")
    }
}

/// Cached capability for the render path. The check creates a capturer, so it
/// must not run on every frame.
pub fn capability_cached() -> Result<(), &'static str> {
    static CACHE: std::sync::OnceLock<Result<(), &'static str>> = std::sync::OnceLock::new();
    *CACHE.get_or_init(capability)
}

/// A failure reported by the desktop capturer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureFailure {
    /// The source is temporarily unavailable (for example a locked desktop).
    Temporary,
    /// The source is gone (window closed, monitor unplugged).
    Permanent,
    /// The thread ended without an error (stop was requested).
    Ended,
}

impl CaptureFailure {
    pub fn message(self) -> &'static str {
        match self {
            Self::Temporary => "Захват экрана временно недоступен.",
            Self::Permanent => "Источник захвата закрыт или отключён.",
            Self::Ended => "Захват экрана остановлен.",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Temporary => "temporary",
            Self::Permanent => "permanent",
            Self::Ended => "ended",
        }
    }
}

/// Why one picker thumbnail could not be produced. The picker shows
/// [`Self::message`] on the card and never substitutes another source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThumbnailError {
    /// No desktop capturer exists in this build or session.
    Unavailable,
    /// The exact `kind + id` is missing from the capturer's current list: the
    /// window closed or the monitor was unplugged after the enumeration.
    Missing,
    /// The monitor identity cannot be confirmed in the fresh enumeration: the
    /// capturer number now names another display or the match is ambiguous.
    Changed,
    /// The source delivered no frame within [`THUMBNAIL_TIMEOUT`].
    Timeout,
}

impl ThumbnailError {
    pub fn message(self) -> &'static str {
        match self {
            Self::Unavailable => "Системный захват экрана недоступен.",
            Self::Missing => "Выбранный источник захвата больше недоступен.",
            Self::Changed => "Выбранный экран изменился. Обновите список и выберите экран снова.",
            Self::Timeout => "Предпросмотр источника не получен.",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::Missing => "missing",
            Self::Changed => "changed",
            Self::Timeout => "timeout",
        }
    }
}

/// One converted capture result.
pub struct CapturedImage {
    pub width: u32,
    pub height: u32,
    pub i420: I420Buffer,
    /// Small BGRA copy for the local preview.
    pub preview: Option<PreviewFrame>,
}

impl std::fmt::Debug for CapturedImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CapturedImage")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("preview", &self.preview.is_some())
            .finish()
    }
}

/// One BGRA picture of the local preview.
#[derive(Clone, Debug)]
pub struct PreviewFrame {
    pub width: u32,
    pub height: u32,
    /// BGRA bytes, row-major, `width * 4` stride.
    pub bgra: Vec<u8>,
}

/// Last-value slot between the capture thread and the publishing engine.
#[derive(Default)]
pub struct LatestImage {
    slot: Mutex<Option<CapturedImage>>,
    published: AtomicU64,
    dropped: AtomicU64,
}

impl LatestImage {
    /// Store a newer image. The previous one is discarded, which is the drop
    /// counter of a consumer that falls behind.
    pub fn publish(&self, image: CapturedImage) {
        self.published.fetch_add(1, Ordering::Relaxed);
        let Ok(mut slot) = self.slot.lock() else {
            return;
        };
        if slot.replace(image).is_some() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn take(&self) -> Option<CapturedImage> {
        self.slot.lock().ok()?.take()
    }

    pub fn clear(&self) {
        if let Ok(mut slot) = self.slot.lock() {
            *slot = None;
        }
    }

    pub fn published(&self) -> u64 {
        self.published.load(Ordering::Relaxed)
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// Bounded store of the newest local preview picture for the on-air card.
#[derive(Default)]
pub struct PreviewStore {
    latest: Mutex<Option<PreviewFrame>>,
    published: AtomicU64,
    rejected: AtomicU64,
    /// Wake of the panel that owns this store. `None` for a store built by a
    /// test or by a publisher double without a UI.
    wake: Option<Arc<Notify>>,
}

impl PreviewStore {
    /// A store that wakes `wake` when it accepts a picture. The voice handle
    /// shares the panel's wake with the capture thread through this.
    pub fn with_wake(wake: Arc<Notify>) -> Self {
        Self {
            wake: Some(wake),
            ..Self::default()
        }
    }

    /// Replace the stored picture. A picture above the memory bound is
    /// rejected; the previous one stays until the next acceptable frame.
    pub fn publish(&self, frame: PreviewFrame) -> bool {
        let bytes = frame.bgra.len();
        let expected = frame.width as usize * frame.height as usize * 4;
        if frame.width == 0
            || frame.height == 0
            || bytes != expected
            || bytes > MAX_PREVIEW_BYTES
            || frame.width > MAX_PREVIEW_WIDTH
        {
            self.rejected.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let Ok(mut slot) = self.latest.lock() else {
            return false;
        };
        *slot = Some(frame);
        drop(slot);
        self.published.fetch_add(1, Ordering::Relaxed);
        // The card takes the picture only when the panel polls; the ready
        // preview is exactly one of the events that must wake it.
        if let Some(wake) = &self.wake {
            wake.notify_one();
        }
        true
    }

    /// Take the newest picture. Only one consumer (the panel) exists, so the
    /// slot is emptied and an idle UI costs no memory after the last read.
    pub fn take(&self) -> Option<PreviewFrame> {
        self.latest.lock().ok()?.take()
    }

    pub fn clear(&self) {
        if let Ok(mut slot) = self.latest.lock() {
            *slot = None;
        }
    }

    pub fn published(&self) -> u64 {
        self.published.load(Ordering::Relaxed)
    }

    pub fn rejected(&self) -> u64 {
        self.rejected.load(Ordering::Relaxed)
    }

    /// Bytes currently held by the slot.
    pub fn bytes(&self) -> usize {
        self.latest
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|frame| frame.bgra.len()))
            .unwrap_or(0)
    }
}

/// One capture thread. Dropping it stops and joins the thread.
pub struct ScreenCapture {
    stop: Arc<AtomicBool>,
    latest: Arc<LatestImage>,
    failure: Arc<Mutex<Option<CaptureFailure>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ScreenCapture {
    /// Start capturing `source` into `latest`.
    ///
    /// `target` is the selected quality box; the real picture keeps the source
    /// aspect ratio inside that box and is always even-sized for I420. `fps`
    /// paces the pull loop so a 30 FPS publication does not convert twice as
    /// many frames as it sends. `demand` decides whether a local preview is
    /// prepared at all; it never changes the published stream.
    pub fn start(
        source: ScreenSource,
        target: (u32, u32),
        fps: u32,
        latest: Arc<LatestImage>,
        demand: Arc<PreviewDemand>,
    ) -> Result<Self, &'static str> {
        capability()?;
        let stop = Arc::new(AtomicBool::new(false));
        let failure = Arc::new(Mutex::new(None));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), &'static str>>();

        let worker_stop = stop.clone();
        let worker_latest = latest.clone();
        let worker_failure = failure.clone();
        let thread = std::thread::Builder::new()
            .name("voxhold-screen-capture".into())
            .spawn(move || {
                #[cfg(windows)]
                windows::run(
                    source,
                    target,
                    fps,
                    worker_latest,
                    worker_stop,
                    worker_failure,
                    demand,
                    ready_tx,
                );
                #[cfg(not(windows))]
                {
                    let _ = (
                        &source,
                        target,
                        fps,
                        &worker_latest,
                        &worker_stop,
                        &worker_failure,
                        &demand,
                    );
                    let _ = ready_tx.send(Err("Захват экрана поддерживается только в Windows."));
                }
            })
            .map_err(|_| "Не удалось запустить поток захвата экрана.")?;

        match ready_rx.recv_timeout(std::time::Duration::from_secs(3)) {
            Ok(Ok(())) => Ok(Self {
                stop,
                latest,
                failure,
                thread: Some(thread),
            }),
            Ok(Err(message)) => {
                let _ = thread.join();
                Err(message)
            }
            Err(_) => {
                stop.store(true, Ordering::SeqCst);
                let _ = thread.join();
                Err("Захват экрана не запустился за 3 секунды.")
            }
        }
    }

    /// The slot the publishing engine reads. It is also the drop counter.
    pub fn latest(&self) -> &Arc<LatestImage> {
        &self.latest
    }

    pub fn failure(&self) -> Option<CaptureFailure> {
        self.failure.lock().ok().and_then(|failure| *failure)
    }

    /// Ask the thread to stop and wait a bounded time for it.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.latest.clear();
    }
}

impl Drop for ScreenCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Fit `(width, height)` into `(max_width, max_height)`, keeping the aspect
/// ratio, and round both sides down to even numbers for I420. A source that
/// already fits is never upscaled.
pub fn fit_even(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    let max_width = max_width.min(MAX_CAPTURE_SIDE).max(2);
    let max_height = max_height.min(MAX_CAPTURE_SIDE).max(2);
    if width == 0 || height == 0 {
        return (0, 0);
    }
    if width <= max_width && height <= max_height {
        return ((width & !1).max(2), (height & !1).max(2));
    }
    let (mut out_w, mut out_h) =
        if u64::from(max_width) * u64::from(height) <= u64::from(max_height) * u64::from(width) {
            (
                max_width,
                ((u64::from(max_width) * u64::from(height) / u64::from(width)) as u32).max(2),
            )
        } else {
            (
                ((u64::from(max_height) * u64::from(width) / u64::from(height)) as u32).max(2),
                max_height,
            )
        };
    out_w &= !1;
    out_h &= !1;
    (out_w.max(2), out_h.max(2))
}

/// Source box of every destination sample of one conversion.
#[cfg(test)]
struct ScaleBounds {
    boxes: Vec<(u32, u32)>,
    luma_x: Range<usize>,
    luma_y: Range<usize>,
    chroma_x: Range<usize>,
    chroma_y: Range<usize>,
}

#[cfg(test)]
impl ScaleBounds {
    /// `source` is `(width, height)`, `destination` is the even output size and
    /// `chroma` is its I420 chroma size.
    fn new(source: (u32, u32), destination: (u32, u32), chroma: (usize, usize)) -> Self {
        let (source_width, source_height) = source;
        let (out_w, out_h) = destination;
        let (chroma_width, chroma_height) = chroma;
        let columns = out_w as usize;
        let rows = out_h as usize;
        let luma_x = 0..columns;
        let luma_y = columns..columns + rows;
        let chroma_x = luma_y.end..luma_y.end + chroma_width;
        let chroma_y = chroma_x.end..chroma_x.end + chroma_height;
        let mut boxes = Vec::with_capacity(chroma_y.end);
        push_axis(&mut boxes, columns, 1, source_width, out_w);
        push_axis(&mut boxes, rows, 1, source_height, out_h);
        push_axis(&mut boxes, chroma_width, 2, source_width, out_w);
        push_axis(&mut boxes, chroma_height, 2, source_height, out_h);
        Self {
            boxes,
            luma_x,
            luma_y,
            chroma_x,
            chroma_y,
        }
    }

    fn luma_columns(&self) -> &[(u32, u32)] {
        &self.boxes[self.luma_x.clone()]
    }

    fn luma_rows(&self) -> &[(u32, u32)] {
        &self.boxes[self.luma_y.clone()]
    }

    fn chroma_columns(&self) -> &[(u32, u32)] {
        &self.boxes[self.chroma_x.clone()]
    }

    fn chroma_rows(&self) -> &[(u32, u32)] {
        &self.boxes[self.chroma_y.clone()]
    }
}

/// Append one axis of non-empty source boxes, never past `source`.
#[cfg(test)]
fn push_axis(boxes: &mut Vec<(u32, u32)>, count: usize, step: u64, source: u32, destination: u32) {
    let destination = u64::from(destination);
    for index in 0..count as u64 {
        let from = (index * step * u64::from(source) / destination) as u32;
        let to = (((index + 1) * step * u64::from(source) / destination) as u32)
            .max(from + 1)
            .min(source);
        boxes.push((from, to));
    }
}

unsafe extern "C" {
    fn ARGBScale(
        src_argb: *const u8,
        src_stride_argb: i32,
        src_width: i32,
        src_height: i32,
        dst_argb: *mut u8,
        dst_stride_argb: i32,
        dst_width: i32,
        dst_height: i32,
        filtering: i32,
    ) -> i32;
    fn I420Scale(
        src_y: *const u8,
        src_stride_y: i32,
        src_u: *const u8,
        src_stride_u: i32,
        src_v: *const u8,
        src_stride_v: i32,
        src_width: i32,
        src_height: i32,
        dst_y: *mut u8,
        dst_stride_y: i32,
        dst_u: *mut u8,
        dst_stride_u: i32,
        dst_v: *mut u8,
        dst_stride_v: i32,
        dst_width: i32,
        dst_height: i32,
        filtering: i32,
    ) -> i32;
}

const LIBYUV_FILTER_BILINEAR: i32 = 2;
const LIBYUV_FILTER_BOX: i32 = 3;

/// Validate a BGRA source slice and return `(width, height, stride)` as `i32`.
fn validate_bgra_source(
    bgra: &[u8],
    width: u32,
    height: u32,
    stride: u32,
) -> Option<(i32, i32, i32)> {
    let row_bytes = width.checked_mul(4)?;
    if width == 0 || height == 0 || stride < row_bytes {
        return None;
    }
    let required_src = (stride as usize).checked_mul(height as usize)?;
    if bgra.len() < required_src {
        return None;
    }
    Some((
        i32::try_from(width).ok()?,
        i32::try_from(height).ok()?,
        i32::try_from(stride).ok()?,
    ))
}

/// Convert a BGRA picture into `output`, reusing `scratch` when scaling.
///
/// `output` must be sized to the wanted picture. The source may have any
/// stride (including padding after every row) and odd sizes; the destination
/// is I420 and therefore always even. Returns `false` on an unusable input.
///
/// Both unchanged and scaled sizes run through libyuv SIMD (`argb_to_i420`,
/// preceded by `ARGBScale` with box filtering into `scratch` on size change).
pub fn convert_bgra_to_i420_with_scratch(
    bgra: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    output: &mut I420Buffer,
    scratch: &mut Vec<u8>,
) -> bool {
    let (out_w, out_h) = (output.width(), output.height());
    if out_w == 0 || out_h == 0 || out_w & 1 == 1 || out_h & 1 == 1 {
        return false;
    }
    let Some((src_w_i32, src_h_i32, src_stride_i32)) =
        validate_bgra_source(bgra, width, height, stride)
    else {
        return false;
    };
    let (Ok(out_w_i32), Ok(out_h_i32)) = (i32::try_from(out_w), i32::try_from(out_h)) else {
        return false;
    };
    let (src_bytes, src_bytes_stride) = if out_w == width && out_h == height {
        (bgra, stride)
    } else {
        let Some(dst_stride) = out_w.checked_mul(4) else {
            return false;
        };
        let Ok(dst_stride_i32) = i32::try_from(dst_stride) else {
            return false;
        };
        let Some(scratch_len) = (dst_stride as usize).checked_mul(out_h as usize) else {
            return false;
        };
        scratch.resize(scratch_len, 0);
        let rc = unsafe {
            ARGBScale(
                bgra.as_ptr(),
                src_stride_i32,
                src_w_i32,
                src_h_i32,
                scratch.as_mut_ptr(),
                dst_stride_i32,
                out_w_i32,
                out_h_i32,
                LIBYUV_FILTER_BOX,
            )
        };
        if rc != 0 {
            return false;
        }
        (&scratch[..scratch_len], dst_stride)
    };
    let (stride_y, stride_u, stride_v) = output.strides();
    let (data_y, data_u, data_v) = output.data_mut();
    argb_to_i420(
        src_bytes,
        src_bytes_stride,
        data_y,
        stride_y,
        data_u,
        stride_u,
        data_v,
        stride_v,
        out_w_i32,
        out_h_i32,
    );
    true
}

/// Convert a BGRA picture into `output`.
pub fn convert_bgra_to_i420(
    bgra: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    output: &mut I420Buffer,
) -> bool {
    let mut scratch = Vec::new();
    convert_bgra_to_i420_with_scratch(bgra, width, height, stride, output, &mut scratch)
}

/// SIMD BGRA preview built from an I420 picture, reusing `scratch` when scaling.
pub fn preview_from_i420_with_scratch(
    source: &I420Buffer,
    max_width: u32,
    scratch: &mut Option<I420Buffer>,
) -> Option<PreviewFrame> {
    let (width, height) = (source.width(), source.height());
    if width == 0 || height == 0 {
        return None;
    }
    let (out_w, out_h) = fit_even(width, height, max_width.max(2), u32::MAX / 4);
    if out_w == 0 || out_h == 0 {
        return None;
    }
    let dst_stride = out_w.checked_mul(4)?;
    let dst_len = (dst_stride as usize).checked_mul(out_h as usize)?;
    let (out_w_i32, out_h_i32) = (i32::try_from(out_w).ok()?, i32::try_from(out_h).ok()?);
    let plane_source = if out_w == width && out_h == height {
        source
    } else {
        let (src_w_i32, src_h_i32) = (i32::try_from(width).ok()?, i32::try_from(height).ok()?);
        if scratch
            .as_ref()
            .is_none_or(|buf| buf.width() != out_w || buf.height() != out_h)
        {
            *scratch = Some(I420Buffer::new(out_w, out_h));
        }
        let scaled = scratch.as_mut()?;
        let (sy, su, sv) = source.strides();
        let (dy, du, dv) = scaled.strides();
        let (src_y, src_u, src_v) = source.data();
        let (dst_y, dst_u, dst_v) = scaled.data_mut();
        let rc = unsafe {
            I420Scale(
                src_y.as_ptr(),
                sy as i32,
                src_u.as_ptr(),
                su as i32,
                src_v.as_ptr(),
                sv as i32,
                src_w_i32,
                src_h_i32,
                dst_y.as_mut_ptr(),
                dy as i32,
                dst_u.as_mut_ptr(),
                du as i32,
                dst_v.as_mut_ptr(),
                dv as i32,
                out_w_i32,
                out_h_i32,
                LIBYUV_FILTER_BILINEAR,
            )
        };
        if rc != 0 {
            return None;
        }
        &*scaled
    };
    let mut bgra = vec![0_u8; dst_len];
    let (sy, su, sv) = plane_source.strides();
    let (y, u, v) = plane_source.data();
    i420_to_argb(
        y, sy, u, su, v, sv, &mut bgra, dst_stride, out_w_i32, out_h_i32,
    );
    Some(PreviewFrame {
        width: out_w,
        height: out_h,
        bgra,
    })
}

/// SIMD BGRA preview built from an I420 picture.
pub fn preview_from_i420(source: &I420Buffer, max_width: u32) -> Option<PreviewFrame> {
    preview_from_i420_with_scratch(source, max_width, &mut None)
}

/// Downscale one BGRA desktop frame into a bounded preview using libyuv SIMD,
/// preserving the aspect ratio and never upscaling. The output is at most
/// `max_width` wide (clamped to [`MAX_THUMBNAIL_WIDTH`]) and at most
/// [`MAX_THUMBNAIL_HEIGHT`] high. The input may have row padding and the
/// result has no padding.
pub fn preview_from_bgra(
    bgra: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    max_width: u32,
) -> Option<PreviewFrame> {
    let (src_w_i32, src_h_i32, src_stride_i32) = validate_bgra_source(bgra, width, height, stride)?;
    let max_width = max_width.clamp(2, MAX_THUMBNAIL_WIDTH);
    let (out_w, out_h) = fit_even(width, height, max_width, MAX_THUMBNAIL_HEIGHT);
    if out_w == 0 || out_h == 0 {
        return None;
    }
    let dst_stride = out_w.checked_mul(4)?;
    let dst_len = (dst_stride as usize).checked_mul(out_h as usize)?;
    let (dst_w_i32, dst_h_i32, dst_stride_i32) = (
        i32::try_from(out_w).ok()?,
        i32::try_from(out_h).ok()?,
        i32::try_from(dst_stride).ok()?,
    );
    let mut preview = vec![0_u8; dst_len];
    let rc = unsafe {
        ARGBScale(
            bgra.as_ptr(),
            src_stride_i32,
            src_w_i32,
            src_h_i32,
            preview.as_mut_ptr(),
            dst_stride_i32,
            dst_w_i32,
            dst_h_i32,
            LIBYUV_FILTER_BOX,
        )
    };
    if rc != 0 {
        return None;
    }
    if preview.chunks_exact(4).any(|px| px[3] != 255) {
        for px in preview.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }
    Some(PreviewFrame {
        width: out_w,
        height: out_h,
        bgra: preview,
    })
}

#[cfg(windows)]
mod windows;

#[cfg(test)]
mod tests;
