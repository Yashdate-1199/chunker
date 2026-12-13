use std::path::{Path, PathBuf};

use crate::error::ChunkerError;
use crate::security::safe_parent;

/// Checks that the filesystem hosting `target_dir` has sufficient free space.
///
/// Required space is calculated as `(total_bytes - existing_valid_bytes) + overhead`,
/// using saturating arithmetic.
pub fn check_free_space(
    target_dir: &Path,
    total_bytes: u64,
    existing_valid_bytes: u64,
    overhead: u64,
) -> Result<(), ChunkerError> {
    check_free_space_with(
        target_dir,
        total_bytes,
        existing_valid_bytes,
        overhead,
        |dir| fs4::available_space(dir),
    )
}

pub(crate) fn check_free_space_with(
    target_dir: &Path,
    total_bytes: u64,
    existing_valid_bytes: u64,
    overhead: u64,
    available_space: impl FnOnce(&Path) -> std::io::Result<u64>,
) -> Result<(), ChunkerError> {
    let required = total_bytes
        .saturating_sub(existing_valid_bytes)
        .saturating_add(overhead);

    let dir = if target_dir.exists() {
        target_dir
    } else {
        safe_parent(target_dir)
    };

    let available = available_space(dir)?;
    if available < required {
        return Err(ChunkerError::InsufficientSpace {
            required,
            available,
            target: dir.to_path_buf(),
        });
    }
    Ok(())
}

fn handle_remove_result(res: std::io::Result<()>) -> Result<(), ChunkerError> {
    match res {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(ChunkerError::Io(e)),
    }
}

/// Parses a canonical chunk filename (`format!("part-{idx:04}.chk")`) and returns its index.
///
/// Four digits is the minimum zero-padded width; indexes above 9999 stay valid.
pub(crate) fn parse_canonical_chunk_index(name: &str) -> Option<usize> {
    let rest = name.strip_prefix("part-")?.strip_suffix(".chk")?;
    let idx: usize = rest.parse().ok()?;
    if name == format!("part-{idx:04}.chk") {
        Some(idx)
    } else {
        None
    }
}

fn clean_matching_entries_with_selector<I, P, M>(
    entries: I,
    mut should_clean: P,
    mut inspect: M,
) -> Result<(), ChunkerError>
where
    I: IntoIterator<Item = std::io::Result<PathBuf>>,
    P: FnMut(&str) -> bool,
    M: FnMut(&Path) -> std::io::Result<bool>,
{
    for entry_res in entries {
        let path = entry_res?;
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !should_clean(name) {
            continue;
        }
        let is_file = match inspect(&path) {
            Ok(is_file) => is_file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(ChunkerError::Io(e)),
        };
        if is_file {
            handle_remove_result(std::fs::remove_file(&path))?;
        }
    }
    Ok(())
}

#[doc(hidden)]
pub fn clean_stale_tmp_files_with_entries_unstable<I, M>(
    entries: I,
    inspect: M,
) -> Result<(), ChunkerError>
where
    I: IntoIterator<Item = std::io::Result<PathBuf>>,
    M: FnMut(&Path) -> std::io::Result<bool>,
{
    clean_matching_entries_with_selector(
        entries,
        |name| {
            let is_stale_chunk = name
                .strip_suffix(".tmp")
                .and_then(parse_canonical_chunk_index)
                .is_some();
            let is_stale_manifest = name == "manifest.json.tmp";
            is_stale_chunk || is_stale_manifest
        },
        inspect,
    )
}

#[doc(hidden)]
pub fn clean_orphan_chunks_with_entries_unstable<I, M>(
    entries: I,
    start_index: usize,
    inspect: M,
) -> Result<(), ChunkerError>
where
    I: IntoIterator<Item = std::io::Result<PathBuf>>,
    M: FnMut(&Path) -> std::io::Result<bool>,
{
    clean_matching_entries_with_selector(
        entries,
        |name| parse_canonical_chunk_index(name).is_some_and(|idx| idx >= start_index),
        inspect,
    )
}

/// Cleans up stale temporary files left behind by interrupted operations.
///
/// Strictly scoped to delete only `<canonical chunk name>.tmp` (any index matching
/// `format!("part-{idx:04}.chk.tmp")`, with four digits as minimum width and indexes
/// above 9999 valid) and `manifest.json.tmp`. Propagates directory read, iteration,
/// metadata, and removal I/O errors, tolerating only `NotFound` on a selected entry
/// that disappears before metadata or removal.
pub fn clean_stale_tmp_files(bundle_dir: &Path) -> Result<(), ChunkerError> {
    let entries = std::fs::read_dir(bundle_dir)?.map(|res| res.map(|e| e.path()));
    clean_stale_tmp_files_with_entries_unstable(entries, |path| {
        std::fs::metadata(path).map(|m| m.is_file())
    })
}

/// Cleans up orphan chunk files with index >= `start_index`.
///
/// Strictly scoped to delete only canonical chunk files matching
/// `format!("part-{idx:04}.chk")` (with four digits as minimum width and indexes
/// above 9999 valid) where `idx >= start_index`. Propagates directory read, iteration,
/// metadata, and removal I/O errors, tolerating only `NotFound` on a selected entry
/// that disappears before metadata or removal.
pub fn clean_orphan_chunks(bundle_dir: &Path, start_index: usize) -> Result<(), ChunkerError> {
    let entries = std::fs::read_dir(bundle_dir)?.map(|res| res.map(|e| e.path()));
    clean_orphan_chunks_with_entries_unstable(entries, start_index, |path| {
        std::fs::metadata(path).map(|m| m.is_file())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error, ErrorKind};

    #[test]
    fn test_handle_remove_result_ok() {
        assert!(handle_remove_result(Ok(())).is_ok());
    }

    #[test]
    fn test_handle_remove_result_not_found_is_ok() {
        let not_found = Error::new(ErrorKind::NotFound, "file not found");
        assert!(handle_remove_result(Err(not_found)).is_ok());
    }

    #[test]
    fn test_handle_remove_result_permission_denied_propagates() {
        let perm_denied = Error::new(ErrorKind::PermissionDenied, "permission denied");
        let res = handle_remove_result(Err(perm_denied));
        match res {
            Err(ChunkerError::Io(err)) => {
                assert_eq!(err.kind(), ErrorKind::PermissionDenied);
            }
            other => panic!("expected ChunkerError::Io(PermissionDenied), got {other:?}"),
        }
    }
}
