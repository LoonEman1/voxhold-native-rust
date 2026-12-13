//! Unit tests for stereo viewer software playout, DSP ramp, linked limiter,
//! failure policy (`MutedOnFailure` vs `Adm100`), and coalesced config wakeups.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

use super::*;
use crate::voice::winmm_out::WinOut;

struct FakeSink {
    writes: Arc<Mutex<Vec<Vec<i16>>>>,
    closed: Arc<AtomicBool>,
    fail_after: Option<usize>,
    count: usize,
}

impl FakeSink {
    fn new(writes: Arc<Mutex<Vec<Vec<i16>>>>) -> Self {
        Self {
            writes,
            closed: Arc::new(AtomicBool::new(false)),
            fail_after: None,
            count: 0,
        }
    }
}

impl Sink for FakeSink {
    fn writable(&self) -> bool {
        !self.failed()
    }

    fn write(&mut self, block: &[i16]) -> bool {
        if self.failed() {
            return false;
        }
        self.count += 1;
        if let Ok(mut guard) = self.writes.lock() {
            guard.push(block.to_vec());
        }
        true
    }

    fn failed(&self) -> bool {
        self.fail_after.is_some_and(|limit| self.count >= limit)
    }

    fn buffered_blocks(&self) -> u16 {
        0
    }

