//! Bounded media state for chat pictures, link previews and the image viewer,
//! ported from Go `internal/workspace/{image_cache,history_media,links,
//! image_viewer}.go`.
//!
//! The budgets keep the decoded working set stable across scroll passes: chat
//! thumbnails 16 MiB, link-preview images 4 MiB, at most 128 preview metadata
//! entries, three simultaneous thumbnail reads and a single viewer surface.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::RenderImage;
use voxhold_api::LinkPreview;

use crate::draft::ChatKey;

/// Go `thumbnailBudget`.
pub const THUMB_BUDGET: usize = 16 << 20;
/// Budget for decoded server thumbnails shared by every width bucket. The API
/// decodes `/thumbnail` with a 512 px edge limit (`attachment_thumbnail`), so
/// an 8-bit RGBA source is at most 1 MiB (512×512×4) and a 16-bit RGBA one up
/// to ~2 MiB. Accounting uses the real buffer length, so 24 MiB keeps about two
/// dozen 8-bit sources or roughly a dozen worst-case 16-bit ones; that is still
/// several screens of chat pictures, and it stays only 1.5× the variant budget
/// because one source replaces every bucket of the same attachment. It is
/// bounded, so a long scroll never grows without limit.
pub const THUMB_SOURCE_BUDGET: usize = 24 << 20;
/// Go `previewImageBudget`.
pub const PREVIEW_IMAGE: (u32, u32) = (192, 108);
pub const PREVIEW_IMAGE_BUDGET: usize = 4 << 20;
/// Go `thumbnailBucket`.
pub const THUMB_BUCKET: u32 = 16;
/// Go `thumbnailConcurrency`.
pub const THUMB_CONCURRENCY: usize = 3;
/// Attachment ids whose retry gate is kept. A long scroll through failing
/// pictures evicts the gate closest to expiry instead of growing the map; the
/// gates of the ids still on screen stay in place.
pub const THUMB_FAILURES: usize = 256;
/// Go `previewEntries`.
pub const PREVIEW_ENTRIES: usize = 128;
/// Upper bound on link-preview failure retry gates so off-screen entries
/// cannot accumulate across long sessions.
pub const PREVIEW_FAILURES: usize = 1024;
/// Attachment deletion markers kept until the access scope is invalidated.
/// Past this limit the oldest ids roll over instead of clearing every marker.
pub const PURGED_MARKERS: usize = 1024;
/// Go `imageViewer` limits. The content request enforces the 48 MiB compressed
/// cap; the viewer checks the edge and pixel limits before building a surface.
#[allow(dead_code)]
pub const VIEWER_MAX_BYTES: usize = 48 << 20;
pub const VIEWER_MAX_EDGE: u32 = 8192;
pub const VIEWER_MAX_PIXELS: u64 = 40_000_000;
/// Go `imageViewerArea`.
pub const VIEWER_AREA: f32 = 0.8;
/// A requested box closer than this to the displayed one is not rescaled, so a
/// one-pixel window drag does not rebuild the surface.
pub const VIEWER_SCALE_TOLERANCE: u32 = 16;

/// Go `bucketSize`: one-pixel resizes reuse the same decoded variant.
pub fn bucket(value: f32) -> u32 {
    let value = value.max(0.0) as u32;
    (((value + THUMB_BUCKET - 1) / THUMB_BUCKET) * THUMB_BUCKET).max(THUMB_BUCKET)
}

/// Draw key: one decoded variant per attachment and 16 px box. The server URL
/// only depends on the id, so this key never triggers a download of its own.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ThumbKey {
    pub id: String,
    pub width: u32,
    pub height: u32,
}

/// Download key: `/api/v1/attachments/{id}/thumbnail` ignores the requested
/// box, so one decoded source per attachment serves every draw key.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ThumbSourceKey(pub String);

impl ThumbKey {
    /// Go `thumbnailSlot`: the requested box is rounded to 16 px.
    pub fn new(id: &str, width: f32, height: f32) -> Self {
        Self {
            id: id.to_string(),
            width: bucket(width),
            height: bucket(height),
        }
    }
}

/// One metadata entry for a link card. `retry_at` gates a repeat request after
/// a failure so a broken link cannot turn into a request per frame.
#[derive(Clone, Debug, Default)]
pub struct PreviewEntry {
    pub meta: LinkPreview,
    pub retry_at: Option<Instant>,
    pub failed: bool,
}

impl PreviewEntry {
    #[allow(dead_code)] // mirrors Go's `retryAt.IsZero()` check
    pub fn is_success(&self) -> bool {
        !self.failed && self.retry_at.is_none()
    }
}

