//! Schema-2 per-file `VXZS` patch bundles and direct disk application.
//!
//! Unlike schema-1 deltas (which rebuild an entire Deflate-9 ZIP in memory),
//! schema-2 patch bundles only carry `VXZS` binary patches (`patches/<path>`)
//! and changed/new files (`files/<path>`). Unchanged files (`copy`) are copied
//! and SHA-256 verified directly from the installed directory into `staging/app/`,
//! without any `repack_installed` or redundant `package.zip` on disk.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use zip::ZipArchive;

use crate::delta::{DeltaFile, DeltaMode, PatchMeta, DELTA_JSON};
use crate::error::{Result, UpdateError};
use crate::manifest::{validate_sha256, MAX_NOTES_BYTES, MAX_PACKAGE_BYTES};
use crate::package::{
    canonical_hash, copy_file_verified, file_map, read_zip_entries, sha256_file, sha256_hex,
    validate_relative_path, write_atomic_file, write_reader_verified, write_zip_entries,
    PackageFile, PackageIndex, PACKAGE_JSON,
};
use crate::patch::{apply_patch, create_patch};

/// Schema version for v2 per-file patch bundles.
pub const DELTA_SCHEMA_V2: u32 = 2;

/// Parsed `delta.json` (schema 2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeltaV2Manifest {
    pub schema: u32,
    pub from_version: String,
    pub to_version: String,
    pub from_files_sha256: String,
    pub to_files_sha256: String,
    pub deletes: Vec<String>,
    pub files: Vec<DeltaFile>,
}

