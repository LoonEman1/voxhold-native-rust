use super::*;
use std::fs;

fn sample_dir(root: &Path) {
    fs::create_dir_all(root.join("assets")).unwrap();
    fs::write(root.join("Voxhold.exe"), b"binary payload").unwrap();
    fs::write(root.join("assets").join("icon.svg"), b"<svg/>").unwrap();
    fs::write(root.join("README.md"), b"readme").unwrap();
}

#[test]
fn pack_is_deterministic() {
    let temp = tempfile::tempdir().unwrap();
    sample_dir(temp.path());
    let first = pack_with_index(temp.path(), "1.2.3").unwrap();
    let second = pack_with_index(temp.path(), "1.2.3").unwrap();
    assert_eq!(first.sha256, second.sha256);
    assert_eq!(first.bytes, second.bytes);
    assert_eq!(first.index.files.len(), 3);
    assert_eq!(first.index.files[0].path, "README.md");
}

#[test]
fn unpack_round_trips_and_repacks() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    sample_dir(&source);
    let packed = pack_with_index(&source, "1.2.3").unwrap();

    let installed = temp.path().join("installed");
    let index = unpack(&packed.bytes, &installed).unwrap();
    assert_eq!(index, packed.index);
    assert_eq!(
        fs::read(installed.join("Voxhold.exe")).unwrap(),
        b"binary payload"
    );
    assert!(installed.join(PACKAGE_JSON).exists());

    let repacked = repack_installed(&installed, &index).unwrap();
    assert_eq!(repacked.sha256, packed.sha256);
}

#[test]
fn rejects_tampered_archive() {
    let temp = tempfile::tempdir().unwrap();
    sample_dir(temp.path());
    let packed = pack_with_index(temp.path(), "1.2.3").unwrap();
    let mut tampered = packed.bytes.clone();
    let position = tampered.len() / 2;
    tampered[position] ^= 0x01;
    assert!(unpack(&tampered, &temp.path().join("out")).is_err());
}

#[test]
fn unpack_file_streams_and_round_trips() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    sample_dir(&source);
    let packed = pack_with_index(&source, "1.2.3").unwrap();
    let archive = temp.path().join("package.zip");
    fs::write(&archive, &packed.bytes).unwrap();

    let installed = temp.path().join("installed");
    let index = unpack_file(&archive, &installed).unwrap();
    assert_eq!(index, packed.index);
    assert_eq!(
        fs::read(installed.join("Voxhold.exe")).unwrap(),
        b"binary payload"
    );
    assert!(installed.join(PACKAGE_JSON).exists());
    assert_eq!(read_package_json_from_file(&archive).unwrap(), packed.index);
    assert!(temporary_files(&installed).is_empty());
    let repacked = repack_installed(&installed, &index).unwrap();
    assert_eq!(repacked.sha256, packed.sha256);
}

#[test]
fn unpack_file_rejects_a_tampered_archive_without_temporary_files() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    sample_dir(&source);
    let packed = pack_with_index(&source, "1.2.3").unwrap();
    let archive = temp.path().join("package.zip");
    let mut tampered = packed.bytes.clone();
    let position = tampered.len() / 2;
    tampered[position] ^= 0x01;
    fs::write(&archive, &tampered).unwrap();

    let installed = temp.path().join("installed");
    assert!(unpack_file(&archive, &installed).is_err());
    assert!(temporary_files(&installed).is_empty());
}

#[test]
fn unpack_file_verified_rejects_a_mismatched_digest_and_keeps_existing_files() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    sample_dir(&source);
    let packed = pack_with_index(&source, "1.2.3").unwrap();
    let archive = temp.path().join("package.zip");
    fs::write(&archive, &packed.bytes).unwrap();
    let installed = temp.path().join("installed");
    fs::create_dir_all(&installed).unwrap();
    let marker = installed.join("user-notes.txt");
    fs::write(&marker, b"keep me").unwrap();

    // The digest of another file must not admit this archive, and the
    // rejected attempt must not touch the existing installation.
    assert!(matches!(
        unpack_file_verified(&archive, &installed, &sha256_hex(b"another archive")),
        Err(UpdateError::HashMismatch { .. })
    ));
    assert_eq!(fs::read(&marker).unwrap(), b"keep me");
    assert!(!installed.join("Voxhold.exe").exists());
    assert!(temporary_files(&installed).is_empty());

    // Hashing and unpacking share one opened handle; a matching digest
    // still unpacks into the directory that already holds user files.
    let index = unpack_file_verified(&archive, &installed, &packed.sha256).unwrap();
    assert_eq!(index, packed.index);
    assert_eq!(
        fs::read(installed.join("Voxhold.exe")).unwrap(),
        b"binary payload"
    );
    assert_eq!(fs::read(&marker).unwrap(), b"keep me");
    assert!(temporary_files(&installed).is_empty());
}

