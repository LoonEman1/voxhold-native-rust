//! Event-driven work of the voice panel.
//!
//! The panel used to poll every 100 ms for its whole lifetime. Now three tasks
//! cover three separate reasons to run, and two of them are real deadlines:
//!
//! - [`spawn`] waits on the panel's shared wake and polls only when the media
//!   runtime published something: an update (speaking level, reconnect, a
//!   stream error, a screen snapshot), a prepared player picture or a local
//!   preview. In an idle call the task sleeps and the panel never polls.
//! - [`spawn_clock`] is the one-second live-clock tick. It polls only while a
//!   painted card shows a running stream or a call exists (a handle or a call
//!   channel); after Leave/Stop or with an empty room it keeps sleeping
//!   without polling. A watcher who is not in the call still needs this tick,
//!   because the room list keeps the M:SS label of a foreign stream alive, but
//!   only while the window is not minimized: a hidden label needs no repaint,
//!   and activation wakes the panel for the current second.
//! - `arm_frame_deadline` is an on-demand burst-coalescing timer. Between
//!   `watch` and `close_player`, incoming decoded frames wake the panel at the
//!   stream's natural FPS; only if two frames arrive within [`FRAME_INTERVAL`]
//!   does a one-shot timer wait out the remaining interval before taking the
//!   latest frame. Nothing runs when idle or when the window is minimized.
//!
//! Every task ends when the panel entity is gone or an update fails, so a
//! closed window cannot leave a task polling a freed entity. The clock and the
//! player task have their own deadlines, but the event task has no timer: an
//! idle panel that is released wakes it once through [`VoicePanel::drop`], it
//! sees the failed upgrade and ends.

use super::*;
use std::time::{Duration, Instant};
use voxhold_media::runtime::StreamFrame;

/// The live clock and the fallback tick of an active call.
pub(super) const CLOCK_INTERVAL: Duration = Duration::from_secs(1);
/// Minimum interval between player frame paints (~250 FPS cap for instantaneous
/// burst coalescing while allowing 60/120/144/165/180/240 FPS streams 1:1).
pub(super) const FRAME_INTERVAL: Duration = Duration::from_millis(4);

/// The number of event tasks that have not finished. A production build
/// compiles it to a zero-sized value, so the task carries no extra state; a
/// test reads the counter after releasing the panel to prove that nothing is
/// left parked.
#[derive(Clone, Default)]
pub(super) struct EventTasks {
    #[cfg(test)]
    count: Arc<std::sync::atomic::AtomicUsize>,
}

impl EventTasks {
    /// Enter one event task. The guard counts it until the loop ends or the
    /// executor drops the future.
    fn enter(&self) -> EventTaskGuard {
        #[cfg(test)]
        self.count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        EventTaskGuard {
            #[cfg(test)]
            count: self.count.clone(),
        }
    }

    /// Handle to the live count that stays readable after the panel is gone.
    #[cfg(test)]
    pub(super) fn running(&self) -> Arc<std::sync::atomic::AtomicUsize> {
        self.count.clone()
    }
}

/// Lives exactly as long as one event task.
struct EventTaskGuard {
    #[cfg(test)]
    count: Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(test)]
