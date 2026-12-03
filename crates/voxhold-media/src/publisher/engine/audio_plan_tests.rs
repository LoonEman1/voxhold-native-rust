//! Engine audio-route tests: a monitor attempt must start the plan mixer, not
//! the legacy exclude-self or device scope. No real device is opened.

use std::sync::{Arc, Mutex};

use super::*;
use crate::publisher::plan_audio_test_support::{
    Call, PlanPlatform, fixture_plan, monitor_request,
};
use crate::system_audio::{
    CaptureScope,
    wire::{AudioKind, AudioRoute, open_route},
};

#[test]
fn the_engine_starts_the_monitor_plan_kind_not_a_scope() {
    let platform = PlanPlatform::new(fixture_plan());
    let engine = PublisherEngine::start_synthetic_with_audio_platform(
        monitor_request(),
        (1280, 720),
        &platform,
    )
    .expect("the synthetic engine starts");

    assert!(engine.has_audio());
    let label = engine.audio_scope().expect("the monitor track is on air");
    assert!(label.contains("источников: 2"), "{label}");
    assert!(
        !label.contains("100"),
        "the plan label must not expose PIDs: {label}"
    );
    assert!(!label.contains("Всё устройство"), "{label}");
    assert_eq!(platform.calls(), vec![Call::Monitor]);
    assert_eq!(platform.opened(), vec![100, 200]);
}

#[test]
fn a_failed_monitor_open_never_falls_back_to_a_scope() {
    let platform = FailingMonitor::new();
    let error = match PublisherEngine::start_synthetic_with_audio_platform(
        monitor_request(),
        (1280, 720),
        &platform,
    ) {
        Ok(_) => panic!("an unconfirmed monitor plan must fail the attempt"),
        Err(error) => error,
    };
    assert!(error.contains("Происхождение звука"), "{error}");
    assert_eq!(platform.calls(), vec![Call::Monitor]);
    assert!(
        !platform
            .calls()
            .iter()
            .any(|call| matches!(call, Call::Scope(_))),
        "open_scope must not run after open_monitor failed"
    );
}

#[test]
fn opening_the_monitor_route_never_falls_back_to_a_device_scope() {
    let platform = PlanPlatform::new(fixture_plan());
    let opened = open_route(AudioRoute::MonitorPlan, &platform).expect("the plan opens");
    assert!(matches!(opened.kind, AudioKind::MonitorPlan(_)));
    assert_eq!(platform.calls(), vec![Call::Monitor]);
    assert!(
        !platform
            .calls()
            .iter()
            .any(|call| matches!(call, Call::Scope(CaptureScope::Device))),
        "the monitor must never open the whole device"
    );
}

#[test]
fn a_device_scope_is_still_opened_only_when_explicitly_asked() {
    let platform = PlanPlatform::new(fixture_plan());
    let opened = open_route(AudioRoute::Scope(CaptureScope::Device), &platform)
        .expect("the explicit device route opens");
    assert_eq!(opened.kind, AudioKind::Scope(CaptureScope::Device));
    assert_eq!(platform.calls(), vec![Call::Scope(CaptureScope::Device)]);
}

struct FailingMonitor {
    calls: Arc<Mutex<Vec<Call>>>,
}

impl FailingMonitor {
    fn new() -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().expect("calls").clone()
    }
}

impl crate::system_audio::wire::AudioPlatform for FailingMonitor {
    fn open_scope(
        &self,
        _scope: CaptureScope,
    ) -> Result<Box<dyn crate::system_audio::AudioProducer>, String> {
        panic!("open_scope must not run after open_monitor failed");
    }

    fn open_monitor(&self) -> Result<crate::system_audio::wire::MonitorPlanProducer, String> {
        self.calls.lock().expect("calls").push(Call::Monitor);
        Err("Происхождение звука процесса PID 100 не подтверждено. Показ без звука.".into())
    }
}
