//! Binary and block patches for large files such as the application executable.
//!
//! Supports two formats in [`apply_patch`]:
//! - `VXZS`: zstd dictionary patch (used by schema-2 delta bundles) that handles
//!   arbitrary byte shifts, insertions and `rel32` call displacement changes;
//! - `VXD1`: legacy 4 KiB aligned copy/literal block patch (kept for schema-1
//!   backward compatibility with `v0.3.0` clients).

use std::collections::HashMap;
use std::io::{Cursor, Read, Write};

use sha2::{Digest, Sha256};

use crate::error::{Result, UpdateError};

const LEGACY_MAGIC: &[u8; 4] = b"VXD1";
const VXZS_MAGIC: &[u8; 4] = b"VXZS";
const VXZS_VERSION: u8 = 1;
const VXZS_HEADER_LEN: usize = 4 + 1 + 8;
const VXZS_COMPRESSION_LEVEL: i32 = 9;
const VXZS_MIN_WINDOW_LOG: u32 = 10;
const VXZS_MAX_WINDOW_LOG: u32 = 27;

const OP_COPY: u8 = 0;
const OP_LITERAL: u8 = 1;
/// Block size used when matching base content in legacy `VXD1` patches.
pub const BLOCK_SIZE: usize = 4096;
const MAX_OPS: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Copy { offset: usize, len: usize },
    Literal { start: usize, len: usize },
}

fn vxzs_window_log(base_len: usize, target_len: usize) -> u32 {
    let needed = base_len.saturating_add(target_len).max(1024);
    let bits = usize::BITS - (needed - 1).leading_zeros();
    bits.clamp(VXZS_MIN_WINDOW_LOG, VXZS_MAX_WINDOW_LOG)
}

/// Create a `VXZS` zstd dictionary patch from `base` to `target`.
///
/// Returns `None` when `target` is empty or the patch would not be smaller
/// than `target`.
pub fn create_patch(base: &[u8], target: &[u8]) -> Option<Vec<u8>> {
    if target.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(VXZS_HEADER_LEN + target.len() / 8);
    out.extend_from_slice(VXZS_MAGIC);
    out.push(VXZS_VERSION);
    out.extend_from_slice(&(target.len() as u64).to_le_bytes());

    let mut encoder =
        zstd::stream::write::Encoder::with_dictionary(out, VXZS_COMPRESSION_LEVEL, base).ok()?;
    encoder
        .window_log(vxzs_window_log(base.len(), target.len()))
        .ok()?;
    encoder.write_all(target).ok()?;
    let patch = encoder.finish().ok()?;
    if patch.len() >= target.len() {
        None
    } else {
        Some(patch)
    }
}

/// Create a legacy `VXD1` 4 KiB aligned block patch from `base` to `target`.
///
/// Kept for `schema: 1` deltas so `<= 0.3.0` clients can apply them without
/// encountering `VXZS` magic. Returns `None` when the patch would not be
/// smaller than `target`.
pub fn create_legacy_vxdp_patch(base: &[u8], target: &[u8]) -> Option<Vec<u8>> {
    if target.is_empty() {
        return None;
    }
    let mut index: HashMap<[u8; 32], Vec<(usize, usize)>> = HashMap::new();
    let mut offset = 0;
    while offset < base.len() {
        let len = BLOCK_SIZE.min(base.len() - offset);
        index
            .entry(digest(&base[offset..offset + len]))
            .or_default()
            .push((offset, len));
        offset += len;
    }

    let mut ops = Vec::new();
    let mut position = 0;
    while position < target.len() {
        let len = BLOCK_SIZE.min(target.len() - position);
        let hash = digest(&target[position..position + len]);
        let found = index.get(&hash).and_then(|candidates| {
            candidates
                .iter()
                .find(|(_, candidate_len)| *candidate_len == len)
        });
        if let Some((base_offset, _)) = found {
            match ops.last_mut() {
                Some(Op::Copy {
                    offset: previous,
                    len: previous_len,
                }) if *previous + *previous_len == *base_offset => {
                    *previous_len += len;
                }
                _ => ops.push(Op::Copy {
                    offset: *base_offset,
                    len,
                }),
            }
        } else {
            match ops.last_mut() {
                Some(Op::Literal {
                    start: previous,
                    len: previous_len,
                }) if *previous + *previous_len == position => {
                    *previous_len += len;
                }
                _ => ops.push(Op::Literal {
                    start: position,
                    len,
                }),
            }
        }
        position += len;
    }

    let mut patch = Vec::new();
    patch.extend_from_slice(LEGACY_MAGIC);
    for op in ops {
        match op {
            Op::Copy { offset, len } => {
                patch.push(OP_COPY);
                patch.extend_from_slice(&(len as u32).to_le_bytes());
                patch.extend_from_slice(&(offset as u64).to_le_bytes());
            }
            Op::Literal { start, len } => {
                patch.push(OP_LITERAL);
                patch.extend_from_slice(&(len as u32).to_le_bytes());
                patch.extend_from_slice(&target[start..start + len]);
            }
        }
    }
    if patch.len() >= target.len() {
        None
    } else {
        Some(patch)
    }
}

