//! Per-installation stream preferences beside the workspace layout.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Mutex,
};

use super::*;

/// The codec the previous picker left behind. The wire value is the website's
/// `StreamPreferences.codec` (`auto` or one of the SDR codec names), so the same
/// file stays readable by both clients. Unknown or missing values fall back to
/// `Auto` instead of discarding the other preferences.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum CodecPreference {
    #[default]
    Auto,
    Explicit(Codec),
}

impl CodecPreference {
    fn wire(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Explicit(codec) => codec.wire(),
        }
    }

    fn parse(value: &str) -> Self {
        Codec::parse(value).map_or(Self::Auto, Self::Explicit)
    }

    fn from_intent(intent: CodecIntent) -> Self {
        match intent {
            CodecIntent::Auto => Self::Auto,
            CodecIntent::Explicit(codec) => Self::Explicit(codec),
        }
    }
}

impl serde::Serialize for CodecPreference {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.wire())
    }
}

impl<'de> serde::Deserialize<'de> for CodecPreference {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = <serde_json::Value as serde::Deserialize>::deserialize(deserializer)?;
        Ok(value.as_str().map_or(Self::Auto, Self::parse))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub(crate) struct ViewerAudioPrefs {
    pub percent: u16,
    pub muted: bool,
}

impl Default for ViewerAudioPrefs {
    fn default() -> Self {
        Self {
            percent: 100,
            muted: false,
        }
    }
}

impl ViewerAudioPrefs {
    pub(crate) fn clamped(self) -> Self {
        Self {
            percent: self
                .percent
                .min(voxhold_media::viewer_audio::MAX_STREAM_VOLUME_PERCENT),
            muted: self.muted,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub(super) struct StreamPreferences {
    quality: Quality,
    codec: CodecPreference,
    audio_enabled: bool,
    audio_scope: AudioScope,
    #[serde(default)]
    pub(crate) viewer_audio: ViewerAudioPrefs,
}

impl Default for StreamPreferences {
    fn default() -> Self {
        Self {
            quality: Quality::default(),
            codec: CodecPreference::Auto,
            audio_enabled: false,
            audio_scope: AudioScope::EverythingExceptSelf,
            viewer_audio: ViewerAudioPrefs::default(),
        }
    }
}

impl StreamPreferences {
    #[cfg(test)]
    fn load(path: Option<&Path>) -> Self {
        Self::load_with_migration(path).0
    }

    /// Load the file and report whether a legacy whole-device value was
    /// migrated. The flag is what lets `Drop` rewrite a generation-0 file only
    /// for that migration, never for an ordinary exit.
    fn load_with_migration(path: Option<&Path>) -> (Self, bool) {
        let mut prefs: Self = path
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        prefs.quality = prefs.quality.clamped();
        prefs.viewer_audio = prefs.viewer_audio.clamped();
        // A legacy whole-device value has no source kind recorded in the file.
        // The ordinary picker opens on a monitor, so migrate it to that kind's
        // default at load.
        let migrated = prefs.audio_scope == AudioScope::Device;
        if migrated {
            prefs.audio_scope = AudioScope::for_source_kind(SourceKind::Monitor);
        }
        (prefs, migrated)
    }

    fn read_picker(picker: &ScreenShareUi) -> Self {
        Self {
            quality: picker.quality().clamped(),
            codec: CodecPreference::from_intent(picker.codec),
            audio_enabled: picker.audio_enabled,
            // A legacy `Device` value is never written again: the saved scope
            // is the one the selected source kind really captures.
            audio_scope: picker.effective_audio_scope(picker.kind),
            viewer_audio: ViewerAudioPrefs::default(),
        }
    }

    fn apply(self, picker: &mut ScreenShareUi) {
        picker.resolution = self.quality.resolution;
        picker.fps = self.quality.fps;
        picker.bitrate_kbps = self.quality.bitrate_kbps;
        picker.audio_bitrate_kbps = self.quality.audio_bitrate_kbps;
        picker.audio_enabled = self.audio_enabled;
        picker.audio_scope = self.audio_scope;
        picker.audio_scope = picker.effective_audio_scope(picker.kind);
        // A saved explicit codec is restored only while this build can encode
        // it. Otherwise the picker falls back to Auto and says why, instead of
        // restoring an inert item the user would have to fix on every start.
        picker.codec = match self.codec {
            CodecPreference::Auto => CodecIntent::Auto,
            CodecPreference::Explicit(codec) => match picker.codec_availability(codec) {
                Ok(()) => CodecIntent::Explicit(codec),
                Err(reason) => {
                    let reason = reason.trim_end_matches('.');
                    picker.error = format!(
                        "Сохранённый кодек {} недоступен: {reason}. Выбран «Автоматически».",
                        codec.label()
                    );
                    CodecIntent::Auto
                }
            },
        };
    }
}

#[derive(Clone, Default)]
pub(crate) struct StreamPrefsStore(Rc<StoredPreferences>);

#[derive(Default)]
struct StoredPreferences {
    path: Option<PathBuf>,
    prefs: Cell<StreamPreferences>,
    writes: Arc<PreferenceWrites>,
    /// The load replaced a legacy whole-device value. Only this migration may
    /// flush a generation-0 file on exit.
    migrated_device_scope: bool,
}

#[derive(Default)]
struct PreferenceWrites {
    requested: AtomicU64,
    saved: Mutex<u64>,
}

impl PreferenceWrites {
    fn save(&self, generation: u64, path: &Path, prefs: StreamPreferences) {
        let mut saved = self.saved.lock().unwrap_or_else(|error| error.into_inner());
        // A strictly older generation must not overwrite a newer value, and an
        // already-saved generation must not be rewritten on an ordinary exit.
        // Generation 0 is the one exception: it is the legacy-device migration
        // that has never produced a write of its own.
        if generation < *saved
            || (generation == *saved && generation != 0)
            || generation != self.requested.load(Ordering::Acquire)
        {
            return;
        }
        let result = serde_json::to_vec_pretty(&prefs)
            .map_err(std::io::Error::other)
            .and_then(|bytes| crate::instance_prefs::write_atomic(path, &bytes));
        match result {
            Ok(()) => *saved = generation,
            Err(error) => eprintln!(
                "Не удалось сохранить настройки трансляции: {}",
                error.kind()
            ),
        }
    }
}

impl StreamPrefsStore {
    pub(crate) fn with_layout(layout: Option<&Path>) -> Self {
        let path = layout.map(|path| {
            let mut name = path.as_os_str().to_owned();
            name.push(".stream.json");
            PathBuf::from(name)
        });
        let (prefs, migrated_device_scope) =
            StreamPreferences::load_with_migration(path.as_deref());
        Self(Rc::new(StoredPreferences {
            path,
            prefs: Cell::new(prefs),
            writes: Arc::default(),
            migrated_device_scope,
        }))
    }

    fn viewer_audio(&self) -> ViewerAudioPrefs {
        self.0.prefs.get().viewer_audio.clamped()
    }

    #[cfg(test)]
    pub(crate) fn save_viewer_audio_file(
        path: &Path,
        percent: u16,
        muted: bool,
    ) -> std::io::Result<()> {
        let (mut prefs, _) = StreamPreferences::load_with_migration(Some(path));
        prefs.viewer_audio = ViewerAudioPrefs { percent, muted }.clamped();
        let bytes = serde_json::to_vec_pretty(&prefs).map_err(std::io::Error::other)?;
        crate::instance_prefs::write_atomic(path, &bytes)
    }

    #[cfg(test)]
    pub(crate) fn load_viewer_audio_file(path: &Path) -> (u16, bool) {
        let audio = StreamPreferences::load_with_migration(Some(path))
            .0
            .viewer_audio
            .clamped();
        (audio.percent, audio.muted)
    }

    fn set_publish(&self, mut prefs: StreamPreferences, cx: &mut Context<VoicePanel>) {
        // Publish edits must never clobber the independent viewer audio state.
        prefs.viewer_audio = self.0.prefs.get().viewer_audio.clamped();
        self.set(prefs, cx);
    }

    fn save_viewer_audio(&self, viewer_audio: ViewerAudioPrefs, cx: &mut Context<VoicePanel>) {
        let mut next = self.0.prefs.get();
        next.viewer_audio = viewer_audio.clamped();
        self.set(next, cx);
    }

    fn set(&self, prefs: StreamPreferences, cx: &mut Context<VoicePanel>) {
        if self.0.prefs.replace(prefs) == prefs {
            return;
        }
        let Some(path) = self.0.path.clone() else {
            return;
        };
        let generation = self.0.writes.requested.fetch_add(1, Ordering::AcqRel) + 1;
        let writes = self.0.writes.clone();
        cx.background_spawn(async move { writes.save(generation, &path, prefs) })
            .detach();
    }
}

impl Drop for StoredPreferences {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            // A queued write can still be pending when the window exits. An
            // ordinary generation-0 exit has already saved the file (or never
            // touched it), so only the legacy-device migration forces that
            // write; `save` itself refuses to rewrite an equal generation.
            let generation = self.writes.requested.load(Ordering::Acquire);
            if generation == 0 && !self.migrated_device_scope {
                return;
            }
            self.writes.save(generation, path, self.prefs.get());
        }
    }
}

impl VoicePanel {
    pub(crate) fn set_stream_preferences(&mut self, store: StreamPrefsStore) {
        self.stream_preferences = store;
        self.apply_viewer_audio_preferences();
    }

