//! Streaming attachment save ported from Go `cmd/voxhold/main.go`
//! (`saveAttachment`) and `attachment_save_windows.go`.
//!
//! The download writes every chunk to a unique `.part` file next to the
//! chosen target. The target is replaced only after the body ended, the
//! expected size matched and the file handle was closed, so a broken transfer
//! or a locked destination never truncates the previous file.

use std::{
    fs::File,
    io::Write,
    path::{Path, PathBuf},
};

/// A unique temporary file in the destination directory. Dropping it without
/// `finish` removes the partial file and leaves the old target untouched.
pub struct PartFile {
    target: PathBuf,
    part: PathBuf,
    file: Option<File>,
    written: u64,
    finished: bool,
}

impl PartFile {
    pub fn create(target: &Path) -> Result<Self, String> {
        let directory = target.parent().filter(|path| !path.as_os_str().is_empty());
        let directory = directory.unwrap_or_else(|| Path::new("."));
        let name = target
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "attachment".into());
        let part = directory.join(format!(".{name}.{}.part", uuid::Uuid::new_v4().simple()));
        let file = File::create(&part)
            .map_err(|_| "Не удалось сохранить файл: папка недоступна для записи.".to_string())?;
        Ok(Self {
            target: target.to_path_buf(),
            part,
            file: Some(file),
            written: 0,
            finished: false,
        })
    }

    /// Write one streamed chunk. The caller runs this outside the UI thread.
    pub fn write(&mut self, chunk: &[u8]) -> Result<(), String> {
        let Some(file) = self.file.as_mut() else {
            return Err("Загрузка уже завершена.".into());
        };
        file.write_all(chunk)
            .map_err(|_| "Не удалось записать файл на диск.".to_string())?;
        self.written = self.written.saturating_add(chunk.len() as u64);
        Ok(())
    }

    /// Bytes written so far; used by the download progress and by tests.
    #[allow(dead_code)]
    pub fn written(&self) -> u64 {
        self.written
    }

    /// Close, verify the expected size and replace the target atomically.
    pub fn finish(mut self, expected: Option<u64>) -> Result<u64, String> {
        if let Some(expected) = expected {
            if self.written != expected {
                return Err("Размер загруженного файла не совпадает с ожидаемым.".to_string());
            }
        }
        if self.written == 0 {
            return Err("Сервер вернул пустой файл.".to_string());
        }
        if let Some(file) = self.file.take() {
            file.sync_all()
                .map_err(|_| "Не удалось записать файл на диск.".to_string())?;
            drop(file);
        }
        replace_file(&self.part, &self.target).map_err(|error| {
            if error.kind() == std::io::ErrorKind::PermissionDenied {
                "Не удалось заменить файл. Закройте его в другой программе.".to_string()
            } else {
                "Не удалось заменить файл.".to_string()
            }
        })?;
        self.finished = true;
        Ok(self.written)
    }

    /// Remove the temporary file without touching the target.
    pub fn abort(mut self) {
        self.file.take();
        let _ = std::fs::remove_file(&self.part);
        self.finished = true;
    }
}

impl Drop for PartFile {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.file.take();
        let _ = std::fs::remove_file(&self.part);
    }
}

/// Go `replaceDownloadedFile`: `MoveFileEx(MOVEFILE_REPLACE_EXISTING)` on
/// Windows so an existing target is replaced in one step.
#[cfg(windows)]
pub(crate) fn replace_file(part: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
    }

    let from: Vec<u16> = part
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let to: Vec<u16> = target
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let moved = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_REPLACE_EXISTING) };
    if moved == 0 {
        let error = std::io::Error::last_os_error();
        if matches!(error.raw_os_error(), Some(5 | 32)) {
            // Two saves of one target can race on the replace; Windows reports
            // a transient sharing violation for the losing attempt.
            for _ in 0..5 {
                std::thread::sleep(std::time::Duration::from_millis(20));
                if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_REPLACE_EXISTING) }
                    != 0
                {
                    return Ok(());
                }
            }
        }
        Err(error)
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
pub(crate) fn replace_file(part: &Path, target: &Path) -> std::io::Result<()> {
    std::fs::rename(part, target)
}