/// Byte-budgeted LRU for decoded pictures and decoded server sources. Evicted
/// GPU images are returned so the caller can release the texture with
/// `Window::drop_image`; a decoded source has no GPU surface and is simply
/// dropped.
pub struct ImageCache<K, V> {
    budget: usize,
    used: usize,
    clock: u64,
    entries: HashMap<K, (V, usize, u64)>,
}

impl<K: std::hash::Hash + Eq + Clone, V: Clone> ImageCache<K, V> {
    pub fn new(budget: usize) -> Self {
        Self {
            budget: budget.max(1),
            used: 0,
            clock: 0,
            entries: HashMap::new(),
        }
    }

    pub fn get(&mut self, key: &K) -> Option<V> {
        self.clock += 1;
        let clock = self.clock;
        let entry = self.entries.get_mut(key)?;
        entry.2 = clock;
        Some(entry.0.clone())
    }

    pub fn contains(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    pub fn put(&mut self, key: K, value: V, bytes: usize) -> Vec<V> {
        let mut evicted = Vec::new();
        if bytes == 0 || bytes > self.budget {
            return evicted;
        }
        self.clock += 1;
        if let Some((previous, size, clock)) = self.entries.get_mut(&key) {
            self.used = self.used.saturating_sub(*size).saturating_add(bytes);
            evicted.push(std::mem::replace(previous, value));
            *size = bytes;
            *clock = self.clock;
        } else {
            self.clock += 1;
            self.entries.insert(key, (value, bytes, self.clock));
            self.used += bytes;
        }
        self.trim(&mut evicted);
        evicted
    }

    fn trim(&mut self, evicted: &mut Vec<V>) {
        while self.used > self.budget && !self.entries.is_empty() {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, (_, _, clock))| *clock)
                .map(|(key, _)| key.clone());
            let Some(key) = oldest else { break };
            if let Some((image, size, _)) = self.entries.remove(&key) {
                self.used = self.used.saturating_sub(size);
                evicted.push(image);
            }
        }
    }

    pub fn remove(&mut self, key: &K) -> Option<V> {
        let (value, size, _) = self.entries.remove(key)?;
        self.used = self.used.saturating_sub(size);
        Some(value)
    }

    /// Remove every entry whose key matches, e.g. all thumbnails of one
    /// attachment. Returns the values for the caller to release.
    pub fn remove_matching(&mut self, mut matches: impl FnMut(&K) -> bool) -> Vec<V> {
        let keys: Vec<K> = self
            .entries
            .keys()
            .filter(|key| matches(key))
            .cloned()
            .collect();
        let mut removed = Vec::new();
        for key in keys {
            if let Some((image, size, _)) = self.entries.remove(&key) {
                self.used = self.used.saturating_sub(size);
                removed.push(image);
            }
        }
        removed
    }

    pub fn clear(&mut self) -> Vec<V> {
        self.used = 0;
        self.entries
            .drain()
            .map(|(_, (value, _, _))| value)
            .collect()
    }

    #[allow(dead_code)] // used by tests and by the soak diagnostics
    pub fn used_bytes(&self) -> usize {
        self.used
    }

    #[allow(dead_code)] // asserted by the O07 source-budget test
    pub fn budget(&self) -> usize {
        self.budget
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// The single image viewer instance, keyed like Go's `(message, attachment,
/// chat, access generation, open id)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewerKey {
    pub chat: ChatKey,
    pub access: u64,
    pub message_id: i64,
    pub attachment_id: String,
    pub open_id: u64,
}

pub struct Viewer {
    pub key: ViewerKey,
    pub loading: bool,
    pub error: String,
    pub image: Option<Arc<RenderImage>>,
    /// Decoded original kept in a single `Arc` to rescale the surface; the
    /// scaling pass borrows it instead of copying the pixels.
    pub source: Option<Arc<image::DynamicImage>>,
    /// Size in logical pixels of the current GPU surface.
    pub render_box: (u32, u32),
    /// Last geometry the window asked for. While `rescaling` it is the only
    /// size the single follow-up pass may use.
    pub target_box: (u32, u32),
    pub rescaling: bool,
    pub task: Option<gpui::Task<()>>,
    /// The single running rescale pass. Dropping it cancels the pass, so a
    /// closed or replaced viewer never leaves two resizes on one source.
    pub scale_task: Option<gpui::Task<()>>,
}

impl Viewer {
    pub fn new(key: ViewerKey) -> Self {
        Self {
            key,
            loading: true,
            error: String::new(),
            image: None,
            source: None,
            render_box: (0, 0),
            target_box: (0, 0),
            rescaling: false,
            task: None,
            scale_task: None,
        }
    }

