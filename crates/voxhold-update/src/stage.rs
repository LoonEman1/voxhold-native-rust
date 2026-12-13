//! Staging of an update under `%LOCALAPPDATA%\VoxHold\updates\<version>`.
//!
//! A staged update is never written into the installation directory. It is
//! prepared in its own directory, verified, unpacked into `app/` and marked
//! with `ready.json`. Partial `.part` downloads are preserved across transient
//! network errors so `Range` resumption works across attempts.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::delta_v2;
use crate::download::{download, CancelToken, DownloadRequest, ProgressFn, SIZE_MARGIN};
use crate::error::{Result, UpdateError};
use crate::manifest::{DeltaV2Entry, ManifestV2, Offer, VerifiedManifest, WindowsVersion};
use crate::package::{self, PackageIndex, PackedPackage};

#[path = "stage_proof.rs"]
mod stage_proof;

pub use stage_proof::{
    cleanup_after_install, cleanup_after_install_payload, cleanup_legacy_layout, cleanup_stale,
    cleanup_stale_keeping, cleanup_version, read_staged_metadata, verify_staged_proof,
    verify_staged_proof_with,
};

/// Marker written after a successful stage.
pub const READY_FILE: &str = "ready.json";
/// Exact signed `latest.json` / `latest-v2.json` bytes kept next to the staged package.
pub const MANIFEST_FILE: &str = "manifest.json";
/// Detached signature kept next to the staged package.
pub const SIGNATURE_FILE: &str = "manifest.sig";
/// Helper log inside the staging directory.
pub const APPLY_LOG: &str = "apply.log";
/// Downloaded or reconstructed full package.
pub const PACKAGE_FILE: &str = "package.zip";
/// Downloaded delta or v2 patch bundle.
pub const DELTA_FILE: &str = "delta.zip";
/// Unpacked next version.
pub const APP_DIR: &str = "app";
/// Notes snapshot for the currently installed version inside `updates_root/<install-id>/`.
pub const LAST_INSTALLED_NOTES_FILE: &str = "last-installed-notes.json";
/// Marker written while this process owns the staging directory.
pub const ACTIVE_FILE: &str = "downloading.lock";
/// Age after which a `downloading.lock` claim is stale regardless of its PID.
pub const ACTIVE_MAX_AGE: Duration = Duration::from_secs(6 * 60 * 60);
/// Grace window for `<version>.staging-<pid>` temporary directories.
pub const STAGING_GRACE: Duration = Duration::from_secs(5);
const STAGING_TEMP_MARKER: &str = ".staging-";
static STAGING_SEQUENCE: AtomicU64 = AtomicU64::new(0);
/// Number of download attempts: the first try plus one retry.
pub const DOWNLOAD_ATTEMPTS: u32 = 2;
/// Pause between download attempts.
const RETRY_DELAY: Duration = Duration::from_millis(200);

/// Body of [`ACTIVE_FILE`].
#[derive(Debug, Serialize, Deserialize)]
struct ActiveMarker {
    pid: u32,
    created_at: u64,
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// How the staged package was produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StageMethod {
    Delta,
    Full,
    FullFallback,
    #[serde(rename = "patch-v2")]
    PatchV2,
}

/// Contents of `ready.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadyMarker {
    pub version: String,
    pub package_sha256: String,
    pub install_dir: String,
    pub created_at: u64,
    pub method: StageMethod,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub fallback_reason: Option<String>,
    #[serde(default)]
    pub manifest_sha256: String,
    #[serde(default)]
    pub manifest_signature: String,
}

/// A verified staged update.
#[derive(Debug, Clone)]
pub struct StagedUpdate {
    pub version: Version,
    pub method: StageMethod,
    pub staging_dir: PathBuf,
    pub app_dir: PathBuf,
    pub package_sha256: String,
    pub verified: bool,
}

/// Release notes and size metadata read from a staged directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedMetadata {
    pub version: Version,
    pub published_at: String,
    pub notes: String,
    pub full_size: u64,
    pub method: StageMethod,
}

/// Result of a staging attempt.
#[derive(Debug)]
pub enum StageOutcome {
    Ready(StagedUpdate),
    UpToDate,
    Failed(UpdateError),
}

/// Visible phase of a staging attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StagePhase {
    Downloading { total: u64 },
    Preparing,
}

/// Phase callback for [`StageRequest::phase`].
pub type PhaseFn = Arc<dyn Fn(StagePhase) + Send + Sync>;

