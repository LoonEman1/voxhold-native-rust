//! Receiver-track attachments for the software room mixer.
//!
//! `on_track` can fire at any time: at call entry, when a participant joins
//! later, or again for a track restored by a renegotiation. The WebRTC
//! callback only queues the receiver here. The media worker attaches it to the
//! `Playout` that is current at that moment, so a late track is never bound to
//! the mixer that existed when the call started.
//!
//! One track id owns at most one attachment task. A re-offered id replaces its
//! previous task instead of mixing the same receiver twice, and replacing the
//! mixer closes every task of the old one before attaching each known track to
//! the new one.

use super::*;
use libwebrtc::media_stream_track::RtcTrackState;
use tokio::task::JoinHandle;

/// Same bound as the per-participant source table; a misbehaving peer cannot
/// grow the pending queue without limit.
const MAX_TRACKS: usize = 64;

struct Attachment {
    task: JoinHandle<()>,
    /// Mixer generation the task pushes frames into. Tests read it to prove
    /// that a task follows a replacement instead of a stale mixer.
    #[cfg_attr(not(test), allow(dead_code))]
    mixer: u64,
    epoch: u64,
    epochs: EpochTable,
}

/// Receivers announced by `on_track`, keyed by track id.
#[derive(Default)]
pub(crate) struct TrackSet {
    /// Arrivals not attached yet: no playout was open, or the worker has not
    /// drained them. Never touched from the UI thread.
    pending: VecDeque<(String, RtcAudioTrack)>,
    /// Tracks that are still alive, used to rebuild the mixer after a swap.
    known: HashMap<String, RtcAudioTrack>,
    tasks: HashMap<String, Attachment>,
    /// Tasks closed by a mixer swap. Tests wait for these to finish, which is
    /// only true when they were really aborted.
    #[cfg(test)]
    retired: Vec<JoinHandle<()>>,
}

impl TrackSet {
    /// Queue a receiver announced by `on_track`.
    pub(crate) fn offer(&mut self, track_id: String, track: RtcAudioTrack) {
        if track.state() == RtcTrackState::Ended {
            // A track can end while the mixer is absent; reattaching it later
            // would only create a stream that immediately finishes.
            return;
        }
        if self.pending.len() >= MAX_TRACKS {
            self.pending.pop_front();
        }
        self.pending.push_back((track_id, track));
    }

    /// Drop handles whose stream ended on its own. The task already removed
    /// the source from the mixer, so the id must not be reattached later.
    pub(crate) fn prune(&mut self) -> Vec<String> {
        let ended: Vec<String> = self
            .tasks
            .iter()
            .filter(|(_, attachment)| attachment.task.is_finished())
            .map(|(id, _)| id.clone())
            .collect();
        for id in &ended {
            self.tasks.remove(id);
            self.known.remove(id);
        }
        ended
    }

    /// Track ids currently owned by live attachment tasks or waiting to attach.
    pub(crate) fn active_ids(&self) -> std::collections::HashSet<String> {
        let mut ids: std::collections::HashSet<String> = self.tasks.keys().cloned().collect();
        ids.extend(
            self.known
                .iter()
                .filter(|(_, track)| track.state() == RtcTrackState::Live)
                .map(|(id, _)| id.clone()),
        );
        ids.extend(
            self.pending
                .iter()
                .filter(|(_, track)| track.state() == RtcTrackState::Live)
                .map(|(id, _)| id.clone()),
        );
        ids
    }

    /// Attach every queued receiver to `playout`. A re-offered id closes its
    /// previous task first, so both tracks are never mixed at the same time.
    pub(crate) fn pump(&mut self, playout: &Playout, runtime: &tokio::runtime::Handle) {
        self.prune();
        while let Some((id, track)) = self.pending.pop_front() {
            self.attach_one(id, track, playout, runtime);
        }
    }

