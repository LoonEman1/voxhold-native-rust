//! Engine audio-route tests: a monitor attempt must start the plan mixer, not
//! the legacy exclude-self or device scope. No real device is opened.

use std::sync::{Arc, Mutex};

use super::*;
use crate::publisher::{Codec, PublishRequest, Quality};
use crate::screen_capture::{PreviewStore, ScreenSource, SourceKind};
use crate::system_audio::{
    AudioProducer, AudioScope, BLOCK_SAMPLES, CaptureScope,
    mix::{CaptureSource, CaptureSourceFactory, MultiSourceProducer, SourceOpenError},
    plan::{AudioSessionSnapshot, CapturePlan},
    timeline::{BlockClock, TimedBlock},
    wire::{AudioKind, AudioPlatform, AudioRoute, MonitorPlanProducer, open_route},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Call {
    Scope(CaptureScope),
    Monitor,
}

struct SilentSource;

impl CaptureSource for SilentSource {
    fn poll(&mut self, _now_frame: u64) -> Option<TimedBlock> {
        None
    }

    fn failure(&self) -> Option<String> {
        None
    }

    fn stop(&mut self) {}
}

struct SilentProducer;

impl AudioProducer for SilentProducer {
    fn next_block(&mut self) -> Option<Vec<i16>> {
        Some(vec![0; BLOCK_SAMPLES])
    }

    fn failure(&self) -> Option<String> {
        None
    }

    fn dropped(&self) -> u64 {
        0
    }
}

struct RecordingFactory {
    opened: Arc<Mutex<Vec<u32>>>,
}

impl CaptureSourceFactory for RecordingFactory {
    fn open(
        &mut self,
        root: u32,
        _clock: BlockClock,
        _session: Option<&AudioSessionSnapshot>,
    ) -> Result<Box<dyn CaptureSource>, SourceOpenError> {
        self.opened.lock().expect("open log").push(root);
        Ok(Box::new(SilentSource))
    }
}

struct PlanPlatform {
    calls: Arc<Mutex<Vec<Call>>>,
    opened: Arc<Mutex<Vec<u32>>>,
    plan: CapturePlan,
}

impl PlanPlatform {
    fn new() -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            opened: Arc::new(Mutex::new(Vec::new())),
            plan: CapturePlan {
                roots: vec![100, 200],
                ..CapturePlan::default()
            },
        }
    }
}

impl AudioPlatform for PlanPlatform {
    fn open_scope(&self, scope: CaptureScope) -> Result<Box<dyn AudioProducer>, String> {
        self.calls.lock().expect("calls").push(Call::Scope(scope));
        Ok(Box::new(SilentProducer))
    }

    fn open_monitor(&self) -> Result<MonitorPlanProducer, String> {
        self.calls.lock().expect("calls").push(Call::Monitor);
        let producer = MultiSourceProducer::start_with(
            &self.plan,
            Box::new(RecordingFactory {
                opened: self.opened.clone(),
            }),
            BlockClock::new(0, 48_000),
            0,
        )
        .expect("the fake plan opens");
        Ok(MonitorPlanProducer {
            producer,
            plan: self.plan.clone(),
        })
    }
}

fn monitor_request() -> PublishRequest {
    PublishRequest {
        source: ScreenSource {
            id: 1,
            kind: SourceKind::Monitor,
            title: "Экран 1".into(),
            display_id: -1,
            width: 1920,
            height: 1080,
            monitor: None,
        },
        quality: Quality::default(),
        codec: Codec::Vp8,
        audio: true,
        audio_scope: AudioScope::EverythingExceptSelf,
        encoder: Default::default(),
    }
}

/// The production audio selection with only the platform boundary replaced.
/// The engine still runs its real `prepare_audio` and worker.
fn start_with_platform(
    request: PublishRequest,
    platform: &dyn AudioPlatform,
) -> Result<PublisherEngine, String> {
    let (audio, audio_scope) = super::prepare_audio(&request, platform)?;
    PublisherEngine::spawn(
        request,
        Vec::new(),
        "all".into(),
        Box::new(SyntheticProducer::new(1280, 720, false)),
        audio,
        audio_scope,
        Arc::new(PreviewStore::default()),
        true,
        None,
    )
}

#[test]
fn the_engine_starts_the_monitor_plan_kind_not_a_scope() {
    let platform = PlanPlatform::new();
    let engine =
        start_with_platform(monitor_request(), &platform).expect("the synthetic engine starts");

    assert!(engine.has_audio());
    let label = engine.audio_scope().expect("the monitor track is on air");
    assert!(label.contains("100, 200"), "{label}");
    assert!(!label.contains("Всё устройство"), "{label}");
    assert_eq!(*platform.calls.lock().expect("calls"), vec![Call::Monitor]);
    assert_eq!(*platform.opened.lock().expect("open log"), vec![100, 200]);
}

#[test]
fn opening_the_monitor_route_never_falls_back_to_a_device_scope() {
    let platform = PlanPlatform::new();
    let opened = open_route(AudioRoute::MonitorPlan, &platform).expect("the plan opens");
    assert!(matches!(opened.kind, AudioKind::MonitorPlan(_)));
    assert_eq!(*platform.calls.lock().expect("calls"), vec![Call::Monitor]);
    assert!(
        !platform
            .calls
            .lock()
            .expect("calls")
            .iter()
            .any(|call| matches!(call, Call::Scope(CaptureScope::Device))),
        "the monitor must never open the whole device"
    );
}

#[test]
fn a_device_scope_is_still_opened_only_when_explicitly_asked() {
    let platform = PlanPlatform::new();
    let opened = open_route(AudioRoute::Scope(CaptureScope::Device), &platform)
        .expect("the explicit device route opens");
    assert_eq!(opened.kind, AudioKind::Scope(CaptureScope::Device));
    assert_eq!(
        *platform.calls.lock().expect("calls"),
        vec![Call::Scope(CaptureScope::Device)]
    );
}