    /// Whether two boxes are close enough that a rescale pass is wasted work.
    fn close(first: (u32, u32), second: (u32, u32)) -> bool {
        first.0.abs_diff(second.0) <= VIEWER_SCALE_TOLERANCE
            && first.1.abs_diff(second.1) <= VIEWER_SCALE_TOLERANCE
    }

    /// Remember the geometry the window wants and report the box a new
    /// background pass must produce. While a pass is running the request is
    /// only stored, so a window drag starts at most one follow-up pass for the
    /// newest geometry instead of one pass per resize event.
    pub fn request_scale(&mut self, target: (u32, u32)) -> Option<(u32, u32)> {
        self.target_box = target;
        if self.rescaling || self.source.is_none() || Self::close(target, self.render_box) {
            return None;
        }
        self.rescaling = true;
        Some(target)
    }

    /// Install the geometry of a finished pass. Returns the single follow-up
    /// target when the window asked for a newer size while that pass ran; an
    /// outdated pass is never allowed to schedule more than one successor.
    pub fn finish_scale(&mut self, completed: (u32, u32)) -> Option<(u32, u32)> {
        self.render_box = completed;
        self.rescaling = false;
        if self.source.is_none() || Self::close(self.target_box, completed) {
            return None;
        }
        self.rescaling = true;
        Some(self.target_box)
    }
}

pub struct Media {
    pub thumbs: ImageCache<ThumbKey, Arc<RenderImage>>,
    /// One decoded server thumbnail per attachment id; every width bucket is
    /// built from it locally instead of downloading the picture again.
    pub thumb_sources: ImageCache<ThumbSourceKey, Arc<image::DynamicImage>>,
    /// Ids with a `/thumbnail` request in flight, mapped to the token of the
    /// current load (`begin_thumb_load`). `THUMB_CONCURRENCY` counts these,
    /// never the draw keys.
    pub thumb_loads: HashMap<ThumbSourceKey, u64>,
    /// Monotonic token source for thumbnail downloads. `clear` deliberately
    /// leaves it alone, so an answer from a load started before an access
    /// reset can never match the marker of a newer load of the same id.
    thumb_request_seq: u64,
    /// Variants a frame asked for while their id was still downloading. They
    /// are dropped from the waiting set when the source arrives and are built
    /// by the redraw, so a splitter drag cannot queue one task per bucket.
    pub thumb_waiting: HashSet<ThumbKey>,
    /// Variants whose local resize is running right now.
    pub thumb_building: HashMap<ThumbKey, u64>,
    /// `(retry at, already failed once)` per attachment id; a repeated failure
    /// doubles the gate, so every bucket shares one retry decision.
    pub thumb_failures: HashMap<ThumbSourceKey, (Instant, bool)>,
    pub previews: HashMap<String, PreviewEntry>,
    pub preview_order: VecDeque<String>,
    pub preview_images: ImageCache<String, Arc<RenderImage>>,
    pub preview_pending: HashMap<String, uuid::Uuid>,
    pub preview_failures: HashMap<String, (Instant, bool)>,
    pub viewer: Option<Viewer>,
    pub viewer_seq: u64,
    /// Attachment ids the server removed; a late thumbnail must not reappear.
    pub purged: HashSet<String>,
    /// Insertion order of `purged`, so a full set evicts only the oldest id.
    purged_order: VecDeque<String>,
}

impl Default for Media {
    fn default() -> Self {
        Self {
            thumbs: ImageCache::new(THUMB_BUDGET),
            thumb_sources: ImageCache::new(THUMB_SOURCE_BUDGET),
            thumb_loads: HashMap::new(),
            thumb_request_seq: 0,
            thumb_waiting: HashSet::new(),
            thumb_building: HashMap::new(),
            thumb_failures: HashMap::new(),
            previews: HashMap::new(),
            preview_order: VecDeque::new(),
            preview_images: ImageCache::new(PREVIEW_IMAGE_BUDGET),
            preview_pending: HashMap::new(),
            preview_failures: HashMap::new(),
            viewer: None,
            viewer_seq: 0,
            purged: HashSet::new(),
            purged_order: VecDeque::new(),
        }
    }
}