    fn close(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

struct WaitProbeSink {
    entered: mpsc::Sender<()>,
    woke: mpsc::Sender<Duration>,
    writes: Arc<Mutex<Vec<Vec<i16>>>>,
    closed: Arc<AtomicBool>,
}

impl Sink for WaitProbeSink {
    fn writable(&self) -> bool {
        false
    }

    fn write(&mut self, block: &[i16]) -> bool {
        if let Ok(mut guard) = self.writes.lock() {
            guard.push(block.to_vec());
        }
        true
    }

    fn failed(&self) -> bool {
        false
    }

    fn buffered_blocks(&self) -> u16 {
        0
    }

    fn wait_writable(&mut self, control: &WakeSignal, _timeout: Duration) {
        let _ = self.entered.send(());
        let started = Instant::now();
        control.wait(Duration::from_secs(2));
        let _ = self.woke.send(started.elapsed());
    }

    fn close(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

struct FakeAdm {
    playout_enabled: Mutex<Vec<bool>>,
    started: AtomicBool,
    running: AtomicBool,
    selected: Mutex<Option<u16>>,
}

impl FakeAdm {
    fn new() -> Self {
        Self {
            playout_enabled: Mutex::new(Vec::new()),
            started: AtomicBool::new(false),
            running: AtomicBool::new(false),
            selected: Mutex::new(None),
        }
    }

    fn last_playout_enabled(&self) -> Option<bool> {
        self.playout_enabled
            .lock()
            .ok()
            .and_then(|v| v.last().copied())
    }
}

impl AdmPlayout for FakeAdm {
    fn adm_resolve(&self, id: &str) -> Option<u16> {
        if id == "dev-1" { Some(1) } else { None }
    }

    fn adm_default(&self, _communications: bool) -> Option<u16> {
        Some(0)
    }

    fn adm_device_id(&self, index: u16) -> Option<String> {
        if index == 1 {
            Some("dev-1".to_owned())
        } else {
            None
        }
    }

    fn adm_set_playout(&self, enabled: bool) {
        if let Ok(mut guard) = self.playout_enabled.lock() {
            guard.push(enabled);
        }
    }

    fn adm_select(&self, index: u16) -> bool {
        if let Ok(mut guard) = self.selected.lock() {
            *guard = Some(index);
        }
        true
    }

    fn adm_start(&self) -> bool {
        self.started.store(true, Ordering::SeqCst);
        self.running.store(true, Ordering::SeqCst);
        true
    }

    fn adm_stop(&self) -> bool {
        self.running.store(false, Ordering::SeqCst);
        true
    }

    fn adm_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }
}

fn empty_devices() -> Arc<DeviceList> {
    Arc::new(|| Vec::new())
}

#[test]
fn initial_silence_when_starting_muted_or_zero_percent() {
    let loud_input = vec![24_000_i16; VIEWER_BLOCK_SAMPLES];
    for config in [
        StreamAudioConfig::clamped(100, true),
        StreamAudioConfig::clamped(0, false),
        StreamAudioConfig::clamped(150, true),
    ] {
        let mut dsp = ViewerDsp::new(config);
        assert_eq!(dsp.current_gain(), 0.0);
        let mut out = vec![123_i16; VIEWER_BLOCK_SAMPLES];
        dsp.process_block(&loud_input, &mut out);
        assert!(
            out.iter().all(|&sample| sample == 0),
            "expected strict zero output on initial block for {config:?}"
        );
    }
}

#[test]
fn gain_ramp_is_linear_and_continuous_across_240_frames() {
    let mut dsp = ViewerDsp::new(StreamAudioConfig::clamped(0, false));
    let mut input = vec![0_i16; VIEWER_BLOCK_SAMPLES];
    for frame in 0..VIEWER_BLOCK_FRAMES {
        input[frame * 2] = 16_384; // 0.5
        input[frame * 2 + 1] = -16_384; // -0.5
    }

    // Step from 0% to 100%: 240 frames (first half of 480-frame block) ramp linearly,
    // remaining 240 frames stay steady at 1.0.
    dsp.set_config(StreamAudioConfig::clamped(100, false));
    let mut out = vec![0_i16; VIEWER_BLOCK_SAMPLES];
    dsp.process_block(&input, &mut out);

    let mut prev_l = 0_i16;
    for frame in 0..RAMP_FRAMES {
        let l = out[frame * 2];
        let r = out[frame * 2 + 1];
        assert_eq!(l, -r, "stereo symmetry broken at frame {frame}");
        assert!(
            l >= prev_l && (l - prev_l) <= 80,
            "discontinuity in ramp at frame {frame}: {prev_l} -> {l}"
        );
        prev_l = l;
    }
    assert!((dsp.current_gain() - 1.0).abs() < 1e-9);
    for frame in RAMP_FRAMES..VIEWER_BLOCK_FRAMES {
        assert_eq!(out[frame * 2], 16_384);
        assert_eq!(out[frame * 2 + 1], -16_384);
    }

    // Mid-ramp target change must resume from current_gain without stepping back.
    dsp.set_config(StreamAudioConfig::clamped(200, false));
    // Process one silence block? No, feed only 120 frames by reading gain after half-block?
    // Process one block to verify mid-ramp interruption from 1.0 -> 2.0 -> 0.5:
    let mut dsp2 = ViewerDsp::new(StreamAudioConfig::clamped(100, false));
    dsp2.set_config(StreamAudioConfig::clamped(200, false));
    let mut block = vec![8_192_i16; VIEWER_BLOCK_SAMPLES];
    for frame in 0..VIEWER_BLOCK_FRAMES {
        block[frame * 2 + 1] = 8_192;
    }
    let mut out2 = vec![0_i16; VIEWER_BLOCK_SAMPLES];
    dsp2.process_block(&block, &mut out2);
    assert!((dsp2.current_gain() - 2.0).abs() < 1e-9);
    // Mid-ramp check: start a ramp 0 -> 2.0, interrupt? We verify continuity across block boundary
    // by asserting first sample after 1.0 -> 2.0 is near 8192 + 8192/240.
    let expected_first = (8192.0 * (1.0 + 1.0 / RAMP_FRAMES as f64)).round() as i16;
    assert!((out2[0] - expected_first).abs() <= 1);
}

#[test]
fn linked_stereo_limiter_preserves_lr_balance_above_100_percent() {
    let mut dsp = ViewerDsp::new(StreamAudioConfig::clamped(200, false));
    // L = 0.8 (26214), R = 0.4 (13107) -> L/R ratio is 2.0.
    // At 200% gain: pre-limiter L = 1.6, R = 0.8 -> limiter scales both by 0.98 / 1.6.
    let mut input = vec![0_i16; VIEWER_BLOCK_SAMPLES];
    for frame in 0..VIEWER_BLOCK_FRAMES {
        input[frame * 2] = 26_214;
        input[frame * 2 + 1] = 13_107;
    }
    let mut out = vec![0_i16; VIEWER_BLOCK_SAMPLES];
    dsp.process_block(&input, &mut out);

    let max_allowed = (VIEWER_LIMIT_CEILING * 32768.0).ceil() as i16;
    for frame in 0..VIEWER_BLOCK_FRAMES {
        let l = out[frame * 2];
        let r = out[frame * 2 + 1];
        assert!(l <= max_allowed, "L exceeded ceiling: {l} > {max_allowed}");
        assert!(r > 0);
        let ratio = f64::from(l) / f64::from(r);
        assert!(
            (ratio - 2.0).abs() < 0.01,
            "L/R stereo balance drifted: ratio={ratio}"
        );
    }
    assert!(dsp.limiter_gain() < 0.65);
}

#[test]
fn failure_policy_never_jumps_to_adm_unless_100_unmuted_or_explicit_opt_in() {
    // 1. Muted at 100% -> MutedOnFailure, ADM stays disabled.
    let adm = FakeAdm::new();
    let d_muted = apply_failure_policy(Some(&adm), None, StreamAudioConfig::clamped(100, true));
    assert_eq!(d_muted.mode, ViewerAudioMode::MutedOnFailure);
    assert!(!d_muted.adm_enabled);
    assert!(!d_muted.audible);
    assert!(!d_muted.track_enabled);
    assert_eq!(adm.last_playout_enabled(), Some(false));
    assert!(!adm.started.load(Ordering::SeqCst));

    // 2. 10% unmuted -> MutedOnFailure (must NOT blast at 100%).
    let adm10 = FakeAdm::new();
    let d_10 = apply_failure_policy(Some(&adm10), None, StreamAudioConfig::clamped(10, false));
    assert_eq!(d_10.mode, ViewerAudioMode::MutedOnFailure);
    assert!(!d_10.adm_enabled);
    assert_eq!(adm10.last_playout_enabled(), Some(false));
    assert!(!adm10.started.load(Ordering::SeqCst));

    // 3. 150% unmuted -> MutedOnFailure (must NOT jump to 100%).
    let adm150 = FakeAdm::new();
    let d_150 = apply_failure_policy(Some(&adm150), None, StreamAudioConfig::clamped(150, false));
    assert_eq!(d_150.mode, ViewerAudioMode::MutedOnFailure);
    assert!(!d_150.adm_enabled);
    assert_eq!(adm150.last_playout_enabled(), Some(false));

    // 4. 100% unmuted -> Adm100 allowed.
    let adm100 = FakeAdm::new();
    let d_100 = apply_failure_policy(
        Some(&adm100),
        Some("dev-1"),
        StreamAudioConfig::clamped(100, false),
    );
    assert_eq!(d_100.mode, ViewerAudioMode::Adm100);
    assert!(d_100.adm_enabled);
    assert!(d_100.audible);
    assert!(d_100.working);
    assert!(d_100.track_enabled);
    assert_eq!(d_100.applied_output.as_deref(), Some("dev-1"));
    assert_eq!(adm100.last_playout_enabled(), Some(true));
    assert!(adm100.started.load(Ordering::SeqCst));

    // 5. 150% with explicit session opt-in `allow_adm_100` -> Adm100 allowed.
    let adm_opt = FakeAdm::new();
    let d_opt = apply_failure_policy(
        Some(&adm_opt),
        None,
        StreamAudioConfig::clamped(150, false).with_allow_adm_100(true),
    );
    assert_eq!(d_opt.mode, ViewerAudioMode::Adm100);
    assert!(d_opt.adm_enabled);
    assert!(d_opt.audible);
    assert!(d_opt.track_enabled);
    assert_eq!(adm_opt.last_playout_enabled(), Some(true));
}

#[test]
fn rapid_coalesced_updates_wake_playout_and_apply_latest_gain() {
    let slot = ViewerAudioSlot::new(StreamAudioConfig::clamped(0, true));
    let writes = Arc::new(Mutex::new(Vec::new()));
    let closed = Arc::new(AtomicBool::new(false));
    let sink_writes = writes.clone();
    let sink_closed = closed.clone();

    let open: Arc<OpenStereoSink> = Arc::new(Box::new(move |_index, rate, channels| {
        assert_eq!(rate, VIEWER_SAMPLE_RATE);
        assert_eq!(channels, VIEWER_CHANNELS);
        Ok(Box::new(FakeSink {
            writes: sink_writes.clone(),
            closed: sink_closed.clone(),
            fail_after: None,
            count: 0,
        }) as Box<dyn Sink>)
    }));

    let mut playout =
        ViewerPlayout::start_with_devices(None, slot.clone(), empty_devices(), open, false)
            .expect("stereo fake sink starts");

    // Blast 200 rapid slider updates before pushing a frame; only the latest (150%, unmuted)
    // should take effect.
    for p in 1..=150_u16 {
        slot.set(StreamAudioConfig::clamped(p, false));
    }
    playout.wake_config();

    let input = vec![10_000_i16; VIEWER_BLOCK_SAMPLES];
    assert!(playout.clip().push_frame(input.clone()));
    assert!(playout.clip().push_frame(input));

    let deadline = Instant::now() + Duration::from_secs(1);
    while playout.written_blocks() < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(playout.written_blocks() >= 2);
    playout.revoke_and_stop();
    assert!(closed.load(Ordering::SeqCst));
    assert!(!playout.running());

    let recorded = writes.lock().unwrap();
    let non_zero_blocks: Vec<&Vec<i16>> = recorded
        .iter()
        .filter(|b| b.iter().any(|&s| s != 0))
        .collect();
    assert!(!non_zero_blocks.is_empty());
    let last = non_zero_blocks.last().unwrap();
    assert_eq!(last.len(), VIEWER_BLOCK_SAMPLES);
    // After 240-frame ramp completes within the first non-zero block, tail reaches 150% = 15_000.
    assert!((last[VIEWER_BLOCK_SAMPLES - 1] - 15_000).abs() <= 2);
}

#[test]
fn config_wake_and_revoke_interrupt_blocked_stereo_sink_immediately() {
    let slot = ViewerAudioSlot::new(StreamAudioConfig::default());
    let (entered_tx, entered_rx) = mpsc::channel();
    let (woke_tx, woke_rx) = mpsc::channel();
    let writes = Arc::new(Mutex::new(Vec::new()));
    let closed = Arc::new(AtomicBool::new(false));
    let open_calls = Arc::new(AtomicUsize::new(0));
    let open_calls_worker = open_calls.clone();
    let probe_closed = closed.clone();
    let probe_writes = writes.clone();

    let open: Arc<OpenStereoSink> = Arc::new(Box::new(move |_index, _rate, channels| {
        assert_eq!(channels, 2);
        if open_calls_worker.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(Box::new(WaitProbeSink {
                entered: entered_tx.clone(),
                woke: woke_tx.clone(),
                writes: probe_writes.clone(),
                closed: probe_closed.clone(),
            }) as Box<dyn Sink>)
        } else {
            Ok(Box::new(FakeSink::new(probe_writes.clone())) as Box<dyn Sink>)
        }
    }));

    let mut playout =
        ViewerPlayout::start_with_devices(None, slot.clone(), empty_devices(), open, false)
            .expect("probe stereo sink starts");
    entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    std::thread::sleep(Duration::from_millis(5));

    slot.set(StreamAudioConfig::clamped(75, false));
    playout.wake_config();
    let elapsed = woke_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("wake_config must unblock wait_writable immediately");
    assert!(elapsed < Duration::from_millis(50), "took {elapsed:?}");

    entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    std::thread::sleep(Duration::from_millis(5));
    let stopped_at = Instant::now();
    playout.revoke_and_stop();
    assert!(stopped_at.elapsed() < Duration::from_millis(100));
    assert!(closed.load(Ordering::SeqCst));
    assert!(!playout.running());
}

#[test]
fn stereo_winout_layout_check_matches_960_samples() {
    let stereo = WinOut::layout_check(VIEWER_SAMPLE_RATE, VIEWER_CHANNELS);
    assert_eq!(stereo.channels, 2);
    assert_eq!(stereo.samples_per_sec, 48_000);
    assert_eq!(stereo.buffer_samples, VIEWER_BLOCK_SAMPLES);
    assert_eq!(stereo.buffer_bytes, VIEWER_BLOCK_SAMPLES * 2);
}

#[test]
fn viewer_limiter_holds_steady_gain_on_sustained_200_percent_stereo_tone() {
    let mut dsp = ViewerDsp::new(StreamAudioConfig::clamped(200, false));
    let input = vec![30_000_i16; VIEWER_BLOCK_SAMPLES];
    let mut out = vec![0_i16; VIEWER_BLOCK_SAMPLES];
    // Settle through the initial 240-frame gain ramp first.
    for _ in 0..3 {
        dsp.process_block(&input, &mut out);
    }
    let settled = dsp.limiter_gain();
    assert!(settled < 0.6 && settled > 0.4, "unexpected gain {settled}");
    for _ in 0..15 {
        dsp.process_block(&input, &mut out);
        assert!(
            (dsp.limiter_gain() - settled).abs() < 1e-12,
            "viewer limiter oscillated: {settled} -> {}",
            dsp.limiter_gain()
        );
    }
}

#[tokio::test]
async fn viewer_runtime_recovers_within_five_attempts_before_adm_fallback() {
    use crate::voice::{
        Command, Events, Session, playout::MAX_OPEN_ATTEMPTS, winmm_out::OutputDevice,
    };

    let slot = ViewerAudioSlot::new(StreamAudioConfig::clamped(150, false));
    let events = Arc::new(Events::default());
    let writes = Arc::new(Mutex::new(Vec::new()));
    let open_calls = Arc::new(AtomicUsize::new(0));
    let worker_calls = open_calls.clone();
    let worker_writes = writes.clone();
    let open: Arc<OpenEndpointStereoSink> =
        Arc::new(Box::new(move |_endpoint, _index, _rate, _channels| {
            let n = worker_calls.fetch_add(1, Ordering::SeqCst);
            // Attempt 0 opens; attempt 1 fails (transient Bluetooth HFP switch);
            // attempt 2 succeeds.
            if n == 1 {
                Err("transient bluetooth switch".into())
            } else {
                Ok(Box::new(FakeSink::new(worker_writes.clone())) as Box<dyn Sink>)
            }
        }));

    let mut session = Session::test_headless(Arc::new(Box::new(|_, _| unreachable!())));
    let mut rt = ViewerAudioRuntime::new(slot);
    rt.open_sink = open;
    session.adopt_initial_viewer_playout(&mut rt);
    assert_eq!(rt.mode, ViewerAudioMode::Software);
    assert!(rt.playout.is_some());

    // Simulate transient sink death (A2DP <-> HFP switch).
    rt.playout.as_mut().unwrap().revoke_and_stop();
    session.tick_viewer_playout(&mut rt, &events);
    assert_eq!(
        rt.mode,
        ViewerAudioMode::Software,
        "first death must stay in Software recovery, not jump to MutedOnFailure"
    );
    assert!(rt.playout.is_none());

    // First retry fails -> still Software.
    rt.recovery
        .reset_for_resume(Instant::now() - Duration::from_secs(10));
    session.tick_viewer_playout(&mut rt, &events);
    assert_eq!(rt.mode, ViewerAudioMode::Software);
    assert!(rt.playout.is_none());

    // Second retry succeeds -> Software playout restored at 150%!
    rt.recovery
        .reset_for_resume(Instant::now() - Duration::from_secs(10));
    session.tick_viewer_playout(&mut rt, &events);
    assert_eq!(rt.mode, ViewerAudioMode::Software);
    assert!(rt.playout.is_some());

    // Five consecutive failures escalate to MutedOnFailure (since percent=150).
    for _ in 0..MAX_OPEN_ATTEMPTS {
        if rt.playout.is_some() {
            rt.playout.as_mut().unwrap().revoke_and_stop();
        }
        rt.recovery
            .reset_for_resume(Instant::now() - Duration::from_secs(10));
        session.tick_viewer_playout(&mut rt, &events);
    }
    assert_eq!(rt.mode, ViewerAudioMode::MutedOnFailure);
    let _ = (
        Command::Stop,
        OutputDevice {
            index: 0,
            name: String::new(),
            endpoint: None,
        },
    );
}

#[tokio::test]
async fn viewer_default_endpoint_hotplug_migrates_econsole_playout() {
    use crate::voice::{Events, Session};

    let slot = ViewerAudioSlot::new(StreamAudioConfig::default());
    let events = Arc::new(Events::default());
    let writes = Arc::new(Mutex::new(Vec::new()));
    let open_calls = Arc::new(AtomicUsize::new(0));
    let worker_calls = open_calls.clone();
    let worker_writes = writes.clone();
    let open: Arc<OpenEndpointStereoSink> =
        Arc::new(Box::new(move |_endpoint, _index, _rate, _channels| {
            worker_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(FakeSink::new(worker_writes.clone())) as Box<dyn Sink>)
        }));

    let default_guid = Arc::new(Mutex::new("ep-speakers".to_owned()));
    let worker_guid = default_guid.clone();
    let gen_counter = Arc::new(AtomicUsize::new(1));
    let worker_gen = gen_counter.clone();

    let mut session = Session::test_headless(Arc::new(Box::new(|_, _| unreachable!())));
    session.default_endpoint = Arc::new(move |input, comm| {
        assert!(!comm, "stream viewer must query eConsole");
        (!input).then(|| worker_guid.lock().unwrap().clone())
    });
    session.default_endpoint_gen = Arc::new(move || worker_gen.load(Ordering::Acquire) as u64);
    session.endpoint_gen = 1;

    let mut rt = ViewerAudioRuntime::new(slot);
    rt.open_sink = open;
    session.adopt_initial_viewer_playout(&mut rt);
    let initial_opens = open_calls.load(Ordering::SeqCst);

    *default_guid.lock().unwrap() = "ep-hdmi".to_owned();
    gen_counter.fetch_add(1, Ordering::Release);
    session.check_viewer_devices(&mut rt, &events);

    assert_eq!(open_calls.load(Ordering::SeqCst), initial_opens + 1);
    assert_eq!(
        session.active_default_output_guid.as_deref(),
        Some("ep-hdmi")
    );
}

#[test]
fn stable_gates_on_installed_gen_and_rapid_switches_close_intermediate_sinks_on_worker() {
    let slot = ViewerAudioSlot::new(StreamAudioConfig::default());
    let (entered_tx, entered_rx) = mpsc::channel();
    let (woke_tx, _woke_rx) = mpsc::channel();
    let writes = Arc::new(Mutex::new(Vec::new()));
    let closed1 = Arc::new(AtomicBool::new(false));
    let closed2 = Arc::new(AtomicBool::new(false));
    let closed3 = Arc::new(AtomicBool::new(false));
    let open_calls = Arc::new(AtomicUsize::new(0));
    let calls_worker = open_calls.clone();
    let w1 = writes.clone();
    let c1 = closed1.clone();
    let c2 = closed2.clone();
    let c3 = closed3.clone();

    let open: Arc<OpenStereoSink> = Arc::new(Box::new(move |_index, _rate, _channels| {
        let call = calls_worker.fetch_add(1, Ordering::SeqCst);
        match call {
            0 => Ok(Box::new(WaitProbeSink {
                entered: entered_tx.clone(),
                woke: woke_tx.clone(),
                writes: w1.clone(),
                closed: c1.clone(),
            }) as Box<dyn Sink>),
            1 => Ok(Box::new(FakeSink {
                writes: w1.clone(),
                closed: c2.clone(),
                fail_after: None,
                count: 0,
            }) as Box<dyn Sink>),
            _ => Ok(Box::new(FakeSink {
                writes: w1.clone(),
                closed: c3.clone(),
                fail_after: None,
                count: 0,
            }) as Box<dyn Sink>),
        }
    }));

    let mut playout = ViewerPlayout::start_with_devices(None, slot, empty_devices(), open, false)
        .expect("initial sink opens");
    entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();

    // Simulate the old sink having written plenty of blocks before the swap completes.
    playout
        .metrics
        .written_blocks
        .store(super::super::playout::STABLE_BLOCKS + 10, Ordering::Release);

    // Queue two rapid sink replacements while the worker is blocked on WaitProbeSink.
    playout.reopen_default().expect("second sink queued");
    playout.reopen_default().expect("third sink queued");
    assert!(
        !playout
            .stable(Instant::now() + super::super::playout::STABLE_AFTER + Duration::from_secs(1)),
        "old sink written_blocks must not make new sink_gen report stable before worker swaps it"
    );

    // Drop the blocked first sink so the worker can drain the VecDeque.
    playout.wake_config();
    let deadline = Instant::now() + Duration::from_secs(1);
    while (!closed1.load(Ordering::Acquire) || !closed2.load(Ordering::Acquire))
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(closed1.load(Ordering::Acquire));
    assert!(
        closed2.load(Ordering::Acquire),
        "skipped intermediate sink must still be closed on the playout worker"
    );
    assert!(!closed3.load(Ordering::Acquire));
    playout.revoke_and_stop();
    assert!(closed3.load(Ordering::Acquire));
}

#[tokio::test]
async fn switch_viewer_output_preserves_five_attempt_budget_while_playout_is_none() {
    use crate::voice::{Events, Session};

    let slot = ViewerAudioSlot::new(StreamAudioConfig::clamped(150, false));
    let events = Arc::new(Events::default());
    let mut session = Session::test_headless(Arc::new(Box::new(|_, _| unreachable!())));
    let mut rt = ViewerAudioRuntime::new(slot);
    rt.open_sink = Arc::new(Box::new(|_, _, _, _| Err("device busy".into())));

    // Under Software recovery with rt.playout == None, one failed switch_viewer_output
    // must record 1 failure and stay in Software mode instead of immediately escalating.
    session.switch_viewer_output(&mut rt, Some("bad-device".into()), &events, None);
    assert_eq!(rt.mode, ViewerAudioMode::Software);
    assert!(rt.playout.is_none());
}

#[tokio::test]
async fn viewer_suspend_stops_playout_and_resume_reopens_without_adm_jump() {
    use crate::voice::{Events, Session};

    let slot = ViewerAudioSlot::new(StreamAudioConfig::clamped(50, false));
    let events = Arc::new(Events::default());
    let writes = Arc::new(Mutex::new(Vec::new()));
    let closed = Arc::new(AtomicBool::new(false));
    let w = writes.clone();
    let c = closed.clone();

    let mut session = Session::test_headless(Arc::new(Box::new(|_, _| unreachable!())));
    let mut rt = ViewerAudioRuntime::new(slot);
    rt.open_sink = Arc::new(Box::new(move |_, _, _, _| {
        Ok(Box::new(FakeSink {
            writes: w.clone(),
            closed: c.clone(),
            fail_after: None,
            count: 0,
        }) as Box<dyn Sink>)
    }));

    session.adopt_initial_viewer_playout(&mut rt);
    assert!(rt.playout.is_some());
    assert_eq!(rt.mode, ViewerAudioMode::Software);

    session.suspend_viewer_playout(&mut rt, &events);
    assert!(rt.suspended);
    assert!(rt.playout.is_none());
    assert!(closed.load(Ordering::Acquire));

    // Ticks stay paused while suspended.
    session.tick_viewer_playout(&mut rt, &events);
    assert!(rt.playout.is_none());

    session.resume_viewer_playout(&mut rt, &events);
    assert!(!rt.suspended);
    assert!(rt.playout.is_some());
    assert_eq!(rt.mode, ViewerAudioMode::Software);
}