impl Drop for EventTaskGuard {
    fn drop(&mut self) {
        self.count
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Wait for the media runtime's wake, then poll once.
pub(super) fn spawn(
    wake: Arc<Notify>,
    tasks: EventTasks,
    window: &mut Window,
    cx: &mut Context<VoicePanel>,
) {
    cx.spawn_in(window, async move |this, cx| {
        let _live = tasks.enter();
        loop {
            // Await first: the wake keeps a permit when it fires before this
            // future is polled, so a push between two polls is never lost.
            wake.notified().await;
            let Some(entity) = this.upgrade() else { break };
            if entity
                .update_in(cx, |panel, window, cx| panel.poll(window, cx))
                .is_err()
            {
                break;
            }
        }
    })
    .detach();
}

/// The one-second live clock. A call without a handle still ticks the clock,
/// and so does a painted room list with a running stream; an idle panel does
/// not poll at all, and a minimized window drops the stream reason.
pub(super) fn spawn_clock(window: &mut Window, cx: &mut Context<VoicePanel>) {
    let executor = cx.background_executor().clone();
    cx.spawn_in(window, async move |this, cx| loop {
        executor.timer(CLOCK_INTERVAL).await;
        let Some(entity) = this.upgrade() else { break };
        let updated = entity.update_in(cx, |panel, window, cx| {
            if panel.live_clock_due(window) {
                panel.poll(window, cx);
            }
        });
        if updated.is_err() {
            break;
        }
    })
    .detach();
}

impl Drop for VoicePanel {
    fn drop(&mut self) {
        // The event task has no timer. Without this wake a panel that ends in
        // idle would leave the task parked for the rest of the app lifetime.
        // The woken task upgrades its weak handle, sees `None` and ends; it
        // never touches the freed panel. `notify_one` neither blocks nor
        // panics.
        self.wake.notify_one();
    }
}

/// One-shot coalescing timer when a frame arrives before [`FRAME_INTERVAL`]
/// has elapsed since the previous paint. If `epoch` has moved or the window
/// was minimized, the wakeup is ignored without polling.
fn arm_frame_deadline(
    epoch: u64,
    delay: Duration,
    window: &mut Window,
    cx: &mut Context<VoicePanel>,
) {
    let executor = cx.background_executor().clone();
    cx.spawn_in(window, async move |this, cx| {
        executor.timer(delay).await;
        let Some(entity) = this.upgrade() else { return };
        let _ = entity.update_in(cx, |panel, window, cx| {
            if panel.frame_ticker != epoch {
                return;
            }
            panel.frame_deadline_armed = false;
            if panel.watching_selection.is_some() && !panel.window_minimized(window) {
                panel.poll(window, cx);
            }
        });
    })
    .detach();
}

impl VoicePanel {
    pub(crate) fn take_leaf_only_repaint(&mut self) -> bool {
        std::mem::replace(&mut self.leaf_only_repaint, false)
    }

    pub(super) fn sync_video_pause(&mut self, window: &Window) {
        #[cfg(feature = "voxhold-media")]
        if let Some(handle) = &self.handle {
            let paused = self.window_minimized(window);
            if self.last_video_paused == Some(paused) {
                return;
            }
            let _ = handle.set_video_paused(paused);
            self.last_video_paused = Some(paused);
        }
        #[cfg(not(feature = "voxhold-media"))]
        let _ = window;
    }

    /// Window activation: an activated window resumes the player deadline at
    /// once, a deactivated or minimized one releases a held push-to-talk key
    /// and syncs screen preview demand so hidden/minimized windows stop capture.
    pub(super) fn window_activation(&mut self, active: bool, window: &Window) {
        if active {
            self.wake.notify_one();
        } else {
            self.release_push_to_talk();
        }
        if !active || self.window_minimized(window) {
            self.sync_screen_preview_demand(window);
        }
        self.sync_video_pause(window);
    }

    /// Window was hidden to tray: release PTT and clear GPU/preview demand.
    pub(crate) fn on_window_hidden(&mut self, window: &Window) {
        self.window_activation(false, window);
        self.sync_screen_preview_demand(window);
        #[cfg(feature = "voxhold-media")]
        if let Some(handle) = &self.handle {
            if self.last_video_paused != Some(true) {
                let _ = handle.set_video_paused(true);
                self.last_video_paused = Some(true);
            }
        }
    }

    /// Window was restored from tray: resume player/preview wakes when visible.
    pub(crate) fn on_window_shown(&mut self, active: bool, window: &Window) {
        self.window_activation(active, window);
        self.sync_screen_preview_demand(window);
        self.sync_video_pause(window);
        self.wake.notify_one();
    }

    /// One poll, serialized by the GPUI entity update. The event task, the
    /// clock and the frame deadline all call this; no two polls run at once
    /// on the UI thread, so one update is applied and one picture taken.
    pub(super) fn poll(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(test)]
        {
            self.polls = self.polls.saturating_add(1);
        }
        self.sync_pip(window);
        self.sync_video_pause(window);
        self.sync_viewport();
        let clock_changed = self.live_clock_changed(window);
        if self.handle.is_none() {
            if clock_changed {
                cx.notify();
            }
            return;
        }
        let mut changed = clock_changed;
        let mut updates = Vec::new();
        while let Some(update) = self.handle.as_ref().and_then(VoiceHandle::try_update) {
            updates.push(update);
        }
        // The frame deadline is measured on the executor clock, so the test
        // dispatcher advances it with its fake timers.
        let frame = self.take_frame_if_due(window, cx, cx.background_executor().now());
        for update in updates {
            changed |= self.apply_update(update, window, cx);
        }
        self.watch_after_join(window, cx);
        let mut leaf_notified = false;
        if let Some(frame) = frame {
            if self.watching_selection != Some(frame.selection) {
                // A frame that was already in the last-value slot when the
                // user switched selections belongs to the old player.
            } else if let Some(buffer) =
                image::RgbaImage::from_raw(frame.width, frame.height, frame.bgra)
            {
                let image = Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(
                    buffer
                )]));
                let was_none = self.frame.is_none();
                self.set_player_frame(window, image);
                self.player_canvas.update(cx, |_, cx| cx.notify());
                if was_none {
                    changed = true;
                } else {
                    leaf_notified = true;
                }
            }
        }
        // The demand follows the phase this poll just applied, not the one the
        // previous frame painted. A Stop answer clears the card in the same
        // tick; syncing before the updates would ask for one more capture
        // interval of a preview nobody shows.
        self.sync_screen_preview_demand(window);
        let had_preview = self.screen.preview.is_some();
        if self.take_screen_preview(window) {
            self.preview_canvas.update(cx, |_, cx| cx.notify());
            if !had_preview {
                changed = true;
            } else {
                leaf_notified = true;
            }
        }
        if changed {
            self.leaf_only_repaint = false;
            cx.notify();
        } else if leaf_notified {
            self.leaf_only_repaint = true;
        }
    }

    /// Take one prepared player picture if its coalescing floor passed.
    /// `take_frame` also asks for the next picture, so 60/120/144/180+ FPS
    /// streams pace directly on incoming frames; only rapid bursts within
    /// [`FRAME_INTERVAL`] arm a one-shot coalescing timer.
    fn take_frame_if_due(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        now: Instant,
    ) -> Option<StreamFrame> {
        if self.watching_selection.is_none() || self.window_minimized(window) {
            return None;
        }
        if let Some(last) = self.last_frame_at {
            let elapsed = now.saturating_duration_since(last);
            if elapsed < FRAME_INTERVAL {
                if !self.frame_deadline_armed
                    && self.handle.as_ref().is_some_and(VoiceHandle::has_frame)
                {
                    self.frame_deadline_armed = true;
                    arm_frame_deadline(self.frame_ticker, FRAME_INTERVAL - elapsed, window, cx);
                }
                return None;
            }
        }
        let frame = self.handle.as_ref()?.take_frame();
        if frame.is_some() {
            self.last_frame_at = Some(now);
        }
        frame
    }

    /// Whether the window is minimized. The real answer needs a platform
    /// handle that the GPUI test window does not have, so tests may override
    /// it; production always asks [`crate::window_state::is_minimized`].
    pub(super) fn window_minimized(&self, window: &Window) -> bool {
        #[cfg(test)]
        if let Some(minimized) = self.test_minimized {
            return minimized;
        }
        crate::window_state::is_minimized(window)
    }
}