impl Media {
    /// Drop every private picture when the access scope changes. Returns the
    /// GPU images the caller must release.
    pub fn clear(&mut self) -> Vec<Arc<RenderImage>> {
        let mut images = self.thumbs.clear();
        images.extend(self.preview_images.clear());
        if let Some(viewer) = self.viewer.take() {
            if let Some(image) = viewer.image {
                images.push(image);
            }
        }
        // Sources have no GPU surface; dropping the decoded pixels is enough.
        drop(self.thumb_sources.clear());
        self.thumb_loads.clear();
        self.thumb_waiting.clear();
        self.thumb_building.clear();
        self.thumb_failures.clear();
        self.previews.clear();
        self.preview_order.clear();
        self.preview_pending.clear();
        self.preview_failures.clear();
        self.purged.clear();
        self.purged_order.clear();
        images
    }

    /// Go `thumbnailRetryDelay`: 15 s after `429`, 5 s otherwise, doubled after
    /// a second failure.
    /// The retry gate is keyed by attachment id: a failure seen for one width
    /// bucket blocks every other bucket of the same picture too.
    pub fn thumb_retry(&mut self, id: &str, status: Option<u16>) {
        let key = ThumbSourceKey(id.to_string());
        let doubled = self
            .thumb_failures
            .get(&key)
            .is_some_and(|(_, doubled)| *doubled);
        let delay = retry_delay(status, doubled);
        if !self.thumb_failures.contains_key(&key) && self.thumb_failures.len() >= THUMB_FAILURES {
            self.evict_thumb_failure();
        }
        self.thumb_failures
            .insert(key, (Instant::now() + delay, true));
    }

    /// Keep the retry map bounded. The gate closest to expiry leaves first (an
    /// already expired one when present), so the ids that are still current
    /// keep their retry decision; only the evicted id may be requested again.
    fn evict_thumb_failure(&mut self) {
        let oldest = self
            .thumb_failures
            .iter()
            .min_by_key(|(_, (until, _))| *until)
            .map(|(key, _)| key.clone());
        if let Some(key) = oldest {
            self.thumb_failures.remove(&key);
        }
    }

    /// Mark one attachment download as started and return its token. The
    /// caller has already checked that no load of this id is running and that
    /// a concurrency slot is free, so this only advances the token and records
    /// the marker.
    pub fn begin_thumb_load(&mut self, key: &ThumbKey) -> u64 {
        let token = self.next_thumb_request();
        self.thumb_loads
            .insert(ThumbSourceKey(key.id.clone()), token);
        token
    }

    /// Retire a finished download. The in-flight marker and every waiting
    /// bucket of the id are cleared only while `token` is still the current
    /// load. A superseded load leaves the newer markers untouched and must
    /// discard its payload.
    pub fn finish_thumb_load(&mut self, id: &str, token: u64) -> bool {
        let key = ThumbSourceKey(id.to_string());
        if self.thumb_loads.get(&key).copied() != Some(token) {
            return false;
        }
        self.thumb_loads.remove(&key);
        self.thumb_waiting.retain(|key| key.id != id);
        true
    }

    pub fn begin_thumb_build(&mut self, key: &ThumbKey) -> u64 {
        let token = self.next_thumb_request();
        self.thumb_building.insert(key.clone(), token);
        token
    }

    pub fn finish_thumb_build(&mut self, key: &ThumbKey, token: u64) -> bool {
        if self.thumb_building.get(key).copied() != Some(token) {
            return false;
        }
        self.thumb_building.remove(key);
        true
    }

    fn next_thumb_request(&mut self) -> u64 {
        self.thumb_request_seq = self.thumb_request_seq.wrapping_add(1);
        self.thumb_request_seq
    }

    pub fn thumb_ready(&mut self, key: &ThumbKey) -> bool {
        self.thumbs.contains(key)
    }

    /// Decoded server thumbnail for this id, touching its LRU position.
    pub fn thumb_source(&mut self, id: &str) -> Option<Arc<image::DynamicImage>> {
        self.thumb_sources.get(&ThumbSourceKey(id.to_string()))
    }

    pub fn thumb_blocked(&self, id: &str, now: Instant) -> bool {
        self.thumb_failures
            .get(&ThumbSourceKey(id.to_string()))
            .is_some_and(|(until, _)| now < *until)
    }

    pub fn thumb_succeeded(&mut self, id: &str) {
        self.thumb_failures.remove(&ThumbSourceKey(id.to_string()));
    }