    pub(super) fn load_stream_preferences(&mut self) {
        self.screen.pending_preferences = None;
        self.stream_preferences
            .0
            .prefs
            .get()
            .apply(&mut self.screen);
    }

    pub(super) fn remember_stream_preferences(&mut self, cx: &mut Context<Self>) {
        self.stream_preferences
            .set_publish(StreamPreferences::read_picker(&self.screen), cx);
    }

    pub(super) fn stage_live_preferences(&mut self, request: PublishRequest) {
        let prefs = self.live_preferences();
        self.screen.pending_preferences = Some((request, prefs));
    }

    pub(super) fn remember_live_preferences(&mut self, cx: &mut Context<Self>) {
        let prefs = self.live_preferences();
        self.stream_preferences.set_publish(prefs, cx);
    }

    pub(in crate::voice_panel) fn remember_viewer_audio(&mut self, cx: &mut Context<Self>) {
        self.stream_preferences.save_viewer_audio(
            ViewerAudioPrefs {
                percent: self.stream_audio.percent,
                muted: self.stream_audio.muted,
            }
            .clamped(),
            cx,
        );
    }

    pub(in crate::voice_panel) fn apply_viewer_audio_preferences(&mut self) {
        let audio = self.stream_preferences.viewer_audio();
        self.stream_audio.percent = audio.percent;
        self.stream_audio.muted = audio.muted;
    }