fn temporary_files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(temporary_files(&path));
        } else if path
            .file_name()
            .map(|name| name.to_string_lossy().contains(".voxhold-part"))
            .unwrap_or(false)
        {
            found.push(path);
        }
    }
    found
}

#[test]
fn rejects_unsafe_paths() {
    assert!(validate_relative_path("../evil").is_err());
    assert!(validate_relative_path("/abs").is_err());
    assert!(validate_relative_path("a\\b").is_err());
    assert!(validate_relative_path("C:/x").is_err());
    assert!(validate_relative_path("a//b").is_err());
    assert_eq!(validate_relative_path("a/b.txt").unwrap(), "a/b.txt");
}

#[test]
fn rejects_windows_device_names_in_any_case() {
    for path in [
        "CON",
        "con",
        "CON.txt",
        "dir/PRN",
        "AUX",
        "nul.log",
        "COM1",
        "com9.txt",
        "dir/LPT1",
        "lpt9.dll",
        "con .txt",
        "COM1 .log",
    ] {
        assert!(validate_relative_path(path).is_err(), "{path}");
    }
    // Names that merely start with a device prefix are fine.
    assert!(validate_relative_path("console.txt").is_ok());
    assert!(validate_relative_path("COM0").is_ok());
    assert!(validate_relative_path("COM10.txt").is_ok());
    assert!(validate_relative_path("LPT0").is_ok());
}

#[test]
fn rejects_trailing_dots_and_spaces() {
    for path in ["a.", "a ", "dir./x", "dir /x", "x.exe.", "dir/x. "] {
        assert!(validate_relative_path(path).is_err(), "{path}");
    }
    assert!(validate_relative_path("a.b/c d.txt").is_ok());
}

fn file(path: &str) -> PackageFile {
    PackageFile {
        path: path.into(),
        size: 1,
        sha256: "a".repeat(64),
    }
}

#[test]
fn rejects_case_insensitive_duplicates() {
    let index = PackageIndex::new("1.0.0", vec![file("A.exe"), file("a.exe")]);
    assert!(matches!(
        index.validate(),
        Err(UpdateError::InvalidPackage(_))
    ));
    let index = PackageIndex::new("1.0.0", vec![file("dir/A.exe"), file("dir/a.exe")]);
    assert!(index.validate().is_err());
    let index = PackageIndex::new("1.0.0", vec![file("a.exe"), file("b.exe")]);
    assert!(index.validate().is_ok());
    let index = PackageIndex::new("1.0.0", vec![file("PACKAGE.JSON")]);
    assert!(index.validate().is_err());
}

#[test]
fn canonical_hash_ignores_order() {
    let a = PackageFile {
        path: "a".into(),
        size: 1,
        sha256: "a".repeat(64),
    };
    let b = PackageFile {
        path: "b".into(),
        size: 2,
        sha256: "b".repeat(64),
    };
    assert_eq!(
        canonical_hash(&[a.clone(), b.clone()]),
        canonical_hash(&[b, a])
    );
}

#[test]
fn verify_dir_exact_rejects_extra_files() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    sample_dir(&source);
    let packed = pack_with_index(&source, "1.2.3").unwrap();
    let app = temp.path().join("app");
    unpack(&packed.bytes, &app).unwrap();
    assert!(verify_dir_exact(&app, &packed.index).is_ok());

    fs::write(app.join("extra.dll"), b"unexpected").unwrap();
    assert!(matches!(
        verify_dir_exact(&app, &packed.index),
        Err(UpdateError::InvalidPackage(_))
    ));
}
