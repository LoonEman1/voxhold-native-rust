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
    let offscreen: HashSet<String> = ["https://other.example.com/".into()].into_iter().collect();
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