/// Apply a `VXZS` or legacy `VXD1` patch to `base`, producing exactly `expected_len` bytes.
pub fn apply_patch(base: &[u8], patch: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    if patch.len() < 4 {
        return Err(UpdateError::InvalidDelta("patch header is invalid".into()));
    }
    if &patch[..4] == VXZS_MAGIC {
        apply_vxzs_patch(base, patch, expected_len)
    } else if &patch[..4] == LEGACY_MAGIC {
        apply_legacy_vxdp_patch(base, patch, expected_len)
    } else {
        Err(UpdateError::InvalidDelta("patch header is invalid".into()))
    }
}

fn apply_vxzs_patch(base: &[u8], patch: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    if patch.len() < VXZS_HEADER_LEN {
        return Err(UpdateError::InvalidDelta(
            "VXZS patch header is truncated".into(),
        ));
    }
    let version = patch[4];
    if version != VXZS_VERSION {
        return Err(UpdateError::InvalidDelta(format!(
            "unsupported VXZS patch version {version}"
        )));
    }
    let declared_len = u64::from_le_bytes(
        patch[5..13]
            .try_into()
            .expect("eight-byte VXZS target length"),
    );
    if declared_len != expected_len as u64 {
        return Err(UpdateError::SizeMismatch {
            path: "patch".into(),
            expected: expected_len as u64,
            actual: declared_len,
        });
    }

    let mut decoder =
        zstd::stream::read::Decoder::with_dictionary(Cursor::new(&patch[VXZS_HEADER_LEN..]), base)
            .map_err(|error| {
                UpdateError::InvalidDelta(format!("VXZS decoder init failed: {error}"))
            })?;
    decoder
        .window_log_max(VXZS_MAX_WINDOW_LOG)
        .map_err(|error| {
            UpdateError::InvalidDelta(format!("VXZS window config failed: {error}"))
        })?;

    let mut output = Vec::with_capacity(expected_len);
    let limit = (expected_len as u64).saturating_add(1);
    decoder
        .take(limit)
        .read_to_end(&mut output)
        .map_err(|error| UpdateError::InvalidDelta(format!("VXZS decode failed: {error}")))?;
    if output.len() != expected_len {
        return Err(UpdateError::SizeMismatch {
            path: "patch".into(),
            expected: expected_len as u64,
            actual: output.len() as u64,
        });
    }
    Ok(output)
}

fn apply_legacy_vxdp_patch(base: &[u8], patch: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    if patch.len() < LEGACY_MAGIC.len() || &patch[..LEGACY_MAGIC.len()] != LEGACY_MAGIC {
        return Err(UpdateError::InvalidDelta("patch header is invalid".into()));
    }
    let mut output = Vec::with_capacity(expected_len);
    let mut cursor = LEGACY_MAGIC.len();
    let mut ops = 0usize;
    while cursor < patch.len() {
        ops += 1;
        if ops > MAX_OPS {
            return Err(UpdateError::InvalidDelta(
                "patch has too many operations".into(),
            ));
        }
        let kind = *patch
            .get(cursor)
            .ok_or_else(|| UpdateError::InvalidDelta("patch is truncated".into()))?;
        cursor += 1;
        let len = read_u32(patch, &mut cursor)? as usize;
        match kind {
            OP_COPY => {
                let offset = read_u64(patch, &mut cursor)? as usize;
                let end = offset
                    .checked_add(len)
                    .ok_or_else(|| UpdateError::InvalidDelta("patch copy overflows".into()))?;
                if end > base.len() {
                    return Err(UpdateError::InvalidDelta(
                        "patch copy leaves the base file".into(),
                    ));
                }
                if output.len() + len > expected_len {
                    return Err(UpdateError::InvalidDelta(
                        "patch produces more than the expected size".into(),
                    ));
                }
                output.extend_from_slice(&base[offset..end]);
            }
            OP_LITERAL => {
                let end = cursor
                    .checked_add(len)
                    .ok_or_else(|| UpdateError::InvalidDelta("patch literal overflows".into()))?;
                if end > patch.len() {
                    return Err(UpdateError::InvalidDelta(
                        "patch literal is truncated".into(),
                    ));
                }
                if output.len() + len > expected_len {
                    return Err(UpdateError::InvalidDelta(
                        "patch produces more than the expected size".into(),
                    ));
                }
                output.extend_from_slice(&patch[cursor..end]);
                cursor = end;
            }
            _ => {
                return Err(UpdateError::InvalidDelta(format!(
                    "unknown patch operation {kind}"
                )))
            }
        }
    }
    if output.len() != expected_len {
        return Err(UpdateError::SizeMismatch {
            path: "patch".into(),
            expected: expected_len as u64,
            actual: output.len() as u64,
        });
    }
    Ok(output)
}

fn read_u32(patch: &[u8], cursor: &mut usize) -> Result<u32> {
    let end = cursor
        .checked_add(4)
        .ok_or_else(|| UpdateError::InvalidDelta("patch offset overflows".into()))?;
    let slice = patch
        .get(*cursor..end)
        .ok_or_else(|| UpdateError::InvalidDelta("patch is truncated".into()))?;
    *cursor = end;
    Ok(u32::from_le_bytes(slice.try_into().expect("four bytes")))
}

