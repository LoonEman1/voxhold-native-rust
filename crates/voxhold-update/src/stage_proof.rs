//! Offline staged-package proof verification, metadata reading, and cleanup.

use std::path::Path;

use semver::Version;

use crate::error::{Result, UpdateError};
use crate::manifest::WindowsVersion;
use crate::package::{self, PackageIndex};
use crate::stage::{
    cleanup_protected, paths_equal, read_ready, staging_temp_young, StageMethod, StagedMetadata,
    StagedUpdate, APPLY_LOG, APP_DIR, LAST_INSTALLED_NOTES_FILE, MANIFEST_FILE, PACKAGE_FILE,
    SIGNATURE_FILE,
};

/// Verify the signed proof stored with a staged package, offline.
///
/// Uses the embedded release key. Supports both schema-1 (`package.zip` +
/// `app/`) and schema-2 (`PatchV2` directly verified against signed
/// `manifest.files` without a redundant `package.zip`).
pub fn verify_staged_proof(staging: &Path, install_dir: &Path) -> Result<StagedUpdate> {
    let key = crate::verify::embedded_public_key()?;
    verify_staged_proof_with(staging, install_dir, &key)
}

/// [`verify_staged_proof`] with an explicit key for tests and local acceptance.
pub fn verify_staged_proof_with(
    staging: &Path,
    install_dir: &Path,
    key: &crate::verify::UpdatePublicKey,
) -> Result<StagedUpdate> {
    let marker = read_ready(staging)?;
    let mismatch = || {
        UpdateError::InvalidPackage(format!(
            "staged proof at {} does not match the staged package",
            staging.display()
        ))
    };
    if marker.manifest_sha256.is_empty() || marker.manifest_signature.is_empty() {
        return Err(mismatch());
    }
    let manifest_path = staging.join(MANIFEST_FILE);
    let raw =
        std::fs::read(&manifest_path).map_err(|error| UpdateError::io(&manifest_path, error))?;
    if package::sha256_hex(&raw) != marker.manifest_sha256 {
        return Err(mismatch());
    }
    let signature_path = staging.join(SIGNATURE_FILE);
    let signature = match std::fs::read_to_string(&signature_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            marker.manifest_signature.clone()
        }
        Err(error) => return Err(UpdateError::io(&signature_path, error)),
    };
    if signature.trim() != marker.manifest_signature.trim() {
        return Err(mismatch());
    }
    let manifest = crate::verify::verify_and_parse(key, &raw, &signature)?;
    if manifest.channel != crate::manifest::BETA_CHANNEL || manifest.version != marker.version {
        return Err(mismatch());
    }
    let version = Version::parse(&marker.version)
        .map_err(|_| UpdateError::InvalidVersion(marker.version.clone()))?;
    if let Some(windows) = WindowsVersion::current() {
        manifest.check_windows(&windows)?;
    }
    if marker.install_dir.is_empty() || !paths_equal(Path::new(&marker.install_dir), install_dir) {
        return Err(mismatch());
    }
    if manifest.full.package_sha256 != marker.package_sha256 {
        return Err(mismatch());
    }

    let app = staging.join(APP_DIR);
    if marker.method == StageMethod::PatchV2 {
        let Some(v2) = manifest.v2() else {
            return Err(mismatch());
        };
        let index = v2.package_index();
        if index.version != marker.version {
            return Err(mismatch());
        }
        let app_index = package::read_package_json_from_dir(&app)?;
        if app_index != index {
            return Err(mismatch());
        }
        let app_json_path = app.join(package::PACKAGE_JSON);
        let app_json = std::fs::read(&app_json_path)
            .map_err(|error| UpdateError::io(&app_json_path, error))?;
        if app_json != app_index.to_json() {
            return Err(mismatch());
        }
        package::verify_dir_exact(&app, &index)?;
    } else {
        let package_path = staging.join(PACKAGE_FILE);
        if package::sha256_file(&package_path)? != marker.package_sha256 {
            return Err(mismatch());
        }
        let index = package::read_package_json_from_file(&package_path)?;
        if index.version != marker.version {
            return Err(mismatch());
        }
        if let Some(v2) = manifest.v2() {
            if index != v2.package_index() {
                return Err(mismatch());
            }
        }
        // `package.json` is not part of its own file index, so a replaced copy
        // would pass `verify_dir`. Compare it with the verified ZIP index and with
        // the canonical bytes; the helper reads this file when it copies the tree.
        let app_index = package::read_package_json_from_dir(&app)?;
        if app_index != index {
            return Err(mismatch());
        }
        let app_json_path = app.join(package::PACKAGE_JSON);
        let app_json = std::fs::read(&app_json_path)
            .map_err(|error| UpdateError::io(&app_json_path, error))?;
        if app_json != app_index.to_json() {
            return Err(mismatch());
        }
        package::verify_dir(&app, &index)?;
    }

    Ok(StagedUpdate {
        version,
        method: marker.method,
        staging_dir: staging.to_path_buf(),
        app_dir: app,
        package_sha256: marker.package_sha256,
        verified: true,
    })
}