    /// Drop the decoded source, every variant, the in-flight markers and the
    /// retry state of one attachment. The flag reports whether a deletion
    /// marker had to be evicted, which makes any history or `/context` answer
    /// requested before it stale.
    pub fn remove_attachment(&mut self, id: &str) -> (Vec<Arc<RenderImage>>, bool) {
        let images = self.thumbs.remove_matching(|key| key.id == id);
        // Evicted sources carry no GPU surface; the last Arc drop releases the
        // decoded pixels, unless a local resize is still borrowing them.
        drop(self.thumb_sources.remove_matching(|key| key.0 == id));
        self.thumb_loads.remove(&ThumbSourceKey(id.to_string()));
        self.thumb_waiting.retain(|key| key.id != id);
        self.thumb_building.retain(|key, _| key.id != id);
        self.thumb_failures.remove(&ThumbSourceKey(id.to_string()));
        let evicted = self.remember_purged(id);
        (images, evicted)
    }

    pub fn is_purged(&self, id: &str) -> bool {
        self.purged.contains(id)
    }

    /// Confirm a deletion before the event pump can release the GPU images.
    /// The flag reports whether the oldest marker had to leave a full set.
    pub fn mark_purged(&mut self, id: &str) -> bool {
        self.remember_purged(id)
    }

    /// Keep the marker until the access scope changes; only the oldest id
    /// leaves a full set, so one late page cannot resurrect every attachment.
    fn remember_purged(&mut self, id: &str) -> bool {
        if !self.purged.insert(id.to_string()) {
            return false;
        }
        self.purged_order.push_back(id.to_string());
        let mut evicted = false;
        while self.purged.len() > PURGED_MARKERS {
            let Some(oldest) = self.purged_order.pop_front() else {
                break;
            };
            self.purged.remove(&oldest);
            evicted = true;
        }
        evicted
    }

    /// Go `loadPreview`: a reusable entry is a successful preview or a
    /// permanent `400` failure without a retry gate. An expired transient
    /// failure returns `None` so the caller can retry it.
    pub fn preview_entry(&self, href: &str) -> Option<PreviewEntry> {
        let entry = self.previews.get(href)?;
        if entry.retry_at.is_none() {
            Some(entry.clone())
        } else {
            None
        }
    }

    pub fn preview_blocked(&self, href: &str, now: Instant) -> bool {
        self.preview_failures
            .get(href)
            .is_some_and(|(until, _)| now < *until)
    }

    /// Shortest *future* retry gate among the visible link cards. An expired
    /// gate is not a wakeup: `request_preview` retries it on the current frame,
    /// and when every preview slot is busy the finishing request redraws. An
    /// expired entry for a link that scrolled away must never schedule a timer,
    /// otherwise every frame would wake itself at zero delay.
    pub fn next_preview_retry(&self, visible: &HashSet<String>, now: Instant) -> Option<Duration> {
        visible
            .iter()
            .filter_map(|href| self.preview_failures.get(href))
            .map(|(until, _)| until.saturating_duration_since(now))
            .filter(|delay| !delay.is_zero())
            .min()
    }

    /// Whether this link already failed permanently (`400`): it is kept but
    /// never requested again, exactly like Go keeps a entry with a zero gate.
    pub fn preview_permanent_failure(&self, href: &str) -> bool {
        self.previews
            .get(href)
            .is_some_and(|entry| entry.failed && entry.retry_at.is_none())
    }

    /// Store metadata, bounded to 128 entries with FIFO eviction like Go
    /// `previewOrder`. Returns an evicted preview picture for GPU release.
    pub fn put_preview(&mut self, href: &str, entry: PreviewEntry) -> Option<Arc<RenderImage>> {
        let mut released = None;
        if !self.previews.contains_key(href) {
            if self.previews.len() >= PREVIEW_ENTRIES {
                if let Some(oldest) = self.preview_order.pop_front() {
                    self.previews.remove(&oldest);
                    self.preview_failures.remove(&oldest);
                    released = self.preview_images.remove(&oldest);
                }
            }
            self.preview_order.push_back(href.to_string());
        }
        match &entry.retry_at {
            Some(until) => {
                if !self.preview_failures.contains_key(href)
                    && self.preview_failures.len() >= PREVIEW_FAILURES
                {
                    let now = Instant::now();
                    self.preview_failures.retain(|_, (gate, _)| *gate > now);
                    if self.preview_failures.len() >= PREVIEW_FAILURES {
                        if let Some(oldest) = self
                            .preview_failures
                            .iter()
                            .min_by_key(|(_, (gate, _))| *gate)
                            .map(|(k, _)| k.clone())
                        {
                            self.preview_failures.remove(&oldest);
                        }
                    }
                }
                self.preview_failures
                    .insert(href.to_string(), (*until, true));
            }
            None => {
                self.preview_failures.remove(href);
            }
        }
        self.previews.insert(href.to_string(), entry);
        released
    }

