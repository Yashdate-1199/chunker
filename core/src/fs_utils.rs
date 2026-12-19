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

pub(crate) fn is_stale_tmp_name(name: &str) -> bool {
    name == "manifest.json.tmp"
        || name
            .strip_suffix(".tmp")
            .and_then(parse_canonical_chunk_index)
            .is_some()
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
    clean_matching_entries_with_selector(entries, is_stale_tmp_name, inspect)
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

#[cfg(windows)]
pub(crate) fn is_reparse_point(attrs: u32) -> bool {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[derive(Debug, PartialEq, Eq)]
enum CleanupAction {
    Refuse,
    Remove,
    Skip,
}

fn cleanup_action(
    #[cfg(windows)] attrs: u32,
    #[cfg(not(windows))] is_link: bool,
    is_file: bool,
) -> CleanupAction {
    #[cfg(windows)]
    let is_link = is_reparse_point(attrs);

    if is_link {
        CleanupAction::Refuse
    } else if is_file {
        CleanupAction::Remove
    } else {
        CleanupAction::Skip
    }
}

fn inspect_cleanup_entry(path: &Path) -> std::io::Result<bool> {
    #[cfg(windows)]
    use std::os::windows::fs::MetadataExt;

    let meta = std::fs::symlink_metadata(path)?;
    #[cfg(windows)]
    let action = cleanup_action(meta.file_attributes(), meta.is_file());
    #[cfg(not(windows))]
    let action = cleanup_action(meta.is_symlink(), meta.is_file());
    match action {
        CleanupAction::Refuse => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "Cleanup refused to delete {} because it is a link or a Windows reparse point.",
                path.display()
            ),
        )),
        CleanupAction::Remove => Ok(true),
        CleanupAction::Skip => Ok(false),
    }
}

/// Cleans up stale temporary files left behind by interrupted operations.
///
/// Strictly scoped to delete only `<canonical chunk name>.tmp` (any index matching
/// `format!("part-{idx:04}.chk.tmp")`, with four digits as minimum width and indexes
/// above 9999 valid) and `manifest.json.tmp`. Propagates directory read, iteration,
/// metadata, and removal I/O errors, tolerating only `NotFound` on a selected entry
/// that disappears before metadata or removal.
///
/// Standalone cleanup now keeps selected live file links instead of deleting them.
/// Broken links, directory links and Windows junctions that could previously pass
/// silently now stop cleanup too. Both helpers report the path for these entries,
/// link loops and any other Windows entry marked as a reparse point. Earlier
/// deletions remain in effect. Split keeps its existing behavior.
pub fn clean_stale_tmp_files(bundle_dir: &Path) -> Result<(), ChunkerError> {
    let entries = std::fs::read_dir(bundle_dir)?.map(|res| res.map(|e| e.path()));
    clean_stale_tmp_files_with_entries_unstable(entries, inspect_cleanup_entry)
}