    /// Rebuild all attachments after the mixer was replaced: close the tasks
    /// of the old mixer first, then attach each active track exactly once.
    pub(crate) fn reattach(&mut self, playout: &Playout, runtime: &tokio::runtime::Handle) {
        self.prune();
        let ids: Vec<String> = self.tasks.keys().cloned().collect();
        for id in ids {
            self.close(&id);
        }
        // A queued arrival is newer than the handle that was known before.
        while let Some((id, track)) = self.pending.pop_front() {
            self.known.insert(id, track);
        }
        // A track may have ended while the mixer was absent (ADM fallback,
        // suspend). Its task is gone, so drop it instead of reviving an idle
        // stream. The `on_track` callback is not repeated for it.
        self.known
            .retain(|_, track| track.state() == RtcTrackState::Live);
        let active: Vec<(String, RtcAudioTrack)> = self
            .known
            .iter()
            .map(|(id, track)| (id.clone(), track.clone()))
            .collect();
        for (id, track) in active {
            self.attach_one(id, track, playout, runtime);
        }
    }

    /// Close every task but remember the tracks: a resume attaches them again
    /// to the next mixer instead of waiting for another `on_track`.
    pub(crate) fn detach(&mut self) {
        let ids: Vec<String> = self.tasks.keys().cloned().collect();
        for id in ids {
            self.close(&id);
        }
    }

    /// The single attachment path shared by new arrivals and restored tracks.
    fn attach_one(
        &mut self,
        id: String,
        track: RtcAudioTrack,
        playout: &Playout,
        runtime: &tokio::runtime::Handle,
    ) {
        self.close(&id);
        if track.state() == RtcTrackState::Ended {
            self.known.remove(&id);
            return;
        }
        // A track that was disabled via `set_enabled(false)` while software
        // playout was suspended or retrying must be re-enabled on attach.
        track.set_enabled(true);
        self.known.insert(id.clone(), track.clone());
        let epochs = playout.epochs().clone();
        let epoch = epochs.activate(&id);
        let task = playout
            .clip()
            .attach_with_epoch(id.clone(), epoch, track, runtime.clone());
        self.tasks.insert(
            id,
            Attachment {
                task,
                mixer: playout.serial(),
                epoch,
                epochs,
            },
        );
    }

    fn close(&mut self, track_id: &str) {
        if let Some(attachment) = self.tasks.remove(track_id) {
            attachment.epochs.revoke(track_id, attachment.epoch);
            attachment.task.abort();
            #[cfg(test)]
            self.retired.push(attachment.task);
        }
    }

    /// Live attachment tasks. This is read by the diagnostics report, so it is
    /// not test-only: one receiver must own at most one entry.
    pub(crate) fn len(&self) -> usize {
        self.tasks.len()
    }

    #[cfg(test)]
    pub(crate) fn known_len(&self) -> usize {
        self.known.len()
    }

    #[cfg(test)]
    pub(crate) fn attached_to(&self, track_id: &str) -> Option<u64> {
        self.tasks.get(track_id).map(|attachment| attachment.mixer)
    }

    #[cfg(test)]
    pub(crate) fn test_remove(&mut self, track_id: &str) {
        self.close(track_id);
        self.known.remove(track_id);
        self.pending.retain(|(id, _)| id != track_id);
    }

    #[cfg(test)]
    pub(crate) fn retired(&self) -> &[JoinHandle<()>] {
        &self.retired
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_drops_a_finished_attachment_task() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let task = runtime.spawn(async {});
        let deadline = Instant::now() + Duration::from_secs(1);
        while !task.is_finished() && Instant::now() < deadline {
            runtime.block_on(tokio::task::yield_now());
        }
        assert!(task.is_finished(), "the task must end before pruning");

        let mut tracks = TrackSet::default();
        tracks.tasks.insert(
            "done".into(),
            Attachment {
                task,
                mixer: 1,
                epoch: 1,
                epochs: EpochTable::default(),
            },
        );
        tracks.prune();
        assert!(
            tracks.tasks.is_empty(),
            "a finished attachment is not kept forever"
        );
    }
}