    /// Preferences read from the live dialog. A smaller source may be on air at
    /// a fallback resolution: an FPS, bitrate or codec edit must keep the saved
    /// resolution preference instead of lowering it to the applied one.
    fn live_preferences(&self) -> StreamPreferences {
        let mut prefs = StreamPreferences::read_picker(&self.screen);
        if self
            .screen
            .sharing
            .confirmed
            .as_ref()
            .is_some_and(|live| live.quality.resolution == prefs.quality.resolution)
        {
            prefs.quality.resolution = self.stream_preferences.0.prefs.get().quality.resolution;
        }
        prefs
    }

    pub(in crate::voice_panel) fn save_confirmed_stream_preferences(
        &mut self,
        cx: &mut Context<Self>,
    ) {
        let Some((request, _)) = &self.screen.pending_preferences else {
            return;
        };
        if self.screen.sharing.phase == Phase::Live
            && self
                .screen
                .sharing
                .confirmed
                .as_ref()
                .is_some_and(|confirmed| {
                    // `change_to` compares the scope each side really captures,
                    // so a legacy confirmed `Device` does not block the save.
                    request.source.identity() == confirmed.source.identity()
                        && request.change_to(&confirmed.request()) == QualityChange::Unchanged
                })
        {
            if let Some((_, prefs)) = self.screen.pending_preferences.take() {
                self.stream_preferences.set_publish(prefs, cx);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_preferences_round_trip_and_older_writes_cannot_overwrite_them() {
        let dir = tempfile_for_test();
        let path = dir.join("layout.json.stream.json");
        let latest = StreamPreferences {
            quality: Quality {
                resolution: Resolution::P2160,
                fps: 180,
                bitrate_kbps: 14_000,
                audio_bitrate_kbps: 256,
            },
            codec: CodecPreference::Explicit(Codec::Av1),
            audio_enabled: true,
            audio_scope: AudioScope::WindowApplication,
            viewer_audio: ViewerAudioPrefs::default(),
        };
        let writes = PreferenceWrites::default();
        writes.requested.store(2, Ordering::Release);
        writes.save(2, &path, latest);
        writes.save(1, &path, StreamPreferences::default());
        assert_eq!(StreamPreferences::load(Some(&path)), latest);
        let stored = std::fs::read_to_string(&path).unwrap();
        assert!(stored.contains("\"codec\": \"av1\""), "{stored}");
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_dir(dir);
    }

    #[test]
    fn a_selected_codec_is_remembered_and_restored() {
        let mut picker = ScreenShareUi::default();
        picker.codec = CodecIntent::Explicit(Codec::Vp9);
        let prefs = StreamPreferences::read_picker(&picker);
        assert_eq!(prefs.codec, CodecPreference::Explicit(Codec::Vp9));
        let json = serde_json::to_string(&prefs).unwrap();
        assert!(json.contains("\"codec\":\"vp9\""), "{json}");

        let mut reopened = ScreenShareUi::default();
        reopened.test_codec_availability = Some(vec![(Codec::Vp9, None)]);
        prefs.apply(&mut reopened);
        assert_eq!(reopened.codec, CodecIntent::Explicit(Codec::Vp9));
        assert!(reopened.error.is_empty());
    }

    #[test]
    fn a_missing_or_unknown_saved_codec_falls_back_to_auto() {
        // The previous file format had no codec field at all.
        let older: StreamPreferences = serde_json::from_str("{}").unwrap();
        assert_eq!(older.codec, CodecPreference::Auto);
        // A value this build does not know must not discard the whole file.
        let unknown: StreamPreferences = serde_json::from_str(r#"{"codec":"hevc"}"#).unwrap();
        assert_eq!(unknown.codec, CodecPreference::Auto);

        let invalid: StreamPreferences =
            serde_json::from_str(r#"{"codec":null,"audio_enabled":true}"#).unwrap();
        assert_eq!(invalid.codec, CodecPreference::Auto);
        assert!(invalid.audio_enabled);
    }

    #[test]
    fn an_unavailable_saved_codec_restores_auto_with_the_reason() {
        const REASON: &str = "Кодировщик VP9 отсутствует в этой сборке WebRTC.";
        let prefs = StreamPreferences {
            codec: CodecPreference::Explicit(Codec::Vp9),
            ..Default::default()
        };
        let mut picker = ScreenShareUi::default();
        picker.test_codec_availability =
            Some(vec![(Codec::H264, None), (Codec::Vp9, Some(REASON.into()))]);
        prefs.apply(&mut picker);
        assert_eq!(
            picker.codec,
            CodecIntent::Auto,
            "an unencodable saved codec is not restored as an inert choice"
        );
        assert!(picker.error.contains("VP9"), "{}", picker.error);
        assert!(
            picker.error.contains(REASON.trim_end_matches('.')),
            "the reason must reach the dialog: {}",
            picker.error
        );
    }

    #[test]
    fn a_legacy_device_scope_is_recalculated_by_source_kind() {
        let prefs = StreamPreferences {
            audio_scope: AudioScope::Device,
            ..Default::default()
        };
        let mut picker = ScreenShareUi::default();
        picker.kind = SourceKind::Monitor;
        prefs.apply(&mut picker);
        assert_eq!(
            picker.audio_scope,
            AudioScope::EverythingExceptSelf,
            "a legacy whole-device value becomes the monitor scope"
        );
        assert_eq!(
            StreamPreferences::read_picker(&picker).audio_scope,
            AudioScope::EverythingExceptSelf,
            "the legacy value is never written again"
        );

        picker.kind = SourceKind::Window;
        prefs.apply(&mut picker);
        assert_eq!(
            picker.audio_scope,
            AudioScope::WindowApplication,
            "the same old file becomes the window process scope"
        );
        assert_eq!(
            StreamPreferences::read_picker(&picker).audio_scope,
            AudioScope::WindowApplication
        );
    }

    #[test]
    fn a_legacy_device_file_is_normalized_on_disk_without_starting_a_share() {
        let dir = tempfile_for_test();
        let layout = dir.join("layout.json");
        let path = dir.join("layout.json.stream.json");
        std::fs::write(&path, br#"{"audio_enabled":true,"audio_scope":"Device"}"#).unwrap();

        {
            let store = StreamPrefsStore::with_layout(Some(&layout));
            assert_eq!(
                store.0.prefs.get().audio_scope,
                AudioScope::EverythingExceptSelf,
                "load migrates the legacy value before the picker reads it"
            );
            // The store is dropped without opening or starting a share.
        }

        assert_eq!(
            StreamPreferences::load(Some(&path)).audio_scope,
            AudioScope::EverythingExceptSelf,
            "the default kind scope survives a close without a share"
        );
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            !raw.contains("Device"),
            "the legacy value is never written again: {raw}"
        );

        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_dir(dir);
    }

    #[test]
    fn an_ordinary_exit_does_not_rewrite_an_already_saved_file() {
        let dir = tempfile_for_test();
        let layout = dir.join("layout.json");
        let path = dir.join("layout.json.stream.json");
        // `sentinel` is an unknown field: serde ignores it on load, but a
        // rewrite of the file drops it, so its presence proves `Drop` was a
        // no-op for this ordinary exit.
        std::fs::write(
            &path,
            br#"{"audio_scope":"EverythingExceptSelf","sentinel":"keep"}"#,
        )
        .unwrap();

        {
            let _store = StreamPrefsStore::with_layout(Some(&layout));
        }

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            raw.contains("sentinel"),
            "an already-saved file must not be rewritten on exit: {raw}"
        );

        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_dir(dir);
    }

    fn tempfile_for_test() -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("voxhold-stream-prefs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        dir
    }
}