/// Read release notes and metadata from a staged directory's `manifest.json`
/// and `ready.json`.
pub fn read_staged_metadata(staging: &Path) -> Option<StagedMetadata> {
    let marker = read_ready(staging).ok()?;
    let raw = std::fs::read(staging.join(MANIFEST_FILE)).ok()?;
    #[derive(serde::Deserialize)]
    struct CommonManifest {
        version: String,
        #[serde(default)]
        published_at: String,
        #[serde(default)]
        notes: String,
        full: CommonFull,
    }
    #[derive(serde::Deserialize)]
    struct CommonFull {
        size: u64,
    }
    let parsed: CommonManifest = serde_json::from_slice(&raw).ok()?;
    let version = Version::parse(&parsed.version).ok()?;
    Some(StagedMetadata {
        version,
        published_at: parsed.published_at,
        notes: parsed.notes,
        full_size: parsed.full.size,
        method: marker.method,
    })
}

/// Remove one version's staging directory for an installation.
pub async fn cleanup_version(root: &Path, install_dir: &Path, version: &str) -> Result<()> {
    let path = root
        .join(crate::stage::installation_id(install_dir))
        .join(version);
    match tokio::fs::remove_dir_all(&path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(UpdateError::io(path, error)),
    }
}

/// Remove leftovers from older attempts on startup.
pub fn cleanup_stale(root: &Path, keep_version: Option<&str>) -> Result<usize> {
    match keep_version {
        Some(version) => cleanup_stale_keeping(root, &[version]),
        None => cleanup_stale_keeping(root, &[]),
    }
}

/// Remove leftovers while keeping several version directories and
/// `last-installed-notes.json`.
pub fn cleanup_stale_keeping(root: &Path, keep_versions: &[&str]) -> Result<usize> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(UpdateError::io(root, error)),
    };
    let mut removed = 0;
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == LAST_INSTALLED_NOTES_FILE {
            continue;
        }
        if keep_versions.iter().any(|keep| *keep == name.as_ref()) {
            continue;
        }
        let path = entry.path();
        let removed_ok = match entry.file_type() {
            Ok(file_type) if file_type.is_dir() => {
                if staging_temp_young(&name, &path) {
                    continue;
                }
                if cleanup_protected(&path) {
                    continue;
                }
                std::fs::remove_dir_all(&path).is_ok()
            }
            Ok(_) => std::fs::remove_file(&path).is_ok(),
            Err(_) => false,
        };
        if removed_ok {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Remove the pre-per-install layout `updates\<version>` from the shared base.
pub fn cleanup_legacy_layout(base: &Path) -> Result<usize> {
    let entries = match std::fs::read_dir(base) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(UpdateError::io(base, error)),
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let path = entry.path();
        let legacy_dir =
            file_type.is_dir() && Version::parse(&name).is_ok() && !cleanup_protected(&path);
        let removed_ok = if legacy_dir {
            std::fs::remove_dir_all(&path).is_ok()
        } else if file_type.is_file() {
            std::fs::remove_file(&path).is_ok()
        } else {
            false
        };
        if removed_ok {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Remove a staging directory after a successful install.
pub fn cleanup_after_install(staging: &Path) -> Result<()> {
    match std::fs::remove_dir_all(staging) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(UpdateError::io(staging, error)),
    }
}

/// Remove the staged payload but keep the relocated helper image and its log.
pub fn cleanup_after_install_payload(staging: &Path) -> Result<()> {
    let entries = match std::fs::read_dir(staging) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(UpdateError::io(staging, error)),
    };
    for entry in entries {
        let entry = entry.map_err(|error| UpdateError::io(staging, error))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.eq_ignore_ascii_case(crate::apply::HELPER_FILE) || name == APPLY_LOG {
            continue;
        }
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| UpdateError::io(&path, error))?;
        if file_type.is_dir() {
            std::fs::remove_dir_all(&path).map_err(|error| UpdateError::io(&path, error))?;
        } else {
            std::fs::remove_file(&path).map_err(|error| UpdateError::io(&path, error))?;
        }
    }
    Ok(())
}

/// Helper used by `stage.rs` to verify an unpacked package index matches `v2` when present.
#[allow(dead_code)]
pub(crate) fn _index_matches(left: &PackageIndex, right: &PackageIndex) -> bool {
    left == right
}