/// Input for [`stage_update`].
pub struct StageRequest<'a> {
    pub manifest: &'a VerifiedManifest,
    pub channel: &'a str,
    pub current_version: &'a Version,
    pub install_dir: &'a Path,
    pub installed: Option<&'a PackageIndex>,
    pub updates_root: &'a Path,
    pub cancel: CancelToken,
    pub progress: Option<ProgressFn>,
    pub phase: Option<PhaseFn>,
    /// Optional live-updatable byte-rate cap in bytes/sec (`0` = unthrottled).
    pub max_bytes_per_sec: Option<Arc<AtomicU64>>,
}

fn report_phase(request: &StageRequest<'_>, phase: StagePhase) {
    if let Some(callback) = &request.phase {
        callback(phase);
    }
}

fn check_cancelled(request: &StageRequest<'_>) -> Result<()> {
    if request.cancel.is_cancelled() {
        Err(UpdateError::Cancelled)
    } else {
        Ok(())
    }
}

/// Default updates root for this user.
pub fn updates_root() -> Result<PathBuf> {
    #[cfg(windows)]
    {
        updates_root_from_base(std::env::var_os("LOCALAPPDATA").as_deref())
    }
    #[cfg(not(windows))]
    {
        if let Some(base) = std::env::var_os("XDG_CACHE_HOME") {
            return Ok(PathBuf::from(base).join("voxhold").join("updates"));
        }
        match std::env::var_os("HOME") {
            Some(home) if !home.is_empty() => {
                Ok(PathBuf::from(home).join(".cache").join("voxhold").join("updates"))
            }
            _ => Err(UpdateError::InvalidArgument(
                "neither XDG_CACHE_HOME nor HOME is set; refusing to use a shared temporary directory for updates".into(),
            )),
        }
    }
}

#[cfg(windows)]
fn updates_root_from_base(base: Option<&std::ffi::OsStr>) -> Result<PathBuf> {
    match base {
        Some(base) if !base.is_empty() => Ok(PathBuf::from(base).join("VoxHold").join("updates")),
        _ => Err(UpdateError::InvalidArgument(
            "LOCALAPPDATA is not set; refusing to use a shared temporary directory for updates"
                .into(),
        )),
    }
}

/// Stable per-installation key.
pub fn installation_id(install_dir: &Path) -> String {
    let canonical =
        std::fs::canonicalize(install_dir).unwrap_or_else(|_| install_dir.to_path_buf());
    let text = canonical.to_string_lossy().to_lowercase();
    crate::package::sha256_hex(text.as_bytes())[..16].to_string()
}

/// Updates root for one installation.
pub fn updates_root_for(install_dir: &Path) -> Result<PathBuf> {
    Ok(updates_root()?.join(installation_id(install_dir)))
}

/// Staging directory for a version of one installation.
pub fn staging_dir(root: &Path, install_dir: &Path, version: &Version) -> PathBuf {
    root.join(installation_id(install_dir))
        .join(version.to_string())
}

/// Read `ready.json` from a staging directory.
pub fn read_ready(staging: &Path) -> Result<ReadyMarker> {
    let path = staging.join(READY_FILE);
    let bytes = std::fs::read(&path).map_err(|error| UpdateError::io(&path, error))?;
    serde_json::from_slice(&bytes).map_err(|_| UpdateError::NotStaged(staging.to_path_buf()))
}

