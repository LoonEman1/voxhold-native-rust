//! Event-driven wakeup and WinMM multi-channel layout tests for software playout.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

use super::tests::good_sink;
use super::winmm_out::WinOut;
use super::*;

struct WaitProbeSink {
    entered: mpsc::Sender<()>,
    woke: mpsc::Sender<Duration>,
    closed: Arc<AtomicBool>,
}

impl Sink for WaitProbeSink {
    fn writable(&self) -> bool {
        false
    }

    fn write(&mut self, _block: &[i16]) -> bool {
        false
    }

    fn failed(&self) -> bool {
        false
    }

    fn buffered_blocks(&self) -> u16 {
        // Keep 0 so the driver-stall timeout does not fire while this probe
        // intentionally blocks inside `wait_writable`.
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

#[test]
fn wake_signal_wakes_waiting_thread_immediately() {
    let wake = Arc::new(WakeSignal::new());
    let worker_wake = wake.clone();
    let (entered_tx, entered_rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let _ = entered_tx.send(());
        let started = Instant::now();
        worker_wake.wait(Duration::from_secs(2));
        started.elapsed()
    });
    entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    std::thread::sleep(Duration::from_millis(5));
    let signaled_at = Instant::now();
    wake.signal();
    let wait_elapsed = handle.join().unwrap();
    assert!(
        signaled_at.elapsed() < Duration::from_millis(50),
        "signal-to-join wakeup exceeded 50 ms"
    );
    assert!(
        wait_elapsed < Duration::from_millis(500),
        "waiter slept too long: {wait_elapsed:?}"
    );

    // Signaling before waiting must latch instead of losing the wakeup.
    let pre = WakeSignal::new();
    pre.signal();
    let started = Instant::now();
    pre.wait(Duration::from_secs(2));
    assert!(started.elapsed() < Duration::from_millis(50));
}

#[test]
fn playout_controls_wake_blocked_sink_without_polling_delay() {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (woke_tx, woke_rx) = mpsc::channel();
    let closed = Arc::new(AtomicBool::new(false));
    let probe_closed = closed.clone();
    let writes = Arc::new(Mutex::new(Vec::new()));
    let open_calls = Arc::new(AtomicUsize::new(0));
    let open_calls_worker = open_calls.clone();
    let open: Arc<OpenSink> = Arc::new(Box::new(move |_index, _rate| {
        if open_calls_worker.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(Box::new(WaitProbeSink {
                entered: entered_tx.clone(),
                woke: woke_tx.clone(),
                closed: probe_closed.clone(),
            }) as Box<dyn Sink>)
        } else {
            Ok(good_sink(writes.clone()))
        }
    }));

    let mut playout = Playout::start_with(None, open).expect("probe sink opens");
    entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    std::thread::sleep(Duration::from_millis(5));

    // 1. `set_state` wakes a blocked wait immediately.
    playout.set_state(MixState {
        bus: 0.5,
        sources: Vec::new(),
    });
    let elapsed = woke_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("set_state must wake wait_writable immediately");
    assert!(elapsed < Duration::from_millis(50), "took {elapsed:?}");

    // 2. `PlayoutClip::push_frame` wakes an idle/blocked wait immediately.
    entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    std::thread::sleep(Duration::from_millis(5));
    let epoch = playout.epochs().activate("track-1");
    assert!(
        playout
            .clip()
            .push_frame("track-1", epoch, vec![123_i16; BLOCK_SAMPLES])
    );
    let elapsed = woke_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("push_frame must wake wait_writable immediately");
    assert!(elapsed < Duration::from_millis(50), "took {elapsed:?}");

    // 3. `switch_sink` wakes the blocked wait and closes the replaced sink.
    entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    std::thread::sleep(Duration::from_millis(5));
    playout.switch_sink(None).expect("replacement sink opens");
    let elapsed = woke_rx
        .recv_timeout(Duration::from_millis(100))
        .expect("switch_sink must wake wait_writable immediately");
    assert!(elapsed < Duration::from_millis(50), "took {elapsed:?}");
    let deadline = Instant::now() + Duration::from_millis(200);
    while !closed.load(Ordering::SeqCst) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(closed.load(Ordering::SeqCst), "old sink must be closed");
    drop(playout);

    // 4. `revoke_and_stop` wakes a blocked wait and joins promptly.
    let (entered2_tx, entered2_rx) = mpsc::channel();
    let (woke2_tx, _woke2_rx) = mpsc::channel();
    let closed2 = Arc::new(AtomicBool::new(false));
    let probe_closed2 = closed2.clone();
    let open2: Arc<OpenSink> = Arc::new(Box::new(move |_index, _rate| {
        Ok(Box::new(WaitProbeSink {
            entered: entered2_tx.clone(),
            woke: woke2_tx.clone(),
            closed: probe_closed2.clone(),
        }) as Box<dyn Sink>)
    }));
    let mut playout2 = Playout::start_with(None, open2).expect("second probe sink opens");
    entered2_rx.recv_timeout(Duration::from_secs(1)).unwrap();
    std::thread::sleep(Duration::from_millis(5));
    let stopped_at = Instant::now();
    playout2.revoke_and_stop();
    assert!(
        stopped_at.elapsed() < Duration::from_millis(100),
        "revoke_and_stop waited too long: {:?}",
        stopped_at.elapsed()
    );
    assert!(closed2.load(Ordering::SeqCst));
    assert!(!playout2.running());
}

#[test]
fn winout_stereo_layout_matches_480_frames_per_channel() {
    let mono = WinOut::layout_check(PLAYOUT_RATE, 1);
    assert_eq!(mono.channels, 1);
    assert_eq!(mono.samples_per_sec, 48_000);
    assert_eq!(mono.bits_per_sample, 16);
    assert_eq!(mono.block_align, 2);
    assert_eq!(mono.avg_bytes_per_sec, 96_000);
    assert_eq!(mono.buffer_count, 4);
    assert_eq!(mono.buffer_samples, 480);
    assert_eq!(mono.buffer_bytes, 960);

    let stereo = WinOut::layout_check(PLAYOUT_RATE, 2);
    assert_eq!(stereo.channels, 2);
    assert_eq!(stereo.samples_per_sec, 48_000);
    assert_eq!(stereo.bits_per_sample, 16);
    assert_eq!(stereo.block_align, 4);
    assert_eq!(stereo.avg_bytes_per_sec, 192_000);
    assert_eq!(stereo.buffer_count, 4);
    assert_eq!(stereo.buffer_samples, 480 * 2);
    assert_eq!(stereo.buffer_bytes, 480 * 2 * 2);

    assert!(WinOut::open_channels(WAVE_MAPPER, PLAYOUT_RATE, 0).is_err());
    assert!(WinOut::open_channels(WAVE_MAPPER, 0, 2).is_err());
}
