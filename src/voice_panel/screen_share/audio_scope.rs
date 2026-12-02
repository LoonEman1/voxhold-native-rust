//! Audio-scope rules of the screen picker.
//!
//! The scope follows the source kind; it is not a separate user choice in the
//! normal picker. A window captures the process tree of that window, a monitor
//! captures the default endpoint except this client. Both are process loopback
//! scopes (`Windows 10 build 20348+` or Windows 11); the endpoint fallback is
//! not offered because it would publish the room voice and the player back to
//! the viewers.

use super::*;
use voxhold_media::system_audio::AudioScope;

pub(super) const WINDOW_LABEL: &str = "Звук этого приложения";
pub(super) const EXCLUDE_LABEL: &str = "Системный звук без Voxhold";

pub(super) const WINDOW_SENTENCE: &str =
    "Захватываются процессы выбранного окна через Windows process loopback. Дочерние процессы входят в дерево; если приложение выводит звук в общем процессе браузера, отделить одну вкладку этим способом нельзя. Если Windows не поддерживает process loopback, запуск завершится ошибкой.";
pub(super) const EXCLUDE_SENTENCE: &str =
    "Захватывается весь звук устройства вывода, кроме процессов Voxhold. Внешний микшер может снова вывести голос комнаты или плеер в системный звук; для отдельной игры выберите её окно. Если Windows не поддерживает process loopback, запуск завершится ошибкой, а не переходом на весь звук устройства.";

/// The only scope of one source kind. A legacy saved `Device` value is read
/// compatibly and recalculated to this value before a request is built.
pub(super) fn default_audio_scope(kind: SourceKind) -> AudioScope {
    match kind {
        SourceKind::Window => AudioScope::WindowApplication,
        SourceKind::Monitor => AudioScope::EverythingExceptSelf,
    }
}

/// The label under the audio toggle. The scope is not a second choice.
pub(super) fn audio_scope_label(kind: SourceKind) -> &'static str {
    match kind {
        SourceKind::Window => WINDOW_LABEL,
        SourceKind::Monitor => EXCLUDE_LABEL,
    }
}

impl ScreenShareUi {
    pub(in crate::voice_panel) fn reset_audio_scope(&mut self, kind: SourceKind) {
        self.audio_scope = default_audio_scope(kind);
    }

    /// The scope a request for this source kind really carries. The stored
    /// value is kept only so an old file can be read; it never widens a
    /// request to the whole device.
    pub(in crate::voice_panel) fn effective_audio_scope(&self, kind: SourceKind) -> AudioScope {
        default_audio_scope(kind)
    }

    /// The sentence under the scope label: what is really captured.
    pub(in crate::voice_panel) fn audio_scope_sentence(&self) -> &'static str {
        match self.effective_audio_scope(self.kind) {
            AudioScope::WindowApplication => WINDOW_SENTENCE,
            AudioScope::EverythingExceptSelf => EXCLUDE_SENTENCE,
            AudioScope::Device => EXCLUDE_SENTENCE,
        }
    }
}
