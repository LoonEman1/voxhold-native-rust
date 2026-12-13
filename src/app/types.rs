use super::*;

/// (id, body revision, reactions revision, date divider, grouped, unread,
/// attachment epoch). The last four force a re-measure when only grouping, a
/// divider or a server-side attachment deletion changes.
pub(super) type HistoryKey = (i64, i64, i64, String, bool, bool, u64, u64);

/// One in-flight send for a chat. The attempt number distinguishes two sends
/// of the same chat; the abort handle stops the runtime task on logout. The
/// plan snapshot lets an own `message.created`/`conversation.message` echo
/// complete the same attempt the HTTP answer would.
pub(super) struct PendingSend {
    pub(super) attempt: u64,
    pub(super) abort: tokio::task::AbortHandle,
    pub(super) plan: draft::SendPlan,
}

/// The unsent drafts of the account whose session expired in this process.
/// They are held only for the same canonical origin and user id; any other
/// sign-in, or an explicit logout, releases them with their temporary files.
pub(super) struct SavedDrafts {
    pub(super) origin: String,
    pub(super) user_id: i64,
    pub(super) drafts: draft::Shared,
}

/// One runtime preview request. The generation is the dialog preview scope; an
/// answer from a previous scope may not clear or replace the next request's
/// pending entry.
pub(super) struct PreviewAbort {
    pub(super) key: String,
    pub(super) dialog: u64,
    pub(super) generation: u64,
    pub(super) abort: tokio::task::AbortHandle,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ScrollbarDrag {
    /// Window-space top of the scrollbar track.
    pub(super) top: f32,
    /// Track height in logical pixels.
    pub(super) height: f32,
    /// Thumb height in logical pixels.
    pub(super) thumb: f32,
    /// Pointer offset inside the thumb.
    pub(super) grab: f32,
}

/// One open member context menu (`openMemberMenu` in Go). Every paint re-reads
/// the member and the current server role before enabling an action.
#[derive(Clone, Debug)]
pub(super) struct MemberMenu {
    pub(super) user_id: i64,
    pub(super) x: f32,
    pub(super) y: f32,
    pub(super) profile: Option<uuid::Uuid>,
    pub(super) profile_result: Option<Result<voxhold_api::Profile, String>>,
    pub(super) voice: bool,
    pub(super) confirm_block: bool,
    pub(super) confirm_ban: bool,
}

/// One open context menu. Only the id is authoritative: every paint re-reads
/// the row and its permissions from the current snapshot.
#[derive(Clone, Debug)]
pub(super) struct MessageMenu {
    pub(super) message_id: i64,
    pub(super) x: f32,
    pub(super) y: f32,
    pub(super) expanded: bool,
    pub(super) confirm_delete: bool,
}

/// A short operation in flight. The token guards pending/error state against
/// a late answer after a chat switch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ActionRequest {
    pub(super) chat: draft::ChatKey,
    pub(super) access: u64,
    pub(super) request: u64,
}

/// One reaction-only GET for a loaded personal message. A second event while
/// the GET is active only sets `again`; the completion starts one repeat.
#[derive(Clone, Debug)]
pub(super) struct ConversationReactionRequest {
    pub(super) request: u64,
    pub(super) again: bool,
}

/// One settings surface at a time, like the Go client's single `settings`
/// dialog. Opening another surface closes the current one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SettingsKind {
    Personal,
    Server,
    Channel,
    ChannelNotifications,
}

/// A visible settings control reachable by Tab. `None` keeps text inputs in
/// the traversal ring without giving them a mouse action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UpdateAction {
    Check,
    Download,
    Cancel,
    Install,
    Skip,
    Retry,
    ToggleAutoDownload,
    ToggleInstallNext,
}

#[derive(Clone, Debug)]
pub(super) enum SettingsAct {
    Close,
    Tab(usize),
    Personal(personal_settings::Action),
    Server(server_settings::Action),
    Channel(channel_settings::Action),
    Notifications(channel_settings::NotifAction),
    Update(UpdateAction),
}

#[derive(Clone, Debug)]
pub(super) struct ForwardState {
    pub(super) message_id: i64,
    pub(super) source: draft::ChatKey,
    pub(super) source_kind: &'static str,
    pub(super) request: u64,
    pub(super) destinations: Vec<voxhold_api::ForwardDestination>,
    pub(super) loading: bool,
    pub(super) sending: bool,
    pub(super) error: String,
    /// One `client_message_id` per `(destination kind, destination id)` while
    /// this dialog is open. A retry of a failed recipient repeats its key,
    /// while another recipient gets its own. The keys are dropped with the
    /// dialog on success or close, so a new dialog is a new operation.
    pub(super) keys: std::collections::HashMap<(String, i64), String>,
}

/// One cue the test sink captured instead of opening an audio device.
#[cfg(all(feature = "voxhold-media", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CueCall {
    pub(crate) cue: crate::ui_sounds::VoiceCue,
    pub(crate) volume: i64,
    pub(crate) output: String,
}

const DELETED_ID_LIMIT: usize = 4096;

/// Bounded FIFO set of deleted message ids so a long session never leaks
/// unboundedly while still rejecting late/stale echoes of recent deletions.
#[derive(Default)]
pub(super) struct BoundedDeletedIds {
    ids: std::collections::HashSet<i64>,
    order: std::collections::VecDeque<i64>,
}

impl BoundedDeletedIds {
    pub(super) fn contains(&self, id: &i64) -> bool {
        self.ids.contains(id)
    }

    pub(super) fn insert(&mut self, id: i64) -> bool {
        if !self.ids.insert(id) {
            return false;
        }
        self.order.push_back(id);
        while self.ids.len() > DELETED_ID_LIMIT {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.ids.remove(&oldest);
        }
        true
    }

    pub(super) fn clear(&mut self) {
        self.ids.clear();
        self.order.clear();
    }
}