impl DeltaV2Manifest {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let delta: Self = serde_json::from_slice(bytes)
            .map_err(|error| UpdateError::InvalidDelta(error.to_string()))?;
        delta.validate()?;
        Ok(delta)
    }

    pub fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("delta v2 serialization cannot fail")
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema != DELTA_SCHEMA_V2 {
            return Err(UpdateError::InvalidDelta(format!(
                "unsupported schema {}",
                self.schema
            )));
        }
        semver::Version::parse(&self.from_version)
            .map_err(|_| UpdateError::InvalidVersion(self.from_version.clone()))?;
        semver::Version::parse(&self.to_version)
            .map_err(|_| UpdateError::InvalidVersion(self.to_version.clone()))?;
        validate_sha256("delta.from_files_sha256", &self.from_files_sha256)?;
        validate_sha256("delta.to_files_sha256", &self.to_files_sha256)?;

        let mut deletes = BTreeSet::new();
        for path in &self.deletes {
            validate_relative_path(path)?;
            if !deletes.insert(path.clone()) {
                return Err(UpdateError::InvalidDelta(format!(
                    "duplicate delete {path}"
                )));
            }
        }
        let mut files = BTreeSet::new();
        for file in &self.files {
            validate_relative_path(&file.path)?;
            validate_sha256("delta file sha256", &file.sha256)?;
            if file.size > MAX_PACKAGE_BYTES {
                return Err(UpdateError::InvalidDelta(format!(
                    "{} is too large",
                    file.path
                )));
            }
            if !files.insert(file.path.clone()) {
                return Err(UpdateError::InvalidDelta(format!(
                    "duplicate file {}",
                    file.path
                )));
            }
            if deletes.contains(&file.path) {
                return Err(UpdateError::InvalidDelta(format!(
                    "{} is both deleted and written",
                    file.path
                )));
            }
            match file.mode {
                DeltaMode::Patch => {
                    let meta = file.patch.as_ref().ok_or_else(|| {
                        UpdateError::InvalidDelta(format!(
                            "{} uses patch mode without metadata",
                            file.path
                        ))
                    })?;
                    validate_sha256("delta patch base sha256", &meta.base_sha256)?;
                    if meta.base_size > MAX_PACKAGE_BYTES {
                        return Err(UpdateError::InvalidDelta(format!(
                            "{} patch base is too large",
                            file.path
                        )));
                    }
                }
                DeltaMode::Copy | DeltaMode::Replace => {
                    if file.patch.is_some() {
                        return Err(UpdateError::InvalidDelta(format!(
                            "{} has patch metadata without patch mode",
                            file.path
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn payload_name(file: &DeltaFile) -> String {
        match file.mode {
            DeltaMode::Patch => format!("patches/{}", file.path),
            DeltaMode::Copy | DeltaMode::Replace => format!("files/{}", file.path),
        }
    }
}

/// Create a schema-2 per-file `VXZS` patch ZIP from `base_zip` to `target_zip`.
pub fn create_v2(base_zip: &[u8], target_zip: &[u8]) -> Result<Vec<u8>> {
    let base_entries = read_zip_entries(base_zip)?;
    let target_entries = read_zip_entries(target_zip)?;
    let base_index = package_index(&base_entries)?;
    let target_index = package_index(&target_entries)?;

    let base_files = file_map(&base_index);
    let target_files = file_map(&target_index);

    let mut deletes = Vec::new();
    for path in base_files.keys() {
        if !target_files.contains_key(path) {
            deletes.push(path.clone());
        }
    }

    let mut files = Vec::new();
    let mut payload: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (path, target_file) in &target_files {
        if let Some(base_file) = base_files.get(path) {
            if base_file.size == target_file.size && base_file.sha256 == target_file.sha256 {
                files.push(DeltaFile {
                    path: path.clone(),
                    mode: DeltaMode::Copy,
                    size: target_file.size,
                    sha256: target_file.sha256.clone(),
                    patch: None,
                });
                continue;
            }
        }
        let target_bytes = target_entries.get(path).ok_or_else(|| {
            UpdateError::InvalidPackage(format!("target package is missing {path}"))
        })?;
        let base_bytes = base_entries.get(path);
        let patch = base_bytes
            .filter(|base| base.len() as u64 <= MAX_PACKAGE_BYTES)
            .and_then(|base| create_patch(base, target_bytes));
        if let (Some(patch_bytes), Some(base_bytes)) = (patch, base_bytes) {
            let entry = DeltaFile {
                path: path.clone(),
                mode: DeltaMode::Patch,
                size: target_file.size,
                sha256: target_file.sha256.clone(),
                patch: Some(PatchMeta {
                    base_size: base_bytes.len() as u64,
                    base_sha256: sha256_hex(base_bytes),
                }),
            };
            payload.insert(DeltaV2Manifest::payload_name(&entry), patch_bytes);
            files.push(entry);
        } else {
            let entry = DeltaFile {
                path: path.clone(),
                mode: DeltaMode::Replace,
                size: target_file.size,
                sha256: target_file.sha256.clone(),
                patch: None,
            };
            payload.insert(DeltaV2Manifest::payload_name(&entry), target_bytes.clone());
            files.push(entry);
        }
    }

    let delta = DeltaV2Manifest {
        schema: DELTA_SCHEMA_V2,
        from_version: base_index.version.clone(),
        to_version: target_index.version.clone(),
        from_files_sha256: canonical_hash(&base_index.files),
        to_files_sha256: canonical_hash(&target_index.files),
        deletes,
        files,
    };
    delta.validate()?;

    let mut entries = payload;
    entries.insert(DELTA_JSON.to_string(), delta.to_json());
    let bytes = write_zip_entries(&entries)?;
    if bytes.len() >= target_zip.len() {
        return Err(UpdateError::InvalidDelta(
            "patch bundle is not smaller than the target package".into(),
        ));
    }
    Ok(bytes)
}

/// Read schema-2 `delta.json` from patch bundle bytes.
pub fn read_v2_manifest(patch_zip: &[u8]) -> Result<DeltaV2Manifest> {
    let mut archive = ZipArchive::new(std::io::Cursor::new(patch_zip))
        .map_err(|error| UpdateError::InvalidDelta(error.to_string()))?;
    read_v2_manifest_from_archive(&mut archive)
}

fn read_v2_manifest_from_archive<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
) -> Result<DeltaV2Manifest> {
    let entry = archive
        .by_name(DELTA_JSON)
        .map_err(|_| UpdateError::InvalidDelta("delta.json is missing".into()))?;
    let limit = (MAX_NOTES_BYTES * 16) as u64;
    let mut raw = Vec::new();
    entry
        .take(limit + 1)
        .read_to_end(&mut raw)
        .map_err(|error| UpdateError::InvalidDelta(error.to_string()))?;
    if raw.len() as u64 > limit {
        return Err(UpdateError::InvalidDelta("delta.json is too large".into()));
    }
    DeltaV2Manifest::parse(&raw)
}

/// Streaming verification of installed files on disk against `index`, with zero
/// ZIP repacking or large allocations.
pub fn verify_installed_files_on_disk(install_dir: &Path, index: &PackageIndex) -> bool {
    if index.validate().is_err() {
        return false;
    }
    for file in &index.files {
        let path = install_dir.join(Path::new(&file.path));
        let Ok(meta) = std::fs::metadata(&path) else {
            return false;
        };
        if !meta.is_file() || meta.len() != file.size {
            return false;
        }
        let Ok(digest) = sha256_file(&path) else {
            return false;
        };
        if digest != file.sha256 {
            return false;
        }
    }
    true
}

/// Apply a schema-2 patch bundle directly from `install_dir` into `staging_app_dir`.
///
/// Unchanged files (`Copy`) are streamed and SHA-256 verified directly from disk.
/// `Patch` files read only the target base file and apply its `VXZS` patch.
/// `Replace` files are streamed directly from the patch archive.
pub fn apply_v2_to_dir(
    install_dir: &Path,
    patch_zip_path: &Path,
    staging_app_dir: &Path,
    expected_to_version: &str,
    expected_files: &[PackageFile],
) -> Result<()> {
    let file = std::fs::File::open(patch_zip_path)
        .map_err(|error| UpdateError::io(patch_zip_path, error))?;
    let mut archive =
        ZipArchive::new(file).map_err(|error| UpdateError::InvalidDelta(error.to_string()))?;
    let delta = read_v2_manifest_from_archive(&mut archive)?;

    if delta.to_version != expected_to_version {
        return Err(UpdateError::InvalidDelta(format!(
            "patch targets version {}, expected {expected_to_version}",
            delta.to_version
        )));
    }
    let expected_hash = canonical_hash(expected_files);
    if delta.to_files_sha256 != expected_hash {
        return Err(UpdateError::DeltaTargetMismatch);
    }

    let expected_index = PackageIndex::new(expected_to_version, expected_files.to_vec());
    expected_index.validate()?;
    let expected_map = file_map(&expected_index);
    if delta.files.len() != expected_map.len() {
        return Err(UpdateError::DeltaTargetMismatch);
    }
    for file in &delta.files {
        let Some(target) = expected_map.get(&file.path) else {
            return Err(UpdateError::DeltaTargetMismatch);
        };
        if target.size != file.size || target.sha256 != file.sha256 {
            return Err(UpdateError::DeltaTargetMismatch);
        }
    }

    let expected_payload: BTreeSet<String> = delta
        .files
        .iter()
        .filter(|file| file.mode != DeltaMode::Copy)
        .map(DeltaV2Manifest::payload_name)
        .collect();
    let mut actual_payload = BTreeSet::new();
    for position in 0..archive.len() {
        let entry = archive
            .by_index(position)
            .map_err(|error| UpdateError::InvalidDelta(error.to_string()))?;
        let name = entry
            .name()
            .map_err(|error| UpdateError::InvalidDelta(error.to_string()))?
            .to_string();
        if entry.is_dir() {
            return Err(UpdateError::InvalidDelta(format!(
                "directory entry {name} is not allowed"
            )));
        }
        if name == DELTA_JSON {
            continue;
        }
        let clean = validate_relative_path(&name)?;
        if !actual_payload.insert(clean.clone()) {
            return Err(UpdateError::InvalidDelta(format!(
                "duplicate archive entry {clean}"
            )));
        }
    }
    if expected_payload != actual_payload {
        return Err(UpdateError::InvalidDelta(
            "patch payload does not match its file table".into(),
        ));
    }

    std::fs::create_dir_all(staging_app_dir)
        .map_err(|error| UpdateError::io(staging_app_dir, error))?;

    for file in &delta.files {
        let pkg_file = PackageFile {
            path: file.path.clone(),
            size: file.size,
            sha256: file.sha256.clone(),
        };
        let dest_path = staging_app_dir.join(Path::new(&file.path));
        match file.mode {
            DeltaMode::Copy => {
                let src_path = install_dir.join(Path::new(&file.path));
                if !src_path.is_file() {
                    return Err(UpdateError::DeltaBaseMismatch);
                }
                copy_file_verified(&src_path, &dest_path, &pkg_file).map_err(
                    |error| match error {
                        UpdateError::HashMismatch { .. } | UpdateError::SizeMismatch { .. } => {
                            UpdateError::DeltaBaseMismatch
                        }
                        other => other,
                    },
                )?;
            }
            DeltaMode::Replace => {
                let payload_name = DeltaV2Manifest::payload_name(file);
                let mut entry = archive.by_name(&payload_name).map_err(|_| {
                    UpdateError::InvalidDelta(format!("missing payload {payload_name}"))
                })?;
                write_reader_verified(&mut entry, &dest_path, &pkg_file)?;
            }
            DeltaMode::Patch => {
                let meta = file.patch.as_ref().ok_or_else(|| {
                    UpdateError::InvalidDelta(format!("missing patch metadata for {}", file.path))
                })?;
                let src_path = install_dir.join(Path::new(&file.path));
                let src_meta =
                    std::fs::metadata(&src_path).map_err(|_| UpdateError::DeltaBaseMismatch)?;
                if !src_meta.is_file() || src_meta.len() != meta.base_size {
                    return Err(UpdateError::DeltaBaseMismatch);
                }
                let base_bytes =
                    std::fs::read(&src_path).map_err(|_| UpdateError::DeltaBaseMismatch)?;
                if sha256_hex(&base_bytes) != meta.base_sha256 {
                    return Err(UpdateError::DeltaBaseMismatch);
                }
                let payload_name = DeltaV2Manifest::payload_name(file);
                let entry = archive.by_name(&payload_name).map_err(|_| {
                    UpdateError::InvalidDelta(format!("missing patch {payload_name}"))
                })?;
                let limit = file.size.saturating_add(1024 * 1024);
                let mut patch_bytes = Vec::new();
                entry
                    .take(limit + 1)
                    .read_to_end(&mut patch_bytes)
                    .map_err(|error| UpdateError::InvalidDelta(error.to_string()))?;
                if patch_bytes.len() as u64 > limit {
                    return Err(UpdateError::TooLarge {
                        path: PathBuf::from(&payload_name),
                        limit,
                        actual: patch_bytes.len() as u64,
                    });
                }
                let patched = apply_patch(&base_bytes, &patch_bytes, file.size as usize)?;
                if sha256_hex(&patched) != file.sha256 {
                    return Err(UpdateError::HashMismatch {
                        path: PathBuf::from(&file.path),
                    });
                }
                write_atomic_file(&dest_path, &patched)?;
            }
        }
    }

    let canonical = expected_index.to_json();
    write_atomic_file(&staging_app_dir.join(PACKAGE_JSON), &canonical)?;
    Ok(())
}

fn package_index(entries: &BTreeMap<String, Vec<u8>>) -> Result<PackageIndex> {
    let raw = entries
        .get(PACKAGE_JSON)
        .ok_or_else(|| UpdateError::InvalidPackage("package.json is missing".into()))?;
    PackageIndex::parse(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package::{pack_with_index, unpack, verify_dir_exact};
    use std::fs;

    fn pseudo_exe(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed | 1;
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            out.extend_from_slice(&state.to_le_bytes());
        }
        out.truncate(len);
        out
    }

    #[test]
    fn v2_patch_handles_binary_shift_and_direct_disk_apply() {
        let temp = tempfile::tempdir().unwrap();
        let base_dir = temp.path().join("base");
        let target_dir = temp.path().join("target");
        fs::create_dir_all(&base_dir).unwrap();
        fs::create_dir_all(&target_dir).unwrap();

        let base_exe = pseudo_exe(2 * 1024 * 1024, 0x1234_5678);
        let mut target_exe = Vec::with_capacity(base_exe.len() + 137);
        target_exe.extend_from_slice(&base_exe[..4000]);
        target_exe.extend_from_slice(&[0xCCu8; 137]);
        target_exe.extend_from_slice(&base_exe[4000..]);

        fs::write(base_dir.join("Voxhold.exe"), &base_exe).unwrap();
        fs::write(base_dir.join("unchanged.dat"), b"same-bytes").unwrap();
        fs::write(target_dir.join("Voxhold.exe"), &target_exe).unwrap();
        fs::write(target_dir.join("unchanged.dat"), b"same-bytes").unwrap();
        fs::write(target_dir.join("README.md"), b"release 2").unwrap();

        let base_packed = pack_with_index(&base_dir, "0.2.6").unwrap();
        let target_packed = pack_with_index(&target_dir, "0.3.0").unwrap();

        let patch_zip = create_v2(&base_packed.bytes, &target_packed.bytes).unwrap();
        assert!(
            patch_zip.len() < target_packed.bytes.len() / 10,
            "patch_zip {} vs target_zip {}",
            patch_zip.len(),
            target_packed.bytes.len()
        );
        let manifest = read_v2_manifest(&patch_zip).unwrap();
        assert_eq!(manifest.schema, DELTA_SCHEMA_V2);
        let exe_entry = manifest
            .files
            .iter()
            .find(|f| f.path == "Voxhold.exe")
            .unwrap();
        assert_eq!(exe_entry.mode, DeltaMode::Patch);
        let unchanged = manifest
            .files
            .iter()
            .find(|f| f.path == "unchanged.dat")
            .unwrap();
        assert_eq!(unchanged.mode, DeltaMode::Copy);
        let readme = manifest
            .files
            .iter()
            .find(|f| f.path == "README.md")
            .unwrap();
        assert_eq!(readme.mode, DeltaMode::Replace);

        let install = temp.path().join("install");
        let base_index = unpack(&base_packed.bytes, &install).unwrap();
        assert!(verify_installed_files_on_disk(&install, &base_index));

        let patch_path = temp.path().join("patch.zip");
        fs::write(&patch_path, &patch_zip).unwrap();
        let staged_app = temp.path().join("staged_app");
        apply_v2_to_dir(
            &install,
            &patch_path,
            &staged_app,
            "0.3.0",
            &target_packed.index.files,
        )
        .unwrap();
        verify_dir_exact(&staged_app, &target_packed.index).unwrap();
        assert_eq!(
            fs::read(staged_app.join("Voxhold.exe")).unwrap(),
            target_exe
        );
        assert_eq!(
            fs::read(staged_app.join("README.md")).unwrap(),
            b"release 2"
        );
    }
}