/// Cleans up orphan chunk files with index >= `start_index`.
///
/// Strictly scoped to delete only canonical chunk files matching
/// `format!("part-{idx:04}.chk")` (with four digits as minimum width and indexes
/// above 9999 valid) where `idx >= start_index`. Propagates directory read, iteration,
/// metadata, and removal I/O errors, tolerating only `NotFound` on a selected entry
/// that disappears before metadata or removal.
///
/// Standalone cleanup now keeps selected live file links instead of deleting them.
/// Broken links, directory links and Windows junctions that could previously pass
/// silently now stop cleanup too. Both helpers report the path for these entries,
/// link loops and any other Windows entry marked as a reparse point. Earlier
/// deletions remain in effect. Split keeps its existing behavior.
pub fn clean_orphan_chunks(bundle_dir: &Path, start_index: usize) -> Result<(), ChunkerError> {
    let entries = std::fs::read_dir(bundle_dir)?.map(|res| res.map(|e| e.path()));
    clean_orphan_chunks_with_entries_unstable(entries, start_index, inspect_cleanup_entry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{Error, ErrorKind};

    #[cfg(windows)]
    #[test]
    fn cleanup_file_like_reparse_point_is_refused_first() {
        assert_eq!(cleanup_action(0x420, true), CleanupAction::Refuse);
        assert_eq!(cleanup_action(0x20, true), CleanupAction::Remove);
        assert_eq!(cleanup_action(0x1020, true), CleanupAction::Remove);
    }

    #[cfg(windows)]
    #[test]
    fn cleanup_directory_like_reparse_point_is_refused_first() {
        assert_eq!(cleanup_action(0x410, false), CleanupAction::Refuse);
        assert_eq!(cleanup_action(0x1010, false), CleanupAction::Skip);
    }

    #[test]
    fn source_protection_missing_at_approved_removal_continues() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("manifest.json.tmp");
        let next = tmp.path().join("part-0009.chk.tmp");
        fs::write(&next, b"delete").unwrap();
        let mut calls = Vec::new();
        clean_stale_tmp_files_with_entries_unstable(
            [Ok(missing.clone()), Ok(next.clone())],
            |path| {
                calls.push(path.to_owned());
                // The recheck succeeded; simulate absence only at the real remove.
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(calls, [missing, next.clone()]);
        assert!(!next.try_exists().unwrap());
    }

    #[test]
    fn cleanup_missing_at_inspection_continues() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("part-0000.chk.tmp");
        let next = temp.path().join("part-0001.chk.tmp");
        fs::write(&next, b"remove").unwrap();
        let mut paths = [Ok(missing.clone()), Ok(next.clone())].into_iter();
        let mut pulls = 0;
        let entries = std::iter::from_fn(|| {
            pulls += 1;
            assert!(pulls <= 3, "extra entry pull");
            paths.next()
        });
        let mut inspected = Vec::new();
        clean_stale_tmp_files_with_entries_unstable(entries, |path| {
            assert!(inspected.len() < 2, "extra inspection");
            inspected.push(path.to_owned());
            let result = inspect_cleanup_entry(path);
            if path == missing {
                assert_eq!(result.as_ref().unwrap_err().kind(), ErrorKind::NotFound);
            }
            result
        })
        .unwrap();
        assert_eq!(pulls, 3);
        assert_eq!(inspected, [missing, next.clone()]);
        assert_eq!(
            fs::symlink_metadata(next).unwrap_err().kind(),
            ErrorKind::NotFound
        );
    }

    #[test]
    fn cleanup_inspector_preserves_other_lookup_errors() {
        let temp = tempfile::tempdir().unwrap();
        let control = fs::symlink_metadata(temp.path().join("control\0")).unwrap_err();
        assert_ne!(control.kind(), ErrorKind::NotFound);
        let path = temp.path().join("invalid\0").join("part-0000.chk");
        let error = clean_orphan_chunks_with_entries_unstable([Ok(path)], 0, inspect_cleanup_entry)
            .unwrap_err();
        let ChunkerError::Io(inner) = &error else {
            panic!("expected I/O error, got {error:?}");
        };
        assert_eq!(inner.kind(), control.kind());
        assert_eq!(inner.raw_os_error(), control.raw_os_error());
        assert_eq!(inner.to_string(), control.to_string());
        assert_eq!(error.to_string(), format!("I/O error: {control}"));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn a1_06_native_ordered_refusal() {
        use std::io::Write;

        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("bundle");
        let target = temp.path().join("outside");
        fs::create_dir(&dir).unwrap();
        fs::create_dir(&target).unwrap();
        let first = dir.join("part-0000.chk.tmp");
        let link = dir.join("part-0001.chk.tmp");
        let later = dir.join("part-0002.chk.tmp");
        let child = target.join("sentinel");
        fs::write(&first, b"first").unwrap();
        fs::write(&child, b"outside").unwrap();
        fs::write(&later, b"later").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).unwrap();
        #[cfg(windows)]
        {
            let output = std::process::Command::new("cmd")
                .args(["/D", "/C", "mklink", "/J"])
                .arg(&link)
                .arg(&target)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        }
        let stored = fs::read_link(&link).unwrap();
        let check = || {
            assert_eq!(fs::read_link(&link).unwrap(), stored);
            assert_eq!(fs::read_to_string(&child).unwrap(), "outside");
            assert_eq!(fs::read_to_string(&later).unwrap(), "later");
        };
        check();
        let mut paths = [first.clone(), link.clone(), later.clone()].into_iter();
        let mut pulls = 0;
        let entries = std::iter::from_fn(|| {
            pulls += 1;
            assert!(pulls <= 2, "pulled another entry after refusal");
            if pulls == 2 {
                assert_eq!(
                    fs::symlink_metadata(&first).unwrap_err().kind(),
                    ErrorKind::NotFound
                );
            }
            paths.next().map(Ok)
        });
        let mut inspected = Vec::new();
        let error = clean_stale_tmp_files_with_entries_unstable(entries, |path| {
            assert!(inspected.len() < 2, "extra inspection");
            inspected.push(path.to_owned());
            inspect_cleanup_entry(path)
        })
        .unwrap_err();
        let expected = format!(
            "Cleanup refused to delete {} because it is a link or a Windows reparse point.",
            link.display()
        );
        let ChunkerError::Io(inner) = &error else {
            panic!("expected I/O refusal, got {error:?}");
        };
        assert_eq!(inner.kind(), ErrorKind::InvalidData);
        assert_eq!(inner.to_string(), expected);
        assert_eq!(error.to_string(), format!("I/O error: {expected}"));
        assert_eq!(pulls, 2);
        assert_eq!(
            fs::symlink_metadata(&first).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        check();
        assert_eq!(inspected, [first, link]);
        writeln!(
            std::io::stderr().lock(),
            "A1-06 completed a1_06_native_ordered_refusal"
        )
        .unwrap();
    }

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
