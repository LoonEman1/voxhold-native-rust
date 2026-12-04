//! Shared fakes for the engine/preflight monitor-plan route tests.

use std::sync::{Arc, Mutex};

use crate::publisher::{Codec, PublishRequest, Quality};
use crate::screen_capture::{ScreenSource, SourceKind};
use crate::system_audio::{
    AudioProducer, AudioScope, BLOCK_SAMPLES, CaptureScope,
    mix::{CaptureSource, CaptureSourceFactory, MultiSourceProducer, SourceOpenError},
    plan::{AudioSessionSnapshot, CapturePlan, PlanNotice},
    timeline::{BlockClock, TimedBlock},
    wire::{AudioPlatform, MonitorPlanProducer},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Call {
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

pub(crate) struct PlanPlatform {
    calls: Arc<Mutex<Vec<Call>>>,
    opened: Arc<Mutex<Vec<u32>>>,
    plan: CapturePlan,
}

impl PlanPlatform {
    pub(crate) fn new(plan: CapturePlan) -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            opened: Arc::new(Mutex::new(Vec::new())),
            plan,
        }
    }

    pub(crate) fn calls(&self) -> Vec<Call> {
        self.calls.lock().expect("calls").clone()
    }

    pub(crate) fn opened(&self) -> Vec<u32> {
        self.opened.lock().expect("open log").clone()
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
            producer: Box::new(producer),
            plan: self.plan.clone(),
        })
    }
}

/// One fixture shared by the engine and preflight route tests.
pub(crate) fn fixture_plan() -> CapturePlan {
    CapturePlan {
        roots: vec![100, 200],
        excluded_roots: vec![300],
        notices: vec![PlanNotice::ExcludedReoutput { pid: 300 }],
    }
}

pub(crate) fn monitor_request() -> PublishRequest {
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