    /// Go `previewLabels`: site, title, description and host, with the host as
    /// the fallback for an empty site/title.
    pub fn preview_labels(href: &str, preview: &LinkPreview) -> [String; 4] {
        let host = url::Url::parse(href)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .unwrap_or_default();
        let site = if preview.site_name.is_empty() {
            host.clone()
        } else {
            preview.site_name.clone()
        };
        let title = if preview.title.is_empty() {
            host.clone()
        } else {
            preview.title.clone()
        };
        let site = if site == title || site == host {
            String::new()
        } else {
            site
        };
        let host = if host == title { String::new() } else { host };
        [site, title, preview.description.clone(), host]
    }
}

/// Go `thumbnailRetryDelay`.
pub fn retry_delay(status: Option<u16>, already_failed: bool) -> Duration {
    let base = if status == Some(429) {
        Duration::from_secs(15)
    } else {
        Duration::from_secs(5)
    };
    if already_failed {
        base * 2
    } else {
        base
    }
}

/// Go `loadPreview` retry gate: a `400` means the URL will never preview;
/// `429` waits 15 s, any other transient failure 5 s, doubled after a repeat.
pub fn preview_retry(status: Option<u16>, already_failed: bool) -> Option<Duration> {
    if status == Some(400) {
        return None;
    }
    let base = if status == Some(429) {
        Duration::from_secs(15)
    } else {
        Duration::from_secs(5)
    };
    Some(if already_failed { base * 2 } else { base })
}

/// Go viewer area: 80% of the window, never below 200×160.
pub fn viewer_area(viewport: (f32, f32)) -> (f32, f32) {
    (
        (viewport.0 * VIEWER_AREA).max(200.),
        (viewport.1 * VIEWER_AREA).max(160.),
    )
}

/// Scale the source down into the area, keeping the aspect ratio and never
/// enlarging it (Go `imageViewer.Draw`).
pub fn fit_size(source: (u32, u32), area: (f32, f32)) -> (u32, u32) {
    if source.0 == 0 || source.1 == 0 {
        return (1, 1);
    }
    let ratio = (area.0 / source.0 as f32)
        .min(area.1 / source.1 as f32)
        .min(1.0);
    (
        ((source.0 as f32 * ratio) as u32).max(1),
        ((source.1 as f32 * ratio) as u32).max(1),
    )
}

/// Bytes of an RGBA surface; exact for our decoded thumbnails.
#[allow(dead_code)] // referenced by the budget tests and the memory soak
pub fn rgba_bytes(width: u32, height: u32) -> usize {
    width as usize * height as usize * 4
}