fn read_u64(patch: &[u8], cursor: &mut usize) -> Result<u64> {
    let end = cursor
        .checked_add(8)
        .ok_or_else(|| UpdateError::InvalidDelta("patch offset overflows".into()))?;
    let slice = patch
        .get(*cursor..end)
        .ok_or_else(|| UpdateError::InvalidDelta("patch is truncated".into()))?;
    *cursor = end;
    Ok(u64::from_le_bytes(slice.try_into().expect("eight bytes")))
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::package::sha256_hex;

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
    fn patch_is_smaller_and_round_trips() {
        let base = pseudo_exe(256 * 1024, 0x1234_5678);
        let mut target = base.clone();
        target[100 * 1024..100 * 1024 + 32].copy_from_slice(&[0xABu8; 32]);

        let patch = create_patch(&base, &target).expect("VXZS patch should win");
        assert!(patch.starts_with(VXZS_MAGIC));
        assert!(patch.len() < target.len() / 20);
        let restored = apply_patch(&base, &patch, target.len()).unwrap();
        assert_eq!(restored, target);

        let legacy = create_legacy_vxdp_patch(&base, &target).expect("VXD1 patch should win");
        assert!(legacy.starts_with(LEGACY_MAGIC));
        assert_eq!(apply_patch(&base, &legacy, target.len()).unwrap(), target);
    }

    #[test]
    fn vxzs_handles_4mib_binary_shift_and_rel32_mutations_under_5_percent() {
        let base = pseudo_exe(4 * 1024 * 1024, 0xCAFE_BABE_1234_5678);
        // Insert 137 bytes at offset 4000 (shifting 99.9% of 4 KiB boundaries, including block 0).
        let mut target = Vec::with_capacity(base.len() + 137);
        target.extend_from_slice(&base[..4000]);
        target.extend_from_slice(&[0x90u8; 137]);
        target.extend_from_slice(&base[4000..]);

        // Mutate 500 4-byte rel32 call displacements spread across the binary.
        let stride = (target.len() - 8192) / 500;
        for idx in 0..500 {
            let pos = 8192 + idx * stride;
            let val = u32::from_le_bytes(target[pos..pos + 4].try_into().unwrap());
            target[pos..pos + 4].copy_from_slice(&val.wrapping_add(137).to_le_bytes());
        }

        let legacy = create_legacy_vxdp_patch(&base, &target);
        assert!(
            legacy.is_none(),
            "legacy fixed 4 KiB block matcher collapses on a 137-byte shift"
        );
        let patch = create_patch(&base, &target).expect("VXZS patch must succeed");
        let ratio = (patch.len() as f64) / (target.len() as f64);
        eprintln!(
            "VXZS 4 MiB binary-shift benchmark: target={} bytes, vxzs={} bytes ({:.3}%), legacy=None",
            target.len(),
            patch.len(),
            ratio * 100.0
        );
        assert!(
            ratio < 0.05,
            "VXZS patch {} bytes ({:.2}% of {} bytes) must stay below 5%",
            patch.len(),
            ratio * 100.0,
            target.len()
        );
        let restored = apply_patch(&base, &patch, target.len()).unwrap();
        assert_eq!(sha256_hex(&restored), sha256_hex(&target));
    }

    #[test]
    fn unrelated_content_uses_literals() {
        let base = vec![7u8; 8192];
        let target = vec![9u8; 8192];
        assert!(create_legacy_vxdp_patch(&base, &target).is_none());

        let rand_base = pseudo_exe(16 * 1024, 0x1111_2222_3333_4444);
        let rand_target = pseudo_exe(16 * 1024, 0x9999_AAAA_BBBB_CCCC);
        assert!(create_patch(&rand_base, &rand_target).is_none());
    }

    #[test]
    fn rejects_broken_patches_and_caps_oom() {
        let base = vec![1u8; 100];
        assert!(apply_patch(&base, b"nope", 100).is_err());

        let mut legacy = Vec::new();
        legacy.extend_from_slice(LEGACY_MAGIC);
        legacy.push(OP_COPY);
        legacy.extend_from_slice(&1000u32.to_le_bytes());
        legacy.extend_from_slice(&0u64.to_le_bytes());
        assert!(apply_patch(&base, &legacy, 1000).is_err());

        // VXZS with mismatched declared size or oversized decompressed payload is rejected.
        let mut target = vec![0x5Au8; 8192];
        target[100..200].copy_from_slice(&pseudo_exe(100, 0x4242));
        let vxzs = create_patch(&vec![0u8; 8192], &target).unwrap();
        assert!(apply_patch(&vec![0u8; 8192], &vxzs, 128).is_err());
        let mut tampered_header = vxzs.clone();
        tampered_header[5..13].copy_from_slice(&128u64.to_le_bytes());
        assert!(apply_patch(&vec![0u8; 8192], &tampered_header, 128).is_err());
    }
}