/// Write `data` to a unique sibling temporary file in `path`'s directory,
/// flush/sync it, and atomically replace `path` via [`replace_file`]. A failed
/// write or replace removes the temporary file and leaves `path` untouched.
pub(crate) fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let dir = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "target has no file name")
        })?;
    let mut attempt = 0u32;
    let temp = loop {
        let candidate = dir.join(format!(".{name}.{}.{attempt}.tmp", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                if let Err(error) = file.write_all(data).and_then(|_| file.sync_all()) {
                    drop(file);
                    let _ = std::fs::remove_file(&candidate);
                    return Err(error);
                }
                break candidate;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                attempt += 1;
                if attempt > 16 {
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
    };
    let result = replace_file(&temp, path);
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

#[derive(Default)]
struct BgWriteQueue {
    order: std::collections::VecDeque<PathBuf>,
    pending: std::collections::HashMap<PathBuf, Vec<u8>>,
    in_flight: bool,
}

struct BgWriteWorker {
    state: std::sync::Mutex<BgWriteQueue>,
    ready: std::sync::Condvar,
    drained: std::sync::Condvar,
}

fn bg_writer() -> &'static BgWriteWorker {
    static WORKER: std::sync::OnceLock<BgWriteWorker> = std::sync::OnceLock::new();
    WORKER.get_or_init(|| {
        let worker = BgWriteWorker {
            state: std::sync::Mutex::new(BgWriteQueue::default()),
            ready: std::sync::Condvar::new(),
            drained: std::sync::Condvar::new(),
        };
        let _ = std::thread::Builder::new()
            .name("voxhold-config-io".into())
            .spawn(|| {
                let worker = bg_writer();
                loop {
                    let next = {
                        let mut guard = worker
                            .state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        loop {
                            if let Some(path) = guard.order.pop_front() {
                                if let Some(data) = guard.pending.remove(&path) {
                                    guard.in_flight = true;
                                    break (path, data);
                                }
                            }
                            guard = worker
                                .ready
                                .wait(guard)
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                        }
                    };
                    let _ = write_atomic(&next.0, &next.1);
                    let mut guard = worker
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.in_flight = false;
                    if guard.order.is_empty() && guard.pending.is_empty() {
                        worker.drained.notify_all();
                    }
                }
            });
        worker
    })
}

/// Queue an atomic config write onto the background I/O worker, coalescing
/// multiple pending writes to the same path so the UI thread never stalls on
/// `File::sync_all` or `MoveFileExW` retries.
pub(crate) fn write_atomic_bg(path: &Path, data: Vec<u8>) {
    if path.as_os_str().is_empty() {
        return;
    }
    let worker = bg_writer();
    let mut guard = worker
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = path.to_path_buf();
    if !guard.pending.contains_key(&path) {
        guard.order.push_back(path.clone());
    }
    guard.pending.insert(path, data);
    worker.ready.notify_one();
}

/// Wait until all queued background config writes finish. Called only on final
/// process shutdown / update install quit.
pub(crate) fn flush_pending_writes() {
    let worker = bg_writer();
    let mut guard = worker
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    while guard.in_flight || !guard.order.is_empty() || !guard.pending.is_empty() {
        guard = worker
            .drained
            .wait(guard)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
}

const MAX_FILE_NAME_CHARS: usize = 180;
const MAX_EXTENSION_CHARS: usize = 16;

fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn cap_file_name_length(name: &str) -> String {
    if name.chars().count() <= MAX_FILE_NAME_CHARS {
        return name.to_string();
    }
    if let Some((stem, ext)) = name.rsplit_once('.') {
        let ext_chars = ext.chars().count();
        if !stem.is_empty()
            && !ext.is_empty()
            && ext_chars <= MAX_EXTENSION_CHARS
            && 1 + ext_chars < MAX_FILE_NAME_CHARS
        {
            let stem_budget = MAX_FILE_NAME_CHARS - 1 - ext_chars;
            let truncated_stem: String = stem.chars().take(stem_budget).collect();
            let trimmed_stem =
                truncated_stem.trim_end_matches(|ch: char| ch == '.' || ch.is_whitespace());
            let final_stem = if trimmed_stem.is_empty() {
                "attachment"
            } else {
                trimmed_stem
            };
            return format!("{final_stem}.{ext}");
        }
    }
    let truncated: String = name.chars().take(MAX_FILE_NAME_CHARS).collect();
    let trimmed = truncated.trim_end_matches(|ch: char| ch == '.' || ch.is_whitespace());
    if trimmed.is_empty() {
        "attachment".into()
    } else {
        trimmed.to_string()
    }
}

/// Sanitize a server-provided filename into one path component. The user still
/// chooses the directory in the save dialog.
pub fn safe_file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let cleaned: String = base
        .chars()
        .map(|ch| match ch {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\0' => '_',
            other if other.is_control() => '_',
            other => other,
        })
        .collect();
    let trimmed = cleaned.trim_matches(|ch: char| ch == '.' || ch.is_whitespace());
    if trimmed.is_empty() {
        return "attachment".into();
    }
    let safe = if is_windows_reserved_name(trimmed) {
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    };
    let capped = cap_file_name_length(&safe);
    if capped.is_empty() || is_windows_reserved_name(&capped) {
        "attachment".into()
    } else {
        capped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "voxhold-save-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn parts(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".part"))
            .collect()
    }

    #[test]
    fn successful_save_replaces_the_existing_target() {
        let dir = temp_dir();
        let target = dir.join("photo.png");
        std::fs::write(&target, b"old").unwrap();
        let mut save = PartFile::create(&target).unwrap();
        save.write(b"new ").unwrap();
        save.write(b"content").unwrap();
        assert_eq!(save.finish(Some(11)).unwrap(), 11);
        assert_eq!(std::fs::read(&target).unwrap(), b"new content");
        assert!(parts(&dir).is_empty(), "no temporary files stay behind");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn interrupted_transfer_keeps_the_old_file_and_removes_the_part() {
        let dir = temp_dir();
        let target = dir.join("report.pdf");
        std::fs::write(&target, b"previous").unwrap();
        {
            let mut save = PartFile::create(&target).unwrap();
            save.write(b"half").unwrap();
            // The HTTP body fails here; the caller drops the save.
        }
        assert_eq!(std::fs::read(&target).unwrap(), b"previous");
        assert!(parts(&dir).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wrong_size_keeps_the_old_file() {
        let dir = temp_dir();
        let target = dir.join("report.pdf");
        std::fs::write(&target, b"previous").unwrap();
        let mut save = PartFile::create(&target).unwrap();
        save.write(b"short").unwrap();
        assert!(save.finish(Some(99)).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"previous");
        assert!(parts(&dir).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn empty_body_is_refused() {
        let dir = temp_dir();
        let target = dir.join("empty.bin");
        let save = PartFile::create(&target).unwrap();
        assert!(save.finish(None).is_err());
        assert!(!target.exists());
        assert!(parts(&dir).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn parallel_saves_to_one_target_leave_no_parts() {
        let dir = temp_dir();
        let target = dir.join("same.bin");
        std::fs::write(&target, b"start").unwrap();
        let first_target = target.clone();
        let second_target = target.clone();
        let first = std::thread::spawn(move || {
            let mut save = PartFile::create(&first_target).unwrap();
            save.write(b"first").unwrap();
            save.finish(Some(5)).unwrap()
        });
        let second = std::thread::spawn(move || {
            let mut save = PartFile::create(&second_target).unwrap();
            save.write(b"second").unwrap();
            save.finish(Some(6)).unwrap()
        });
        first.join().unwrap();
        second.join().unwrap();
        let value = std::fs::read(&target).unwrap();
        assert!(value == b"first" || value == b"second");
        assert!(parts(&dir).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn locked_target_is_refused_and_keeps_the_old_bytes() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = temp_dir();
        let target = dir.join("locked.txt");
        std::fs::write(&target, b"previous").unwrap();
        let _lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&target)
            .unwrap();
        let mut save = PartFile::create(&target).unwrap();
        save.write(b"new").unwrap();
        assert!(save.finish(Some(3)).is_err());
        assert!(parts(&dir).is_empty(), "the .part is removed");
        drop(_lock);
        assert_eq!(std::fs::read(&target).unwrap(), b"previous");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn server_names_are_reduced_to_one_component() {
        assert_eq!(safe_file_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_file_name("C:\\tmp\\photo.png"), "photo.png");
        assert_eq!(safe_file_name("a:b?c*"), "a_b_c_");
        assert_eq!(safe_file_name("   "), "attachment");
        assert_eq!(safe_file_name("..."), "attachment");
    }

    #[test]
    fn windows_reserved_device_names_are_rejected() {
        for reserved in [
            "CON", "con", "Prn", "AUX", "nul", "COM1", "com9", "LPT1", "lpt9",
        ] {
            let clean = safe_file_name(reserved);
            assert!(
                !is_windows_reserved_name(&clean),
                "bare {reserved} -> {clean}"
            );
            assert_ne!(clean.to_ascii_uppercase(), reserved.to_ascii_uppercase());

            let with_ext = format!("{reserved}.txt");
            let clean_ext = safe_file_name(&with_ext);
            assert!(
                !is_windows_reserved_name(&clean_ext),
                "with ext {with_ext} -> {clean_ext}"
            );
            assert!(clean_ext.ends_with(".txt"));
        }
        assert_eq!(safe_file_name("con.tar.gz"), "_con.tar.gz");
        assert_eq!(safe_file_name("COM1 .log"), "_COM1 .log");
        assert_eq!(safe_file_name("console.txt"), "console.txt");
        assert_eq!(safe_file_name("COM0.txt"), "COM0.txt");
        assert_eq!(safe_file_name("COM10.txt"), "COM10.txt");
    }

    #[test]
    fn trailing_dots_spaces_and_control_chars_are_normalized() {
        assert_eq!(safe_file_name("report.pdf..  "), "report.pdf");
        assert_eq!(safe_file_name("file\x07\x1fname.txt "), "file__name.txt");
        assert_eq!(safe_file_name("a\nb\rc.log."), "a_b_c.log");
        assert_eq!(safe_file_name("  . . "), "attachment");
    }

    #[test]
    fn long_file_names_are_capped_preserving_valid_extension() {
        let long_png = format!("{}.png", "a".repeat(250));
        let clean_png = safe_file_name(&long_png);
        assert_eq!(clean_png.chars().count(), MAX_FILE_NAME_CHARS);
        assert!(clean_png.ends_with(".png"));

        let long_utf8 = format!("{}.webp", "я".repeat(250));
        let clean_utf8 = safe_file_name(&long_utf8);
        assert_eq!(clean_utf8.chars().count(), MAX_FILE_NAME_CHARS);
        assert!(clean_utf8.ends_with(".webp"));

        let no_ext = "b".repeat(250);
        let clean_no_ext = safe_file_name(&no_ext);
        assert_eq!(clean_no_ext.chars().count(), MAX_FILE_NAME_CHARS);

        let huge_ext = format!("stem.{}", "x".repeat(200));
        let clean_huge_ext = safe_file_name(&huge_ext);
        assert_eq!(clean_huge_ext.chars().count(), MAX_FILE_NAME_CHARS);
    }

    #[test]
    fn write_atomic_creates_replaces_and_leaves_no_temp_files() {
        let dir = temp_dir();
        let nested = dir.join("nested").join("config.json");
        write_atomic(&nested, b"first").unwrap();
        assert_eq!(std::fs::read(&nested).unwrap(), b"first");
        write_atomic(&nested, b"second").unwrap();
        assert_eq!(std::fs::read(&nested).unwrap(), b"second");
        let entries: Vec<_> = std::fs::read_dir(nested.parent().unwrap())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["config.json".to_string()]);
        assert!(write_atomic(&dir, b"fail").is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn write_atomic_bg_coalesces_and_flushes() {
        let dir = temp_dir();
        let target = dir.join("nested").join("bg.json");
        write_atomic_bg(&target, b"first".to_vec());
        write_atomic_bg(&target, b"second".to_vec());
        write_atomic_bg(&target, b"latest".to_vec());
        flush_pending_writes();
        assert_eq!(std::fs::read(&target).unwrap(), b"latest");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