/// Bytes held by a decoded server thumbnail. `DynamicImage` keeps one
/// contiguous buffer, so its length is the real decoded cost in any colour
/// layout (RGB, RGBA, 16-bit) and not an RGBA estimate.
pub fn source_bytes(image: &image::DynamicImage) -> usize {
    image.as_bytes().len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(width: u32, height: u32) -> Arc<RenderImage> {
        let frame = image::Frame::new(image::RgbaImage::new(width, height));
        Arc::new(RenderImage::new(smallvec::smallvec![frame]))
    }

    #[test]
    fn thumbnail_keys_round_to_sixteen_pixels() {
        assert_eq!(bucket(1.0), 16);
        assert_eq!(bucket(16.0), 16);
        assert_eq!(bucket(17.0), 32);
        let first = ThumbKey::new("a", 100.0, 60.0);
        let second = ThumbKey::new("a", 101.0, 61.0);
        assert_eq!((first.width, first.height), (112, 64));
        assert_eq!(first, second, "a one-pixel resize reuses the variant");
    }

    #[test]
    fn retry_gates_match_go() {
        assert_eq!(retry_delay(Some(429), false), Duration::from_secs(15));
        assert_eq!(retry_delay(Some(500), false), Duration::from_secs(5));
        assert_eq!(retry_delay(None, true), Duration::from_secs(10));
        assert_eq!(retry_delay(Some(429), true), Duration::from_secs(30));
        assert_eq!(preview_retry(Some(400), false), None);
        assert_eq!(preview_retry(Some(400), true), None);
        assert_eq!(
            preview_retry(Some(404), false),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            preview_retry(Some(500), true),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            preview_retry(Some(429), false),
            Some(Duration::from_secs(15))
        );
        assert_eq!(
            preview_retry(Some(429), true),
            Some(Duration::from_secs(30))
        );
    }

    #[test]
    fn only_future_gates_of_visible_previews_schedule_a_wakeup() {
        let mut media = Media::default();
        let now = Instant::now();
        let long = PreviewEntry {
            retry_at: Some(now + Duration::from_secs(10)),
            failed: true,
            ..Default::default()
        };
        let short = PreviewEntry {
            retry_at: Some(now + Duration::from_secs(3)),
            failed: true,
            ..Default::default()
        };
        media.put_preview("https://long.example.com/", long);
        media.put_preview("https://short.example.com/", short);
        let visible: HashSet<String> = ["https://long.example.com/".into()].into_iter().collect();
        let delay = media.next_preview_retry(&visible, now).expect("a gate");
        assert!(delay <= Duration::from_secs(10));
        assert!(delay > Duration::from_secs(9));

        let visible: HashSet<String> = [
            "https://long.example.com/".into(),
            "https://short.example.com/".into(),
        ]
        .into_iter()
        .collect();
        let delay = media.next_preview_retry(&visible, now).expect("a gate");
        assert!(delay <= Duration::from_secs(3));
        assert!(delay > Duration::from_secs(2));

        // An expired entry for an off-screen card must not create a zero-delay
        // wakeup loop; only the visible links decide the timer.
        let past = PreviewEntry {
            retry_at: Some(now - Duration::from_secs(1)),
            failed: true,
            ..Default::default()
        };
        media.put_preview("https://past.example.com/", past);
        assert_eq!(media.next_preview_retry(&visible, now), Some(delay));
        let only_past: HashSet<String> = ["https://past.example.com/".into()].into_iter().collect();
        assert_eq!(media.next_preview_retry(&only_past, now), None);
        let offscreen: HashSet<String> =
            ["https://other.example.com/".into()].into_iter().collect();
        assert_eq!(media.next_preview_retry(&offscreen, now), None);
    }

    #[test]
    fn lru_evicts_by_byte_budget_and_returns_gpu_images() {
        let mut cache: ImageCache<i64, Arc<RenderImage>> = ImageCache::new(1000);
        let first = image(10, 10);
        assert!(cache.put(1, first, 400).is_empty());
        assert!(cache.put(2, image(10, 10), 400).is_empty());
        assert_eq!(cache.used_bytes(), 800);
        // Touch 1 so 2 becomes the oldest.
        assert!(cache.get(&1).is_some());
        let evicted = cache.put(3, image(10, 10), 400);
        assert_eq!(evicted.len(), 1, "one picture leaves the budget");
        assert_eq!(cache.used_bytes(), 800);
        assert!(cache.get(&2).is_none());
        assert!(cache.get(&1).is_some());
        let released = cache.clear();
        assert_eq!(released.len(), 2);
        assert_eq!(cache.used_bytes(), 0);
    }

    #[test]
    fn one_picture_larger_than_the_budget_is_not_cached() {
        let mut cache: ImageCache<i64, Arc<RenderImage>> = ImageCache::new(100);
        assert!(cache.put(1, image(10, 10), 400).is_empty());
        assert!(cache.get(&1).is_none());
    }

    #[test]
    fn preview_metadata_is_bounded() {
        let mut media = Media::default();
        for index in 0..(PREVIEW_ENTRIES + 5) {
            media.put_preview(
                &format!("https://site{index}.example.com/"),
                PreviewEntry::default(),
            );
        }
        assert_eq!(media.previews.len(), PREVIEW_ENTRIES);
        assert!(media.previews.contains_key("https://site5.example.com/"));
        assert!(!media.previews.contains_key("https://site0.example.com/"));
    }

    #[test]
    fn failing_preview_is_gated() {
        let mut media = Media::default();
        let entry = PreviewEntry {
            retry_at: Some(Instant::now() + Duration::from_secs(5)),
            failed: true,
            ..Default::default()
        };
        media.put_preview("https://broken.example.com/", entry);
        assert!(media.preview_blocked("https://broken.example.com/", Instant::now()));
        assert!(media.preview_entry("https://broken.example.com/").is_none());

        // Once the gate expires the entry is retried instead of being reused
        // forever; a permanent 400 stays cached without another request.
        let expired = PreviewEntry {
            retry_at: Some(Instant::now() - Duration::from_secs(1)),
            failed: true,
            ..Default::default()
        };
        media.put_preview("https://expired.example.com/", expired);
        assert!(!media.preview_blocked("https://expired.example.com/", Instant::now()));
        assert!(media
            .preview_entry("https://expired.example.com/")
            .is_none());

        let permanent = PreviewEntry {
            retry_at: None,
            failed: true,
            ..Default::default()
        };
        media.put_preview("https://gone.example.com/", permanent);
        assert!(media.preview_entry("https://gone.example.com/").is_some());
        assert!(media.preview_permanent_failure("https://gone.example.com/"));
    }

    #[test]
    fn viewer_geometry_uses_eighty_percent_and_keeps_the_ratio() {
        assert_eq!(viewer_area((1280., 900.)), (1024., 720.));
        assert_eq!(viewer_area((100., 100.)), (200., 160.));
        assert_eq!(fit_size((1000, 500), (1024., 720.)), (1000, 500));
        assert_eq!(fit_size((4000, 2000), (1024., 720.)), (1024, 512));
        assert_eq!(fit_size((100, 1000), (1024., 720.)), (72, 720));
        assert_eq!(fit_size((0, 0), (10., 10.)), (1, 1));
    }

    fn viewer_with_source(width: u32, height: u32) -> Viewer {
        let mut viewer = Viewer::new(ViewerKey {
            chat: ChatKey::channel(1, 7),
            access: 1,
            message_id: 5,
            attachment_id: "a".repeat(32),
            open_id: 1,
        });
        viewer.loading = false;
        viewer.source = Some(Arc::new(image::DynamicImage::ImageRgba8(
            image::RgbaImage::new(width, height),
        )));
        viewer.render_box = (width, height);
        viewer.target_box = (width, height);
        viewer
    }

    #[test]
    fn a_drag_queues_one_follow_up_pass_and_ends_on_the_last_geometry() {
        let mut viewer = viewer_with_source(1000, 750);
        let mut started = Vec::new();
        // The first resize starts a pass.
        started.extend(viewer.request_scale((800, 600)));
        assert!(viewer.rescaling);
        // The rest of the drag only updates the remembered geometry.
        for target in [(700, 525), (600, 450), (500, 375), (400, 300)] {
            assert_eq!(viewer.request_scale(target), None);
            assert!(viewer.rescaling, "the running pass is still the only one");
        }
        assert_eq!(started, vec![(800, 600)]);

        // The running pass finishes for the old box: exactly one follow-up for
        // the newest geometry, never one per resize event.
        let follow_up = viewer.finish_scale((800, 600));
        assert_eq!(follow_up, Some((400, 300)));
        assert_eq!(viewer.render_box, (800, 600));
        assert!(viewer.rescaling);
        assert!(viewer.request_scale((450, 340)).is_none());
        assert_eq!(viewer.finish_scale((400, 300)), Some((450, 340)));
        assert_eq!(viewer.finish_scale((450, 340)), None);
        assert!(!viewer.rescaling);
        assert_eq!(viewer.render_box, (450, 340), "the last geometry wins");
        assert_eq!(viewer.target_box, (450, 340));
    }

    #[test]
    fn a_one_pixel_drag_does_not_rebuild_the_surface() {
        let mut viewer = viewer_with_source(1000, 750);
        assert_eq!(viewer.request_scale((990, 742)), None);
        assert!(!viewer.rescaling);
        assert_eq!(viewer.request_scale((1016, 750)), None);
        assert!(!viewer.rescaling, "the 16 px tolerance still holds");
        assert_eq!(viewer.request_scale((1017, 766)), Some((1017, 766)));
        assert!(viewer.rescaling);
    }

    #[test]
    fn a_viewer_without_a_source_never_starts_a_pass() {
        let mut viewer = viewer_with_source(100, 100);
        viewer.source = None;
        assert_eq!(viewer.request_scale((10, 10)), None);
        assert!(!viewer.rescaling);
    }

    #[test]
    fn preview_labels_fall_back_to_the_host() {
        let preview = LinkPreview {
            site_name: String::new(),
            title: String::new(),
            description: "Описание".into(),
            ..Default::default()
        };
        let labels = Media::preview_labels("https://example.com/a", &preview);
        assert_eq!(labels[0], "");
        assert_eq!(labels[1], "example.com");
        assert_eq!(labels[2], "Описание");
        assert_eq!(labels[3], "");
    }

    #[test]
    fn preview_failures_are_evicted_with_previews() {
        let mut media = Media::default();
        let future = Instant::now() + Duration::from_secs(30);
        for index in 0..(PREVIEW_ENTRIES + 16) {
            let url = format!("https://example.com/{index}");
            media.put_preview(
                &url,
                PreviewEntry {
                    retry_at: Some(future),
                    failed: true,
                    ..Default::default()
                },
            );
        }
        assert!(media.preview_failures.len() <= PREVIEW_ENTRIES);
        assert!(!media.preview_failures.contains_key("https://example.com/0"));
        assert!(media
            .preview_failures
            .contains_key(&format!("https://example.com/{}", PREVIEW_ENTRIES + 15)));
    }
}