/// Whether another process is currently downloading into `staging`.
pub fn staging_is_active(staging: &Path) -> bool {
    let marker = staging.join(ACTIVE_FILE);
    match std::fs::read_to_string(&marker) {
        Ok(text) => claim_is_active(&text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

fn claim_is_active(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() {
        return true;
    }
    if let Ok(pid) = text.parse::<u32>() {
        return process_alive(pid);
    }
    let Ok(marker) = serde_json::from_str::<ActiveMarker>(text) else {
        return true;
    };
    let age = now_seconds().saturating_sub(marker.created_at);
    if age > ACTIVE_MAX_AGE.as_secs() {
        return false;
    }
    process_alive(marker.pid)
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
    use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject};

    if pid == std::process::id() {
        return true;
    }
    // SAFETY: the handle is closed on both paths below.
    unsafe {
        let handle = OpenProcess(SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            // ERROR_ACCESS_DENIED (5) means a protected/elevated process is alive.
            let code = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or_default();
            return code == 5;
        }
        let wait = WaitForSingleObject(handle, 0);
        CloseHandle(handle);
        wait == WAIT_TIMEOUT
    }
}

#[cfg(not(windows))]
fn process_alive(_pid: u32) -> bool {
    true
}

pub(crate) fn cleanup_protected(staging: &Path) -> bool {
    staging_is_active(staging) && !staging.join(READY_FILE).is_file()
}

pub(crate) fn staging_temp_young(name: &str, path: &Path) -> bool {
    name.contains(STAGING_TEMP_MARKER) && modified_within(path, STAGING_GRACE)
}

fn modified_within(path: &Path, window: Duration) -> bool {
    let Ok(modified) = std::fs::metadata(path).and_then(|metadata| metadata.modified()) else {
        return false;
    };
    SystemTime::now()
        .duration_since(modified)
        .map(|age| age < window)
        .unwrap_or(true)
}

/// Create the staging directory, claim it for this process, and preserve any
/// valid non-empty `.part` / `.part.meta` files from a prior interrupted attempt.
fn begin_staging(staging: &Path, preserve_parts: bool) -> Result<()> {
    let parent = staging.parent().ok_or_else(|| {
        UpdateError::InvalidArgument(format!("staging path {} has no parent", staging.display()))
    })?;
    let name = staging
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| {
            UpdateError::InvalidArgument(format!("staging path {} has no name", staging.display()))
        })?;
    let sequence = STAGING_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temporary = parent.join(format!(
        "{name}{STAGING_TEMP_MARKER}{}-{sequence}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&temporary);
    std::fs::create_dir_all(temporary.join(APP_DIR))
        .map_err(|error| UpdateError::io(&temporary, error))?;
    let marker = ActiveMarker {
        pid: std::process::id(),
        created_at: now_seconds(),
    };
    let body = serde_json::to_vec(&marker).expect("active marker serialization");
    let marker_path = temporary.join(ACTIVE_FILE);
    if let Err(error) = std::fs::write(&marker_path, body) {
        let _ = std::fs::remove_dir_all(&temporary);
        return Err(UpdateError::io(&marker_path, error));
    }

    if staging.exists() {
        if preserve_parts {
            move_non_empty_parts(staging, &temporary);
        }
        if let Err(error) = std::fs::remove_dir_all(staging) {
            let _ = std::fs::remove_dir_all(&temporary);
            return Err(UpdateError::io(staging, error));
        }
    }

    match std::fs::rename(&temporary, staging) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_dir_all(&temporary);
            if staging.exists() {
                Err(UpdateError::AlreadyDownloading(staging.to_path_buf()))
            } else {
                Err(UpdateError::io(staging, error))
            }
        }
    }
}

fn move_non_empty_parts(from_dir: &Path, to_dir: &Path) {
    for base_name in [PACKAGE_FILE, DELTA_FILE] {
        let part = crate::download::part_path(&from_dir.join(base_name));
        let meta = crate::download::part_meta_path(&from_dir.join(base_name));
        let non_empty = std::fs::metadata(&part)
            .map(|m| m.is_file() && m.len() > 0)
            .unwrap_or(false);
        if non_empty && meta.is_file() {
            let _ = std::fs::rename(&part, crate::download::part_path(&to_dir.join(base_name)));
            let _ = std::fs::rename(
                &meta,
                crate::download::part_meta_path(&to_dir.join(base_name)),
            );
        }
    }
}

fn has_non_empty_parts(staging: &Path) -> bool {
    [PACKAGE_FILE, DELTA_FILE].iter().any(|base_name| {
        let part = crate::download::part_path(&staging.join(base_name));
        std::fs::metadata(&part)
            .map(|m| m.is_file() && m.len() > 0)
            .unwrap_or(false)
    })
}

/// Stage an update for the next start or an explicit install command.
pub async fn stage_update(request: StageRequest<'_>) -> StageOutcome {
    match stage_inner(&request).await {
        Ok(Some(staged)) => StageOutcome::Ready(staged),
        Ok(None) => StageOutcome::UpToDate,
        Err(error @ UpdateError::AlreadyDownloading(_)) => StageOutcome::Failed(error),
        Err(
            error @ (UpdateError::Network(_)
            | UpdateError::HttpStatus {
                status: 429 | 500..=599,
                ..
            }),
        ) => {
            let staging = staging_dir(
                request.updates_root,
                request.install_dir,
                &Version::parse(&request.manifest.version)
                    .unwrap_or_else(|_| Version::new(0, 0, 0)),
            );
            if has_non_empty_parts(&staging) {
                // Release the owner lock so the next attempt can resume `.part` via `Range`.
                let _ = tokio::fs::remove_file(staging.join(ACTIVE_FILE)).await;
            } else {
                let _ = cleanup_version(
                    request.updates_root,
                    request.install_dir,
                    &request.manifest.version,
                )
                .await;
            }
            StageOutcome::Failed(error)
        }
        Err(error) => {
            let _ = cleanup_version(
                request.updates_root,
                request.install_dir,
                &request.manifest.version,
            )
            .await;
            StageOutcome::Failed(error)
        }
    }
}

async fn stage_inner(request: &StageRequest<'_>) -> Result<Option<StagedUpdate>> {
    request.manifest.check_channel(request.channel)?;
    let candidate = match request.manifest.offer(request.current_version)? {
        Offer::UpToDate => return Ok(None),
        Offer::Update(version) => version,
    };
    if let Some(current) = WindowsVersion::current() {
        request.manifest.check_windows(&current)?;
    }

    let version = candidate;
    let staging = staging_dir(request.updates_root, request.install_dir, &version);
    if staging.exists() && staging_is_active(&staging) {
        return Err(UpdateError::AlreadyDownloading(staging));
    }
    begin_staging(&staging, true)?;
    check_cancelled(request)?;

    let mut delta_reason = None;
    if let Some(v2) = request.manifest.v2() {
        if let Some(delta_v2) = select_verified_v2_delta(request, v2).await {
            match stage_patch_v2(request, &staging, v2, &delta_v2).await {
                Ok(()) => {
                    return ready(request, version, staging, StageMethod::PatchV2, None).map(Some);
                }
                Err(error @ (UpdateError::Cancelled | UpdateError::Network(_))) => {
                    return Err(error);
                }
                Err(error) => {
                    delta_reason = Some(format!("{}: {error}", error.code()));
                    begin_staging(&staging, false)?;
                }
            }
        }
    } else if let Some((base, delta)) = base_package(request).await {
        match stage_delta(request, &staging, base, delta).await {
            Ok(()) => {
                return ready(request, version, staging, StageMethod::Delta, None).map(Some);
            }
            Err(error @ (UpdateError::Cancelled | UpdateError::Network(_))) => {
                return Err(error);
            }
            Err(error) => {
                delta_reason = Some(format!("{}: {error}", error.code()));
                begin_staging(&staging, false)?;
            }
        }
    }

    stage_full(request, &staging).await?;
    let method = if delta_reason.is_some() {
        StageMethod::FullFallback
    } else {
        StageMethod::Full
    };
    ready(request, version, staging, method, delta_reason).map(Some)
}

async fn select_verified_v2_delta(
    request: &StageRequest<'_>,
    v2: &ManifestV2,
) -> Option<DeltaV2Entry> {
    let installed = request.installed?;
    let installed_ver = Version::parse(&installed.version).ok()?;
    let from_files_sha = package::canonical_hash(&installed.files);
    let delta = v2.select_delta(&installed_ver, &from_files_sha)?.clone();
    let install_dir = request.install_dir.to_path_buf();
    let index = installed.clone();
    let ok = tokio::task::spawn_blocking(move || {
        delta_v2::verify_installed_files_on_disk(&install_dir, &index)
    })
    .await
    .ok()?;
    ok.then_some(delta)
}

async fn stage_patch_v2(
    request: &StageRequest<'_>,
    staging: &Path,
    v2: &ManifestV2,
    delta: &DeltaV2Entry,
) -> Result<()> {
    let delta_path = staging.join(DELTA_FILE);
    let mut attempt = 1;
    report_phase(request, StagePhase::Downloading { total: delta.size });
    let outcome = loop {
        let result = download(DownloadRequest {
            url: &delta.url,
            dest: &delta_path,
            expected_size: delta.size,
            expected_sha256: &delta.sha256,
            max_bytes: delta.size.saturating_add(SIZE_MARGIN),
            cancel: request.cancel.clone(),
            progress: request.progress.clone(),
            max_bytes_per_sec: request.max_bytes_per_sec.clone(),
        })
        .await;
        match result {
            Err(UpdateError::Network(_)) if attempt < DOWNLOAD_ATTEMPTS => {
                attempt += 1;
                tokio::time::sleep(RETRY_DELAY).await;
                continue;
            }
            other => break other?,
        }
    };
    report_phase(request, StagePhase::Preparing);
    check_cancelled(request)?;
    if outcome.sha256 != delta.sha256 {
        return Err(UpdateError::HashMismatch { path: delta_path });
    }
    let install_dir = request.install_dir.to_path_buf();
    let patch_zip = delta_path.clone();
    let app_dir = staging.join(APP_DIR);
    let to_version = v2.version.clone();
    let to_files = v2.files.clone();
    tokio::task::spawn_blocking(move || {
        delta_v2::apply_v2_to_dir(&install_dir, &patch_zip, &app_dir, &to_version, &to_files)
    })
    .await
    .map_err(|error| UpdateError::Apply(format!("patch task failed: {error}")))??;
    let _ = tokio::fs::remove_file(&delta_path).await;
    check_cancelled(request)
}

async fn base_package(
    request: &StageRequest<'_>,
) -> Option<(PackedPackage, crate::manifest::DeltaEntry)> {
    let installed = request.installed?;
    let installed_ver = Version::parse(&installed.version).ok()?;
    // Check if any schema-1 delta matches `installed.version` BEFORE reading/recompressing 60 MB.
    if !request.manifest.deltas.iter().any(|delta| {
        delta.from_version == installed.version && delta.size < request.manifest.full.size
    }) {
        return None;
    }
    let install_dir = request.install_dir.to_path_buf();
    let index = installed.clone();
    let packed =
        tokio::task::spawn_blocking(move || package::repack_installed(&install_dir, &index))
            .await
            .ok()?
            .ok()?;
    let delta = request
        .manifest
        .select_delta(&installed_ver, &packed.sha256)?;
    Some((packed, delta.clone()))
}

async fn stage_delta(
    request: &StageRequest<'_>,
    staging: &Path,
    base: PackedPackage,
    delta: crate::manifest::DeltaEntry,
) -> Result<()> {
    let delta_path = staging.join(DELTA_FILE);
    let mut attempt = 1;
    report_phase(request, StagePhase::Downloading { total: delta.size });
    let outcome = loop {
        let result = download(DownloadRequest {
            url: &delta.url,
            dest: &delta_path,
            expected_size: delta.size,
            expected_sha256: &delta.sha256,
            max_bytes: delta.size.saturating_add(SIZE_MARGIN),
            cancel: request.cancel.clone(),
            progress: request.progress.clone(),
            max_bytes_per_sec: request.max_bytes_per_sec.clone(),
        })
        .await;
        match result {
            Err(UpdateError::Network(_)) if attempt < DOWNLOAD_ATTEMPTS => {
                attempt += 1;
                tokio::time::sleep(RETRY_DELAY).await;
                continue;
            }
            other => break other?,
        }
    };
    report_phase(request, StagePhase::Preparing);
    check_cancelled(request)?;
    if outcome.sha256 != delta.sha256 {
        return Err(UpdateError::HashMismatch { path: delta_path });
    }
    let bytes = tokio::fs::read(&delta_path)
        .await
        .map_err(|error| UpdateError::io(&delta_path, error))?;
    let target = tokio::task::spawn_blocking(move || crate::delta::apply(&base.bytes, &bytes))
        .await
        .map_err(|error| UpdateError::Apply(format!("delta task failed: {error}")))??;
    if package::sha256_hex(&target) != request.manifest.full.package_sha256 {
        return Err(UpdateError::DeltaTargetMismatch);
    }
    let package_path = staging.join(PACKAGE_FILE);
    tokio::fs::write(&package_path, &target)
        .await
        .map_err(|error| UpdateError::io(&package_path, error))?;
    unpack_bytes_to(staging, target, &request.manifest.version).await?;
    check_cancelled(request)
}

async fn stage_full(request: &StageRequest<'_>, staging: &Path) -> Result<()> {
    let package_path = staging.join(PACKAGE_FILE);
    let mut attempt = 1;
    report_phase(
        request,
        StagePhase::Downloading {
            total: request.manifest.full.size,
        },
    );
    let outcome = loop {
        let result = download(DownloadRequest {
            url: &request.manifest.full.url,
            dest: &package_path,
            expected_size: request.manifest.full.size,
            expected_sha256: &request.manifest.full.sha256,
            max_bytes: request.manifest.full.size.saturating_add(SIZE_MARGIN),
            cancel: request.cancel.clone(),
            progress: request.progress.clone(),
            max_bytes_per_sec: request.max_bytes_per_sec.clone(),
        })
        .await;
        match result {
            Err(UpdateError::Network(_)) if attempt < DOWNLOAD_ATTEMPTS => {
                attempt += 1;
                tokio::time::sleep(RETRY_DELAY).await;
                continue;
            }
            other => break other?,
        }
    };
    report_phase(request, StagePhase::Preparing);
    check_cancelled(request)?;
    if outcome.sha256 != request.manifest.full.package_sha256 {
        return Err(UpdateError::HashMismatch { path: package_path });
    }
    unpack_file_to(
        staging,
        &package_path,
        &request.manifest.full.package_sha256,
        &request.manifest.version,
    )
    .await?;
    check_cancelled(request)
}

async fn unpack_bytes_to(staging: &Path, bytes: Vec<u8>, version: &str) -> Result<()> {
    let app = staging.join(APP_DIR);
    let version = version.to_owned();
    tokio::task::spawn_blocking(move || {
        let index = package::unpack(&bytes, &app)?;
        if index.version != version {
            return Err(UpdateError::InvalidPackage(format!(
                "package version {} does not match manifest version {version}",
                index.version
            )));
        }
        Ok(())
    })
    .await
    .map_err(|error| UpdateError::Apply(format!("unpack task failed: {error}")))??;
    Ok(())
}

async fn unpack_file_to(
    staging: &Path,
    archive: &Path,
    expected_sha256: &str,
    version: &str,
) -> Result<()> {
    let app = staging.join(APP_DIR);
    let archive = archive.to_path_buf();
    let expected_sha256 = expected_sha256.to_owned();
    let version = version.to_owned();
    tokio::task::spawn_blocking(move || {
        let index = package::unpack_file_verified(&archive, &app, &expected_sha256)?;
        if index.version != version {
            return Err(UpdateError::InvalidPackage(format!(
                "package version {} does not match manifest version {version}",
                index.version
            )));
        }
        Ok(())
    })
    .await
    .map_err(|error| UpdateError::Apply(format!("unpack task failed: {error}")))??;
    Ok(())
}

fn ready(
    request: &StageRequest<'_>,
    version: Version,
    staging: PathBuf,
    method: StageMethod,
    fallback_reason: Option<String>,
) -> Result<StagedUpdate> {
    check_cancelled(request)?;
    let package_sha256 = request.manifest.full.package_sha256.clone();
    let manifest_bytes = if request.manifest.signed_bytes().is_empty() {
        match request.manifest.v2() {
            Some(v2) => serde_json::to_vec(v2).expect("manifest v2 serialization"),
            None => {
                serde_json::to_vec(request.manifest.manifest()).expect("manifest serialization")
            }
        }
    } else {
        request.manifest.signed_bytes().to_vec()
    };
    let manifest_path = staging.join(MANIFEST_FILE);
    std::fs::write(&manifest_path, &manifest_bytes)
        .map_err(|error| UpdateError::io(&manifest_path, error))?;
    let signature = request.manifest.signature().to_string();
    if !signature.is_empty() {
        let signature_path = staging.join(SIGNATURE_FILE);
        std::fs::write(&signature_path, signature.as_bytes())
            .map_err(|error| UpdateError::io(&signature_path, error))?;
    }
    let marker = ReadyMarker {
        version: version.to_string(),
        package_sha256: package_sha256.clone(),
        install_dir: request.install_dir.to_string_lossy().into_owned(),
        created_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0),
        method,
        fallback_reason,
        manifest_sha256: package::sha256_hex(&manifest_bytes),
        manifest_signature: signature,
    };
    let path = staging.join(READY_FILE);
    let temporary = staging.join("ready.json.tmp");
    let bytes = serde_json::to_vec_pretty(&marker).expect("ready marker serialization");
    std::fs::write(&temporary, bytes).map_err(|error| UpdateError::io(&temporary, error))?;
    std::fs::rename(&temporary, &path).map_err(|error| UpdateError::io(&path, error))?;
    let _ = std::fs::remove_file(staging.join(ACTIVE_FILE));
    Ok(StagedUpdate {
        version,
        method,
        app_dir: staging.join(APP_DIR),
        staging_dir: staging,
        package_sha256,
        verified: !marker.manifest_signature.is_empty(),
    })
}

pub(crate) fn paths_equal(left: &Path, right: &Path) -> bool {
    let canonical_left = std::fs::canonicalize(left).unwrap_or_else(|_| left.to_path_buf());
    let canonical_right = std::fs::canonicalize(right).unwrap_or_else(|_| right.to_path_buf());
    canonical_left
        .to_string_lossy()
        .eq_ignore_ascii_case(&canonical_right.to_string_lossy())
}

#[cfg(test)]
#[path = "stage_tests.rs"]
mod tests;
