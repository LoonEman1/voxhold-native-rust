//! Off-loop preflight of a live quality change.
//!
//! The live attempt is never stopped on the strength of the dialog alone. The
//! new capture and audio scope are opened in a temporary attempt on the
//! preparation thread, a bounded first frame is awaited and both devices are
//! released. Only a successful result hands the request to
//! [`Publisher::restart`], which performs the confirmed stop+start.
//!
//! The session loop only starts this work, observes one event per tick and
//! cancels it. A failure keeps the live stream in place and is shown as an
//! error without emitting `stream.stop`.

use std::{
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

use crate::{
    publisher::{
        Access, Outcome as PublisherOutcome, Phase, PublishRequest, Publisher, QualityOp,
        preflight::PreflightReport,
    },
    runtime::prep::{PrepBinding, PrepEvent, ScreenPrep, access_violation},
};

/// Upper bound of the whole preflight. Both device stages have their own
/// bounds; this one covers a driver call that never returns.
pub(super) const PREFLIGHT_BUDGET: Duration = Duration::from_secs(10);
pub(super) const PREFLIGHT_TIMEOUT_MESSAGE: &str =
    "Проверка новых настроек не завершилась за 10 секунд. Текущая трансляция не тронута.";

/// One bounded result of the preflight worker. A successful run only proves
/// that the new capture and scope opened; the picture itself is discarded.
pub(super) enum PreflightEvent {
    Ready,
    Failed(String),
    Timeout,
}

/// A preflight in flight. It reuses the task-7 preparation lifecycle: bounded
/// poll, cancellation token checked at every stage and an off-loop release of
/// a result nobody wants.
pub(super) struct PendingRestart {
    prep: ScreenPrep<PreflightReport>,
    op: QualityOp,
    request: PublishRequest,
}

impl PendingRestart {
    /// The test entry point: the same worker with an injected capture. The
    /// production closure opens a real capture and loopback.
    pub(super) fn start_with<F>(
        binding: PrepBinding,
        now: Instant,
        op: QualityOp,
        request: PublishRequest,
        launch: F,
    ) -> Result<Self, String>
    where
        F: FnOnce(&AtomicBool) -> Result<PreflightReport, String> + Send + 'static,
    {
        let prep = ScreenPrep::start(binding, now, PREFLIGHT_BUDGET, move |cancelled| {
            let report = launch(cancelled)?;
            Ok((report, false, None))
        })?;
        Ok(Self { prep, op, request })
    }

    pub(super) fn binding(&self) -> &PrepBinding {
        self.prep.binding()
    }

    pub(super) fn op(&self) -> QualityOp {
        self.op
    }

    pub(super) fn request(&self) -> &PublishRequest {
        &self.request
    }

    /// Abandon the preflight. The worker observes the token at its next stage
    /// boundary and drops a capture that was already opened.
    pub(super) fn cancel(&mut self) {
        self.prep.cancel();
    }

    pub(super) fn poll(&mut self, now: Instant) -> Option<PreflightEvent> {
        match self.prep.poll(now)? {
            PrepEvent::Ready { .. } => Some(PreflightEvent::Ready),
            PrepEvent::Failed(message) => Some(PreflightEvent::Failed(message)),
            PrepEvent::Timeout => Some(PreflightEvent::Timeout),
        }
    }
}

/// Cancel the preflight of `op` and keep the live attempt untouched. A cancel
/// of an older operation leaves the preflight of the newer one running, so a
/// late close of an old dialog can never abandon the current change.
pub(super) fn cancel_restart(
    pending: &mut Option<PendingRestart>,
    publisher: &mut Publisher,
    op: QualityOp,
) -> Vec<PublisherOutcome> {
    if pending.as_ref().is_none_or(|pending| pending.op() != op) {
        return Vec::new();
    }
    let Some(pending) = pending.take() else {
        return Vec::new();
    };
    // Dropping the pending preflight cancels its token and releases a result
    // nobody wants; the live engine is not stopped.
    drop(pending);
    publisher.preflight_cancelled(op, None)
}

/// Apply one preflight event to the live publisher.
///
/// A ready result commits the existing confirmed stop+start. A failure and a
/// timeout keep the attempt exactly where it is: `Live`, same capture, same
/// viewer, no `stream.stop`. A result of an older attempt or room is dropped.
pub(super) fn finish_preflight(
    publisher: &mut Publisher,
    binding: &PrepBinding,
    current: &PrepBinding,
    access: Access,
    event: PreflightEvent,
    op: QualityOp,
    request: PublishRequest,
    now: Instant,
) -> Vec<PublisherOutcome> {
    let current_attempt = binding.same_attempt(current)
        && publisher.sharing().attempt == binding.attempt
        && publisher.phase() == Phase::Live;
    match event {
        PreflightEvent::Ready => {
            if !current_attempt {
                return Vec::new();
            }
            if let Some(message) =
                access_violation(binding.access).or_else(|| access_violation(access))
            {
                // The gate that allowed the preflight is gone. The live stream
                // stays untouched; the server will decide about the old one.
                return publisher.preflight_failed(op, message);
            }
            publisher.restart(op, request, now)
        }
        PreflightEvent::Failed(message) => {
            if current_attempt {
                publisher.preflight_failed(op, &message)
            } else {
                Vec::new()
            }
        }
        PreflightEvent::Timeout => {
            if current_attempt {
                publisher.preflight_failed(op, PREFLIGHT_TIMEOUT_MESSAGE)
            } else {
                Vec::new()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::publisher::{
        Access, Codec, Connection, EngineEvent, Outcome as PublisherOutcome, Publisher, Quality,
        QualityOutcome,
    };
    use crate::screen_capture::{ScreenSource, SourceKind};
    use crate::system_audio::AudioScope;

    fn source() -> ScreenSource {
        ScreenSource {
            id: 1,
            kind: SourceKind::Monitor,
            title: "Экран 1".into(),
            display_id: -1,
            width: 1920,
            height: 1080,
            monitor: None,
        }
    }

    fn request(quality: Quality) -> PublishRequest {
        PublishRequest {
            source: source(),
            quality,
            codec: Codec::Vp8,
            audio: false,
            audio_scope: AudioScope::Device,
            encoder: Default::default(),
        }
    }

    fn codec_request(quality: Quality, codec: Codec) -> PublishRequest {
        PublishRequest {
            codec,
            ..request(quality)
        }
    }

    fn allowed() -> Access {
        Access {
            joined: true,
            stream_permission: true,
            slots_available: true,
        }
    }

    /// A live publisher whose accepted request is `Quality::default()`.
    fn live_publisher(now: Instant) -> Publisher {
        let mut publisher = Publisher::new(1, 10);
        publisher.set_connection(Some("me".into()));
        publisher.set_access(allowed());
        publisher.begin_picker(1);
        publisher.publish(1, request(Quality::default()), false, now);
        publisher.engine_ready(now, false, None);
        publisher.on_engine(EngineEvent::State(Connection::Connected), now);
        publisher.on_engine(EngineEvent::State(Connection::FirstFrame), now);
        assert_eq!(publisher.phase(), Phase::Live);
        publisher
    }

    fn binding(publisher: &Publisher) -> PrepBinding {
        PrepBinding {
            attempt: publisher.sharing().attempt,
            server: 1,
            channel: 10,
            connection: Some("me".into()),
            access: allowed(),
        }
    }

    fn poll_ready(pending: &mut PendingRestart) -> PreflightEvent {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(event) = pending.poll(Instant::now()) {
                return event;
            }
            assert!(
                Instant::now() < deadline,
                "the preflight worker never reported"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn changed() -> Quality {
        Quality {
            resolution: crate::publisher::Resolution::P720,
            fps: 60,
            bitrate_kbps: 9000,
            audio_bitrate_kbps: 128,
        }
    }

    #[test]
    fn a_successful_codec_preflight_commits_one_stop_before_any_start() {
        let now = Instant::now();
        let mut publisher = live_publisher(now);
        let binding = binding(&publisher);
        let next = codec_request(changed(), Codec::Vp9);
        publisher.preflight_started(1);
        let mut pending = PendingRestart::start_with(binding.clone(), now, 1, next.clone(), |_| {
            Ok(PreflightReport {
                width: 1280,
                height: 720,
                audio_scope: None,
            })
        })
        .expect("the preflight thread starts");
        let event = poll_ready(&mut pending);
        assert!(matches!(event, PreflightEvent::Ready));
        let outcomes = finish_preflight(
            &mut publisher,
            &binding,
            &binding,
            allowed(),
            event,
            1,
            next.clone(),
            now,
        );
        let kinds: Vec<&str> = outcomes
            .iter()
            .filter_map(|outcome| match outcome {
                PublisherOutcome::Send(signal) => Some(signal.kind),
                _ => None,
            })
            .collect();
        assert_eq!(kinds, vec!["stream.stop"], "{outcomes:?}");
        assert!(
            !outcomes
                .iter()
                .any(|outcome| matches!(outcome, PublisherOutcome::StartEngine { .. })),
            "the new capture waits for the stop acknowledgement: {outcomes:?}"
        );
        assert_eq!(publisher.phase(), Phase::Stopping);
        assert!(publisher.sharing().restarting);

        // Only the acknowledgement starts the new attempt, exactly once, with
        // the new codec.
        let ack = publisher.on_server_event("stream.stopped", "", &serde_json::json!({}), now);
        let starts: Vec<_> = ack
            .iter()
            .filter_map(|outcome| match outcome {
                PublisherOutcome::StartEngine { request, .. } => {
                    Some((request.quality, request.codec))
                }
                _ => None,
            })
            .collect();
        assert_eq!(starts, vec![(changed(), Codec::Vp9)]);
        assert_eq!(publisher.phase(), Phase::Publishing);
    }

    #[test]
    fn a_failed_codec_preflight_keeps_the_live_stream_and_sends_nothing() {
        let now = Instant::now();
        let mut publisher = live_publisher(now);
        let binding = binding(&publisher);
        let attempt = publisher.sharing().attempt;
        let confirmed = publisher.sharing().confirmed.clone();
        let next = codec_request(changed(), Codec::Vp9);
        publisher.preflight_started(1);
        let mut pending = PendingRestart::start_with(binding.clone(), now, 1, next.clone(), |_| {
            Err("Системный звук недоступен".into())
        })
        .expect("the preflight thread starts");
        let event = poll_ready(&mut pending);
        let outcomes = finish_preflight(
            &mut publisher,
            &binding,
            &binding,
            allowed(),
            event,
            1,
            next,
            now,
        );
        assert!(
            !outcomes.iter().any(|outcome| matches!(
                outcome,
                PublisherOutcome::Send(_)
                    | PublisherOutcome::StartEngine { .. }
                    | PublisherOutcome::StopEngine
            )),
            "a failed preflight must not touch the live attempt: {outcomes:?}"
        );
        let sharing = publisher.sharing();
        assert_eq!(sharing.phase, Phase::Live);
        assert_eq!(sharing.attempt, attempt);
        assert_eq!(
            sharing.confirmed, confirmed,
            "the VP8 on air stays confirmed after a refused VP9 preflight"
        );
        assert!(!sharing.restarting);
        assert!(!sharing.preflighting);
        assert!(
            sharing
                .error
                .as_deref()
                .is_some_and(|error| error.contains("Системный звук")),
            "the reason reaches the dialog: {sharing:?}"
        );
        assert_eq!(
            sharing.quality,
            Some(Quality::default()),
            "the live quality is unchanged"
        );
    }

    #[test]
    fn a_failed_monitor_plan_preflight_keeps_the_live_stream() {
        let now = Instant::now();
        let mut publisher = live_publisher(now);
        let binding = binding(&publisher);
        let attempt = publisher.sharing().attempt;
        let confirmed = publisher.sharing().confirmed.clone();
        let mut next = codec_request(changed(), Codec::Vp8);
        next.audio = true;
        next.audio_scope = AudioScope::EverythingExceptSelf;
        publisher.preflight_started(1);
        let mut pending = PendingRestart::start_with(binding.clone(), now, 1, next.clone(), |_| {
            Err("Системный звук недоступен: Происхождение звука процесса PID 100 не подтверждено. Показ без звука.".into())
        })
        .expect("the preflight thread starts");
        let event = poll_ready(&mut pending);
        let outcomes = finish_preflight(
            &mut publisher,
            &binding,
            &binding,
            allowed(),
            event,
            1,
            next,
            now,
        );
        assert!(
            !outcomes.iter().any(|outcome| matches!(
                outcome,
                PublisherOutcome::Send(_)
                    | PublisherOutcome::StartEngine { .. }
                    | PublisherOutcome::StopEngine
            )),
            "a failed monitor plan must not stop or replace the live attempt: {outcomes:?}"
        );
        let sharing = publisher.sharing();
        assert_eq!(sharing.phase, Phase::Live);
        assert_eq!(sharing.attempt, attempt);
        assert_eq!(sharing.confirmed, confirmed);
        assert!(
            sharing
                .error
                .as_deref()
                .is_some_and(|error| error.contains("Происхождение звука")),
            "the monitor-plan reason reaches the dialog: {sharing:?}"
        );
    }

    #[test]
    fn a_restart_whose_confirmed_display_is_missing_never_stops_the_live_stream() {
        use crate::screen_capture::{
            CapturerMonitor, MonitorIdentity, MonitorRect, ResolveError, resolve_monitor,
        };

        let identity = MonitorIdentity {
            device: r"\\.\DISPLAY1".into(),
            bounds: MonitorRect::new(0, 0, 1920, 1080),
            work: MonitorRect::new(0, 0, 1920, 1080),
            width: 1920,
            height: 1080,
        };
        let other = MonitorIdentity {
            device: r"\\.\DISPLAY2".into(),
            ..identity.clone()
        };
        // The confirmed display is gone; the capturer now only offers another
        // one, possibly under the same numeric id.
        let error = resolve_monitor(
            &identity,
            &[other],
            &[CapturerMonitor {
                id: 0,
                device: r"\\.\DISPLAY2".into(),
            }],
        )
        .expect_err("the confirmed display must not resolve");

        let now = Instant::now();
        let mut publisher = live_publisher(now);
        let binding = binding(&publisher);
        let attempt = publisher.sharing().attempt;
        publisher.preflight_started(1);
        let mut pending =
            PendingRestart::start_with(binding.clone(), now, 1, request(changed()), move |_| {
                Err(error.message().to_owned())
            })
            .expect("the preflight thread starts");
        let event = poll_ready(&mut pending);
        assert!(matches!(event, PreflightEvent::Failed(_)));
        let outcomes = finish_preflight(
            &mut publisher,
            &binding,
            &binding,
            allowed(),
            event,
            1,
            request(changed()),
            now,
        );
        assert!(
            !outcomes.iter().any(|outcome| matches!(
                outcome,
                PublisherOutcome::Send(_)
                    | PublisherOutcome::StartEngine { .. }
                    | PublisherOutcome::StopEngine
            )),
            "a missing restart display must not stop or replace the live attempt: {outcomes:?}"
        );
        let sharing = publisher.sharing();
        assert_eq!(sharing.phase, Phase::Live);
        assert_eq!(sharing.attempt, attempt);
        assert!(!sharing.restarting);
        assert_eq!(error, ResolveError::Missing);
    }

    #[test]
    fn a_timed_out_preflight_keeps_the_live_stream() {
        let now = Instant::now();
        let mut publisher = live_publisher(now);
        let binding = binding(&publisher);
        publisher.preflight_started(1);
        let outcomes = finish_preflight(
            &mut publisher,
            &binding,
            &binding,
            allowed(),
            PreflightEvent::Timeout,
            1,
            request(changed()),
            now,
        );
        assert!(
            outcomes
                .iter()
                .all(|outcome| matches!(outcome, PublisherOutcome::State(_))),
            "{outcomes:?}"
        );
        assert_eq!(publisher.phase(), Phase::Live);
        assert!(publisher.sharing().error.is_some());
    }

    #[test]
    fn a_device_loss_during_the_preflight_keeps_the_live_stream() {
        let now = Instant::now();
        let mut publisher = live_publisher(now);
        let binding = binding(&publisher);
        publisher.preflight_started(1);
        let outcomes = finish_preflight(
            &mut publisher,
            &binding,
            &binding,
            allowed(),
            PreflightEvent::Failed("Устройство вывода отключено.".into()),
            1,
            request(changed()),
            now,
        );
        assert!(
            !outcomes.iter().any(|outcome| matches!(
                outcome,
                PublisherOutcome::Send(_)
                    | PublisherOutcome::StartEngine { .. }
                    | PublisherOutcome::StopEngine
            )),
            "a device loss in the preflight must not stop the live stream: {outcomes:?}"
        );
        let sharing = publisher.sharing();
        assert_eq!(sharing.phase, Phase::Live);
        assert!(
            sharing
                .error
                .as_deref()
                .is_some_and(|error| error.contains("Устройство"))
        );
    }

    #[test]
    fn a_result_of_another_attempt_is_discarded() {
        let now = Instant::now();
        let mut publisher = live_publisher(now);
        let binding = binding(&publisher);
        let stale = PrepBinding {
            attempt: binding.attempt.wrapping_sub(1),
            ..binding.clone()
        };
        publisher.preflight_started(1);
        let outcomes = finish_preflight(
            &mut publisher,
            &stale,
            &binding,
            allowed(),
            PreflightEvent::Failed("late".into()),
            1,
            request(changed()),
            now,
        );
        assert!(outcomes.is_empty(), "{outcomes:?}");
        let sharing = publisher.sharing();
        assert_eq!(sharing.phase, Phase::Live);
        assert!(sharing.error.is_none());
    }

    #[test]
    fn a_cancelled_preflight_releases_its_worker_and_result() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let now = Instant::now();
        let publisher = live_publisher(now);
        let binding = binding(&publisher);
        let finished = Arc::new(AtomicBool::new(false));
        let worker_finished = finished.clone();
        let mut pending =
            PendingRestart::start_with(binding, now, 1, request(changed()), move |cancelled| {
                // The worker observes the token like the real device stages do.
                while !cancelled.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(2));
                }
                worker_finished.store(true, Ordering::SeqCst);
                Err(crate::publisher::preflight::PREFLIGHT_CANCELLED.into())
            })
            .expect("the preflight thread starts");
        pending.cancel();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !finished.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "a cancelled preflight kept its worker running"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            pending.poll(Instant::now()).is_none(),
            "a cancelled preflight must not report a result"
        );
    }

    #[test]
    fn a_cancel_of_an_older_operation_leaves_the_newer_preflight_running() {
        let now = Instant::now();
        let mut publisher = live_publisher(now);
        let binding = binding(&publisher);
        let attempt = publisher.sharing().attempt;

        // Operation N+1 is in flight; operation N is the one a stale dialog
        // still names.
        let (older, current) = (1, 2);
        publisher.preflight_started(current);
        let mut restart = Some(
            PendingRestart::start_with(binding, now, current, request(changed()), |_| {
                Ok(PreflightReport {
                    width: 1280,
                    height: 720,
                    audio_scope: None,
                })
            })
            .expect("the preflight thread starts"),
        );

        // A late CancelRestart of operation N must not cancel N+1: the live
        // attempt stays untouched and the newer preflight keeps its tag.
        let stale = cancel_restart(&mut restart, &mut publisher, older);
        assert!(stale.is_empty(), "{stale:?}");
        assert!(restart.is_some(), "the newer preflight stays in flight");
        let sharing = publisher.sharing();
        assert_eq!(sharing.phase, Phase::Live);
        assert_eq!(sharing.attempt, attempt);
        assert!(sharing.preflighting);
        assert!(!sharing.restarting);
        assert_eq!(
            sharing.quality_status.map(|status| status.op),
            Some(current)
        );
        assert!(sharing.error.is_none());

        // The owning operation cancels it without a stop or a new start.
        let cancelled = cancel_restart(&mut restart, &mut publisher, current);
        assert!(restart.is_none());
        assert!(
            matches!(cancelled.as_slice(), [PublisherOutcome::State(_)]),
            "{cancelled:?}"
        );
        assert!(
            !cancelled.iter().any(|outcome| matches!(
                outcome,
                PublisherOutcome::Send(_)
                    | PublisherOutcome::StartEngine { .. }
                    | PublisherOutcome::StopEngine
            )),
            "cancelling a preflight must not touch the live stream: {cancelled:?}"
        );
        let sharing = publisher.sharing();
        assert_eq!(sharing.phase, Phase::Live);
        assert_eq!(sharing.attempt, attempt);
        assert!(!sharing.preflighting);
        assert!(!sharing.restarting);
        assert!(sharing.error.is_none());
        assert_eq!(sharing.status, "В эфире");
        assert!(matches!(
            sharing.quality_status.expect("the cancelled tag").outcome,
            QualityOutcome::Cancelled
        ));
    }
}
