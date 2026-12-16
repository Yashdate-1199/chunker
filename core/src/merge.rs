use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::BUFFER_SIZE;
use crate::error::ChunkerError;
use crate::fs_utils::check_free_space;
use crate::guard::TmpFileGuard;
use crate::manifest::{Manifest, load_manifest};
use crate::progress::{OperationKind, ProgressEvent};
use crate::security::{make_tmp_path, safe_parent};
use crate::stream::{is_cancelled, read_retrying_unstable};

fn is_canonical_member_name(name: &std::ffi::OsStr, manifest: &Manifest) -> bool {
    name == std::ffi::OsStr::new("manifest.json")
        || manifest
            .chunks
            .iter()
            .any(|chunk| name == std::ffi::OsStr::new(&format!("part-{:04}.chk", chunk.index)))
}

fn matching_ascii_case_member_name(name: &std::ffi::OsStr, manifest: &Manifest) -> Option<String> {
    let name_str = name.to_str()?;
    if name_str.eq_ignore_ascii_case("manifest.json") {
        return Some("manifest.json".to_string());
    }
    manifest.chunks.iter().find_map(|chunk| {
        let member_name = format!("part-{:04}.chk", chunk.index);
        name_str
            .eq_ignore_ascii_case(&member_name)
            .then_some(member_name)
    })
}

#[cfg(not(windows))]
fn is_same_dir_entry(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    if a.file_type().is_symlink() != b.file_type().is_symlink() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        a.len() == b.len()
    }
}

#[cfg(windows)]
fn contains_wildcard(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes()
        .iter()
        .any(|&b| b == b'*' || b == b'?')
}

#[cfg(windows)]
mod win_lookup {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::Path;

    const MAX_PATH: usize = 260;
    const INVALID_HANDLE_VALUE: isize = -1;

    #[repr(C)]
    struct FileTime {
        dw_low_date_time: u32,
        dw_high_date_time: u32,
    }

    #[repr(C)]
    struct Win32FindDataW {
        dw_file_attributes: u32,
        ft_creation_time: FileTime,
        ft_last_access_time: FileTime,
        ft_last_write_time: FileTime,
        n_file_size_high: u32,
        n_file_size_low: u32,
        dw_reserved0: u32,
        dw_reserved1: u32,
        c_file_name: [u16; MAX_PATH],
        c_alternate_file_name: [u16; 14],
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FindFirstFileW(
            lp_file_name: *const u16,
            lp_find_file_data: *mut Win32FindDataW,
        ) -> isize;
        fn FindClose(h_find_file: isize) -> i32;
    }

    fn find_stored_entry_name_with<F, C>(
        path: &Path,
        find_first: F,
        close: C,
    ) -> std::io::Result<OsString>
    where
        F: FnOnce(*const u16, *mut Win32FindDataW) -> isize,
        C: FnOnce(isize) -> i32,
    {
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path contains interior NUL byte",
            ));
        }
        wide.push(0);

        let mut data = std::mem::MaybeUninit::<Win32FindDataW>::zeroed();
        let handle = find_first(wide.as_ptr(), data.as_mut_ptr());
        if handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }

        // SAFETY: `FindFirstFileW` succeeded (handle != INVALID_HANDLE_VALUE) and initialized `data`.
        let data = unsafe { data.assume_init() };
        let _ = close(handle);

        let len = data
            .c_file_name
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(data.c_file_name.len());
        Ok(OsString::from_wide(&data.c_file_name[..len]))
    }

    pub(super) fn find_stored_entry_name(path: &Path) -> std::io::Result<OsString> {
        find_stored_entry_name_with(
            path,
            // SAFETY: `p` is NUL-terminated UTF-16 and `d` points to writable `Win32FindDataW`.
            |p, d| unsafe { FindFirstFileW(p, d) },
            // SAFETY: `h` is a valid find handle returned by `FindFirstFileW`.
            |h| unsafe { FindClose(h) },
        )
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn find_close_called_once_on_valid_handle() {
            let mut closed_handles = Vec::new();
            let result = find_stored_entry_name_with(
                Path::new("part-0000.chk"),
                |_ptr, data_ptr| {
                    let name: Vec<u16> = "part-0000.chk\0".encode_utf16().collect();
                    // SAFETY: `data_ptr` points to zeroed `Win32FindDataW` in `find_stored_entry_name_with`.
                    unsafe {
                        (&mut (*data_ptr).c_file_name)[..name.len()].copy_from_slice(&name);
                    }
                    42
                },
                |handle| {
                    closed_handles.push(handle);
                    1
                },
            )
            .expect("valid handle should succeed");

            assert_eq!(result, OsString::from("part-0000.chk"));
            assert_eq!(closed_handles, vec![42]);
        }

        #[test]
        fn find_close_not_called_on_invalid_handle() {
            let mut close_calls = 0usize;
            let result = find_stored_entry_name_with(
                Path::new("missing.chk"),
                |_ptr, _data_ptr| INVALID_HANDLE_VALUE,
                |_handle| {
                    close_calls += 1;
                    1
                },
            );

            assert!(result.is_err());
            assert_eq!(close_calls, 0);
        }

        #[test]
        fn interior_nul_rejected_without_lookup_or_close() {
            let mut find_first_calls = 0usize;
            let mut close_calls = 0usize;
            let err = find_stored_entry_name_with(
                Path::new("part\0-0000.chk"),
                |_ptr, _data_ptr| {
                    find_first_calls += 1;
                    INVALID_HANDLE_VALUE
                },
                |_handle| {
                    close_calls += 1;
                    1
                },
            )
            .expect_err("interior NUL byte must be rejected");

            assert_eq!(find_first_calls, 0);
            assert_eq!(close_calls, 0);
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
            assert_eq!(err.to_string(), "path contains interior NUL byte");
        }
    }
}

fn bundle_member_overwrite_error(destination: &Path) -> ChunkerError {
    ChunkerError::InvalidArgument(format!(
        "Merge output would overwrite a bundle member: {}",
        destination.display()
    ))
}

#[cfg(windows)]
#[derive(Debug)]
struct DestinationLookupError {
    destination: PathBuf,
    source: std::io::Error,
}

#[cfg(windows)]
impl std::fmt::Display for DestinationLookupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Merge output destination could not be checked: {}: {}",
            self.destination.display(),
            self.source
        )
    }
}

#[cfg(windows)]
impl std::error::Error for DestinationLookupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

#[cfg(windows)]
fn wrap_destination_lookup_error(destination: &Path, err: std::io::Error) -> ChunkerError {
    let kind = err.kind();
    ChunkerError::Io(std::io::Error::new(
        kind,
        DestinationLookupError {
            destination: destination.to_path_buf(),
            source: err,
        },
    ))
}

/// Ensures `--force` cannot overwrite an entry inside the current bundle that
/// corresponds to `manifest.json` or a listed canonical chunk `part-{idx:04}.chk`,
/// including via alternate path spellings, linked parents, or directory aliases.
#[cfg(windows)]
fn ensure_not_bundle_member_with_lookup<L>(
    bundle: &Path,
    manifest: &Manifest,
    destination: &Path,
    mut lookup: L,
) -> Result<(), ChunkerError>
where
    L: FnMut(&Path) -> std::io::Result<std::ffi::OsString>,
{
    let canonical_bundle = std::fs::canonicalize(bundle)?;
    let canonical_parent = std::fs::canonicalize(safe_parent(destination))?;
    if canonical_parent != canonical_bundle {
        return Ok(());
    }

    let Some(dest_name) = destination.file_name() else {
        return Ok(());
    };
    if contains_wildcard(dest_name) {
        return Err(ChunkerError::InvalidArgument(format!(
            "Merge output filename contains a wildcard: {}",
            destination.display()
        )));
    }
    if is_canonical_member_name(dest_name, manifest) {
        return Err(bundle_member_overwrite_error(destination));
    }

    match lookup(destination) {
        Ok(stored_name) => {
            if is_canonical_member_name(&stored_name, manifest) {
                return Err(bundle_member_overwrite_error(destination));
            }
            if let Some(canonical_name) = matching_ascii_case_member_name(&stored_name, manifest) {
                let canonical_path = destination.with_file_name(&canonical_name);
                match lookup(&canonical_path) {
                    Ok(canonical_stored_name) if canonical_stored_name == stored_name => {
                        return Err(bundle_member_overwrite_error(destination));
                    }
                    Ok(_) => {}
                    Err(e) if e.raw_os_error() == Some(2) => {}
                    Err(e) => return Err(wrap_destination_lookup_error(destination, e)),
                }
            }
            Ok(())
        }
        Err(e) if e.raw_os_error() == Some(2) => Ok(()),
        Err(e) => Err(wrap_destination_lookup_error(destination, e)),
    }
}

/// Ensures `--force` cannot overwrite an entry inside the current bundle that
/// corresponds to `manifest.json` or a listed canonical chunk `part-{idx:04}.chk`,
/// including via alternate path spellings, linked parents, or directory aliases.
fn ensure_not_bundle_member(
    bundle: &Path,
    manifest: &Manifest,
    destination: &Path,
) -> Result<(), ChunkerError> {
    let bundle = if bundle.as_os_str().is_empty() {
        Path::new(".")
    } else {
        bundle
    };

    #[cfg(windows)]
    {
        ensure_not_bundle_member_with_lookup(
            bundle,
            manifest,
            destination,
            win_lookup::find_stored_entry_name,
        )
    }

    #[cfg(not(windows))]
    {
        let canonical_bundle = std::fs::canonicalize(bundle)?;
        let canonical_parent = std::fs::canonicalize(safe_parent(destination))?;
        if canonical_parent != canonical_bundle {
            return Ok(());
        }

        let Some(dest_name) = destination.file_name() else {
            return Ok(());
        };
        if is_canonical_member_name(dest_name, manifest) {
            return Err(bundle_member_overwrite_error(destination));
        }

        // Look up the target entry under the directory's own rules without following a final symlink.
        let candidate = canonical_parent.join(dest_name);
        let dest_meta = match std::fs::symlink_metadata(&candidate) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(ChunkerError::Io(e)),
        };

        let mut entry_names = Vec::new();
        for entry in std::fs::read_dir(&canonical_parent)? {
            entry_names.push(entry?.file_name());
        }
        let exact_dest_present = entry_names.iter().any(|name| name == dest_name);

        let canonical_candidate_name =
            if let Some(member_name) = matching_ascii_case_member_name(dest_name, manifest) {
                Some(member_name)
            } else if !exact_dest_present && !dest_meta.file_type().is_symlink() {
                match std::fs::canonicalize(&candidate) {
                    Ok(resolved) => resolved
                        .file_name()
                        .and_then(|n| matching_ascii_case_member_name(n, manifest)),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Err(e) => return Err(ChunkerError::Io(e)),
                }
            } else {
                None
            };

        let Some(canonical_name) = canonical_candidate_name else {
            return Ok(());
        };

        let canonical_os = std::ffi::OsStr::new(&canonical_name);
        let exact_canonical_present = entry_names.iter().any(|name| name == canonical_os);

        // When both distinct spellings exist in `read_dir`, `dest_name` selects its own
        // separate directory entry (even if hard-linked to the member).
        if exact_dest_present && exact_canonical_present {
            return Ok(());
        }

        // Check without following a final symlink whether `canonical_name` resolves to the
        // same directory entry as `dest_name`.
        let canonical_path = canonical_parent.join(canonical_os);
        match std::fs::symlink_metadata(&canonical_path) {
            Ok(canon_meta) => {
                if is_same_dir_entry(&dest_meta, &canon_meta) {
                    return Err(bundle_member_overwrite_error(destination));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(ChunkerError::Io(e)),
        }

        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Entry {
    Directory,
    Link,
    #[cfg(windows)]
    Reparse,
    Other,
}

fn inspect_destination(destination: &Path, force: bool) -> Result<(), ChunkerError> {
    let entry = std::fs::symlink_metadata(destination).map(|meta| {
        if meta.is_dir() {
            return Entry::Directory;
        }
        if meta.file_type().is_symlink() {
            return Entry::Link;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Entry::Reparse;
            }
        }
        Entry::Other
    });
    inspect_entry(destination, force, entry, || {
        std::fs::metadata(destination).map(|m| m.file_type())
    })
}

fn inspect_entry(
    destination: &Path,
    force: bool,
    entry: io::Result<Entry>,
    target: impl FnOnce() -> io::Result<std::fs::FileType>,
) -> Result<(), ChunkerError> {
    let directory = || {
        ChunkerError::Io(io::Error::new(
            io::ErrorKind::IsADirectory,
            format!(
                "Merge destination is a directory: {}. Choose another output file or folder.",
                destination.display()
            ),
        ))
    };
    match entry {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
        Ok(Entry::Directory) => return Err(directory()),
        // Follow only for classification. Even a dangling link occupies the
        // name, and rename replaces the link, never the link's target.
        Ok(Entry::Link) => match target() {
            Ok(kind) if kind.is_dir() => return Err(directory()),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        },
        #[cfg(windows)]
        Ok(Entry::Reparse) => {
            let kind = target()?;
            if kind.is_dir() {
                return Err(directory());
            }
            if !kind.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "Cannot determine Merge destination type: {}",
                        destination.display()
                    ),
                )
                .into());
            }
        }
        Ok(Entry::Other) => {}
    }
    if !force {
        return Err(ChunkerError::DestinationAlreadyExists(
            destination.to_owned(),
        ));
    }
    Ok(())
}

enum DefaultOutputRoute {
    SafeParent,
    Canonicalize { use_cur_dir_fallback: bool },
    LiteralRoot,
}

fn classify_default_output_route(bundle: &Path) -> DefaultOutputRoute {
    if bundle.as_os_str().is_empty() {
        return DefaultOutputRoute::Canonicalize {
            use_cur_dir_fallback: true,
        };
    }
    #[cfg(windows)]
    {
        let mut comps = bundle.components();
        if matches!(
            (comps.next(), comps.next()),
            (Some(std::path::Component::Prefix(prefix)), None)
                if matches!(prefix.kind(), std::path::Prefix::Disk(_))
        ) {
            return DefaultOutputRoute::Canonicalize {
                use_cur_dir_fallback: false,
            };
        }
    }
    match bundle.components().next_back() {
        Some(std::path::Component::CurDir | std::path::Component::ParentDir) => {
            DefaultOutputRoute::Canonicalize {
                use_cur_dir_fallback: false,
            }
        }
        Some(std::path::Component::RootDir) => DefaultOutputRoute::LiteralRoot,
        _ => DefaultOutputRoute::SafeParent,
    }
}

// Rust can see a bare verbatim UNC prefix without a root component, or
// report the server as the parent when the UNC marker has mixed case.
#[cfg(windows)]
fn is_extended_share_root(path: &Path) -> bool {
    let Some(tail) = path.as_os_str().as_encoded_bytes().strip_prefix(br"\\?\") else {
        return false;
    };
    let mut parts = tail.split(|&b| b == b'\\');
    let name = |s: &[u8]| !matches!(s, b"" | b"." | b"..") && !s.contains(&b'/');
    parts.next().is_some_and(|s| s.eq_ignore_ascii_case(b"UNC"))
        && parts.next().is_some_and(name)
        && parts.next().is_some_and(name)
        && parts.all(|s| s.is_empty())
}

fn root_bundle_error(bundle: &Path) -> ChunkerError {
    ChunkerError::InvalidArgument(format!(
        "Cannot determine default output directory beside root bundle path: {}. Specify --output.",
        bundle.display()
    ))
}

fn parent_from_resolved_bundle(bundle: &Path, resolved: &Path) -> Result<PathBuf, ChunkerError> {
    #[cfg(windows)]
    if is_extended_share_root(resolved) {
        return Err(root_bundle_error(bundle));
    }
    resolved
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| root_bundle_error(bundle))
}

fn resolve_default_output_parent_with<C>(
    bundle: &Path,
    mut canonicalize_bundle: C,
) -> Result<PathBuf, ChunkerError>
where
    C: FnMut(&Path) -> std::io::Result<PathBuf>,
{
    match classify_default_output_route(bundle) {
        #[cfg(windows)]
        DefaultOutputRoute::SafeParent if is_extended_share_root(bundle) => {
            Err(root_bundle_error(bundle))
        }
        DefaultOutputRoute::SafeParent => Ok(safe_parent(bundle).to_path_buf()),
        DefaultOutputRoute::LiteralRoot => parent_from_resolved_bundle(bundle, bundle),
        DefaultOutputRoute::Canonicalize {
            use_cur_dir_fallback,
        } => {
            let target = if use_cur_dir_fallback {
                Path::new(".")
            } else {
                bundle
            };
            let resolved = canonicalize_bundle(target)?;
            parent_from_resolved_bundle(bundle, &resolved)
        }
    }
}

struct MergeSyncHooks<S, D> {
    sync_tmp: S,
    sync_dir: D,
}

impl MergeSyncHooks<fn(&File) -> std::io::Result<()>, fn(&Path) -> std::io::Result<()>> {
    fn production() -> Self {
        Self {
            sync_tmp: File::sync_all,
            sync_dir: sync_output_parent_dir,
        }
    }
}

#[cfg(any(target_os = "linux", test))]
fn classify_linux_dir_sync_errno(raw_errno: Option<i32>, einval: i32, eopnotsupp: i32) -> bool {
    matches!(raw_errno, Some(code) if code == einval || code == eopnotsupp)
}

#[cfg(any(target_os = "linux", test))]
fn sync_dir_pipeline<O, M, S, U>(
    parent: &Path,
    open_parent: O,
    is_confirmed_dir: M,
    sync_handle: S,
    is_unsupported_sync_error: U,
) -> std::io::Result<()>
where
    O: FnOnce(&Path) -> std::io::Result<File>,
    M: FnOnce(&File) -> std::io::Result<bool>,
    S: FnOnce(&File) -> std::io::Result<()>,
    U: FnOnce(&std::io::Error) -> bool,
{
    let dir = open_parent(parent)?;
    if !is_confirmed_dir(&dir)? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            format!("Output parent is not a directory: {}", parent.display()),
        ));
    }
    match sync_handle(&dir) {
        Ok(()) => Ok(()),
        Err(err) if is_unsupported_sync_error(&err) => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(target_os = "linux")]
mod linux_errno {
    // Verified against Linux kernel UAPI `include/uapi/asm-generic/errno-base.h`,
    // `include/uapi/asm-generic/errno.h`, and `arch/{powerpc,mips,sparc}/include/uapi/asm/errno.h`.
    // Only MIPS and SPARC override EOPNOTSUPP/ENOSYS/EDQUOT among standard Rust Linux targets;
    // generic/x86/arm/aarch64/riscv32/riscv64/csky/hexagon/loongarch64/powerpc/s390x use asm-generic.
    // On Linux glibc and musl, `ENOTSUP` aliases `EOPNOTSUPP`.
    pub const LINUX_EINVAL: i32 = 22;

    pub const LINUX_EOPNOTSUPP: i32 = if cfg!(any(
        target_arch = "mips",
        target_arch = "mips32r6",
        target_arch = "mips64",
        target_arch = "mips64r6",
    )) {
        122
    } else if cfg!(any(target_arch = "sparc", target_arch = "sparc64")) {
        45
    } else {
        95
    };

    #[cfg(test)]
    pub const LINUX_ENOSYS: i32 = if cfg!(any(
        target_arch = "mips",
        target_arch = "mips32r6",
        target_arch = "mips64",
        target_arch = "mips64r6",
    )) {
        89
    } else if cfg!(any(target_arch = "sparc", target_arch = "sparc64")) {
        90
    } else {
        38
    };

    #[cfg(test)]
    pub const LINUX_EDQUOT: i32 = if cfg!(any(
        target_arch = "mips",
        target_arch = "mips32r6",
        target_arch = "mips64",
        target_arch = "mips64r6",
    )) {
        1133
    } else if cfg!(any(target_arch = "sparc", target_arch = "sparc64")) {
        69
    } else {
        122
    };
}

#[cfg(target_os = "linux")]
use linux_errno::*;

#[cfg(target_os = "linux")]
fn is_linux_dir_sync_unsupported(err: &std::io::Error) -> bool {
    classify_linux_dir_sync_errno(err.raw_os_error(), LINUX_EINVAL, LINUX_EOPNOTSUPP)
}

#[cfg(target_os = "linux")]
fn sync_linux_parent_dir_with<S>(parent: &Path, sync_handle: S) -> std::io::Result<()>
where
    S: FnOnce(&File) -> std::io::Result<()>,
{
    sync_dir_pipeline(
        parent,
        |p| File::open(p),
        |dir| Ok(dir.metadata()?.is_dir()),
        sync_handle,
        is_linux_dir_sync_unsupported,
    )
}

#[cfg(target_os = "linux")]
fn sync_output_parent_dir(parent: &Path) -> std::io::Result<()> {
    sync_linux_parent_dir_with(parent, File::sync_all)
}

#[cfg(not(target_os = "linux"))]
fn sync_output_parent_dir(_parent: &Path) -> std::io::Result<()> {
    Ok(())
}

#[derive(PartialEq, Eq)]
enum OutputKind {
    Empty,
    Incomplete,
    Folder,
    File,
}

// Components alone lose a trailing separator or `/.`. Inspect native bytes
// only for ASCII delimiters; the path sent to the filesystem is never rebuilt.
fn classify_output(path: &Path) -> OutputKind {
    let raw = path.as_os_str().as_encoded_bytes();
    if raw.is_empty() {
        return OutputKind::Empty;
    }
    #[cfg(windows)]
    let verbatim = raw.starts_with(br"\\?\");
    #[cfg(windows)]
    let separator = |b: &u8| *b == b'\\' || (!verbatim && *b == b'/');
    #[cfg(not(windows))]
    let separator = |b: &u8| *b == b'/';

    let real_name = |part: &[u8]| !matches!(part, b"" | b"." | b"..");
    #[cfg(windows)]
    {
        let drive =
            |s: &[u8]| s.first().is_some_and(u8::is_ascii_alphabetic) && s.get(1) == Some(&b':');
        let double = raw.len() >= 2 && raw[..2].iter().all(separator);
        // Windows can interpret mixed separators as a namespace prefix
        // even when Rust sees an ordinary share with a server named `?`.
        let special = double && raw.get(3).is_some_and(separator);
        if special && raw[2] == b'?' && !verbatim {
            return OutputKind::Incomplete;
        }
        let device = special && raw[2] == b'.';
        if verbatim || device {
            let rest = &raw[4..];
            if rest.is_empty() {
                return OutputKind::Incomplete;
            }
            if drive(rest) {
                if rest.len() == 2 {
                    return OutputKind::Folder;
                }
                // Rust versions disagree about malformed verbatim drives.
                if verbatim && rest[2] != b'\\' {
                    return OutputKind::Incomplete;
                }
            }
        } else if drive(raw) && !real_name(&raw[2..]) {
            return OutputKind::Folder;
        }

        // Check the marker boundary before trusting Rust's share components:
        // a later backslash cannot repair `UNC/`, and `UNCextra` is unrelated.
        let network = if verbatim
            && raw
                .get(4..7)
                .is_some_and(|name| name.eq_ignore_ascii_case(b"UNC"))
        {
            match raw.get(7) {
                Some(b'\\') => Some(&raw[8..]),
                None | Some(b'/') => return OutputKind::Incomplete,
                _ => None,
            }
        } else if double && !verbatim && !device {
            Some(&raw[2..])
        } else {
            None
        };
        if let Some(tail) = network {
            let mut parts = tail.split(separator);
            if !parts.next().is_some_and(real_name) || !parts.next().is_some_and(real_name) {
                return OutputKind::Incomplete;
            }
            if parts.next().is_none() {
                return OutputKind::Folder;
            }
        }
    }
    if !raw.rsplit(separator).next().is_some_and(real_name) {
        OutputKind::Folder
    } else if path.file_name().is_none() || path.parent().is_none() {
        OutputKind::Incomplete
    } else {
        OutputKind::File
    }
}

fn incomplete_output(path: &Path) -> ChunkerError {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "Incomplete Merge output path: {}. Specify a shared folder or an output file.",
            path.display()
        ),
    )
    .into()
}

fn select_output(
    output: &Path,
    filename: &str,
    is_dir: impl FnOnce(&Path) -> io::Result<bool>,
) -> Result<PathBuf, ChunkerError> {
    use io::ErrorKind;
    let folder_required = match classify_output(output) {
        OutputKind::Empty => return Err(ChunkerError::InvalidArgument(
            "Merge output path cannot be empty. Omit the output argument to use the default destination.".into(),
        )),
        OutputKind::Incomplete => return Err(incomplete_output(output)),
        OutputKind::Folder => true,
        OutputKind::File => false,
    };
    let destination = match is_dir(output) {
        Ok(true) => output.join(filename),
        // Like Path::is_dir, a failed optional probe must not preempt the
        // parent, forced member or final-entry checks on a possible filename.
        _ if !folder_required => output.to_owned(),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(io::Error::new(
                ErrorKind::NotFound,
                format!("Output directory does not exist: {}", output.display()),
            )
            .into());
        }
        Err(e) if e.kind() != ErrorKind::NotADirectory => return Err(e.into()),
        _ => {
            return Err(io::Error::new(
                ErrorKind::NotADirectory,
                format!("Output path is not a directory: {}", output.display()),
            )
            .into());
        }
    };
    if classify_output(&destination) != OutputKind::File {
        return Err(incomplete_output(&destination));
    }
    Ok(destination)
}

#[cfg(windows)]
fn volume_prefix(prefix: &[u8]) -> bool {
    prefix.len() == 44
        && prefix[..7].eq_ignore_ascii_case(b"Volume{")
        && prefix[43] == b'}'
        && prefix[7..43].iter().enumerate().all(|(i, byte)| match i {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

#[cfg(windows)]
fn restricted_windows_file(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    let raw = path.as_os_str().as_encoded_bytes();
    let tail = match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::DeviceNS(_) => return true,
            Prefix::Disk(_)
            | Prefix::VerbatimDisk(_)
            | Prefix::UNC(..)
            | Prefix::VerbatimUNC(..) => &raw[prefix.as_os_str().len()..],
            // Mixed-case UNC is a generic verbatim prefix to Rust. The
            // classifier already required a server, share and filename.
            Prefix::Verbatim(name) => {
                let name = name.as_encoded_bytes();
                if !name.eq_ignore_ascii_case(b"UNC") && !volume_prefix(name) {
                    return true;
                }
                raw
            }
        },
        _ => raw,
    };
    if tail.contains(&b':') {
        return true;
    }
    if raw.starts_with(br"\\?\") {
        return false;
    }
    let name = path.file_name().unwrap_or_default();
    if matches!(name.as_encoded_bytes().last(), Some(b'.' | b' ')) {
        return true;
    }
    // Only the reserved stems from validate_plain_filename apply here,
    // not its wider cross-platform policy for manifest names.
    let stem = name
        .as_encoded_bytes()
        .split(|b| *b == b'.')
        .next()
        .unwrap_or_default();
    let Ok(stem) = std::str::from_utf8(stem) else {
        return false;
    };
    matches!(
        stem.trim().to_ascii_uppercase().as_bytes(),
        b"CON"
            | b"PRN"
            | b"AUX"
            | b"NUL"
            | [b'C', b'O', b'M', b'1'..=b'9']
            | [b'L', b'P', b'T', b'1'..=b'9']
    )
}

fn confirmed_path(path: Option<&Path>) -> Result<&Path, ChunkerError> {
    let path = path.filter(|p| !p.as_os_str().is_empty()).ok_or_else(|| {
        ChunkerError::InvalidArgument("Confirmed Merge requires a non-empty file path.".into())
    })?;
    if classify_output(path) != OutputKind::File || !path.is_absolute() {
        return Err(ChunkerError::InvalidArgument(format!(
            "Confirmed Merge requires an absolute file path with a filename: {}",
            path.display()
        )));
    }
    #[cfg(windows)]
    if restricted_windows_file(path) {
        return Err(ChunkerError::InvalidArgument(format!(
            "Cannot confirm overwrite for a Windows device, stream, or trailing dot/space path: {}",
            path.display()
        )));
    }
    Ok(path)
}

fn consent_path_with(
    path: &Path,
    absolute: impl FnOnce(&Path) -> io::Result<PathBuf>,
) -> Option<String> {
    let original = path.to_str()?;
    // Windows absolute() can erase a trailing dot or turn NUL into a device.
    if classify_output(path) != OutputKind::File {
        return None;
    }
    #[cfg(windows)]
    if restricted_windows_file(path) {
        return None;
    }
    if path.is_absolute() {
        return Some(original.to_owned());
    }
    let full = absolute(path).ok()?;
    confirmed_path(Some(&full))
        .ok()?
        .to_str()
        .map(str::to_owned)
}

/// Prepare the path the desktop can offer for an overwrite retry.
pub fn merge_confirmation_path(path: &Path) -> Option<String> {
    consent_path_with(path, |path| std::path::absolute(path))
}

#[derive(Clone, Copy)]
enum Destination<'a> {
    Select {
        output: Option<&'a Path>,
        force: bool,
    },
    ConfirmedFile(Option<&'a Path>),
}

/// Restore at the exact filename accepted in an overwrite prompt.
pub fn merge_confirmed_file<F>(
    bundle: &Path,
    output: Option<&Path>,
    cancel_token: Option<&Arc<AtomicBool>>,
    on_progress: F,
) -> Result<PathBuf, ChunkerError>
where
    F: FnMut(ProgressEvent),
{
    merge(
        bundle,
        Destination::ConfirmedFile(output),
        cancel_token,
        on_progress,
    )
}

/// Merges chunk files from a bundle directory back into the original file.
///
/// If `output` is `None`, the original filename is placed beside the bundle directory.
/// If `output` is an existing directory, the original filename is placed inside it.
/// Otherwise, `output` is used directly as the destination file path.
pub fn merge_bundle<F>(
    bundle: &Path,
    output: Option<&Path>,
    force: bool,
    cancel_token: Option<&Arc<AtomicBool>>,
    on_progress: F,
) -> Result<PathBuf, ChunkerError>
where
    F: FnMut(ProgressEvent),
{
    merge(
        bundle,
        Destination::Select { output, force },
        cancel_token,
        on_progress,
    )
}

fn merge(
    bundle: &Path,
    request: Destination<'_>,
    cancel_token: Option<&Arc<AtomicBool>>,
    on_progress: impl FnMut(ProgressEvent),
) -> Result<PathBuf, ChunkerError> {
    merge_bundle_inner(
        bundle,
        request,
        cancel_token,
        |manifest, dest| ensure_not_bundle_member(bundle, manifest, dest),
        |p| std::fs::canonicalize(p),
        MergeSyncHooks::production(),
        rename_output,
        on_progress,
    )
}

#[cfg(windows)]
#[doc(hidden)]
pub fn merge_with_member_lookup_unstable<L, F>(
    bundle: &Path,
    output: Option<&Path>,
    force: bool,
    cancel_token: Option<&Arc<AtomicBool>>,
    mut lookup: L,
    on_progress: F,
) -> Result<PathBuf, ChunkerError>
where
    L: FnMut(&Path) -> std::io::Result<std::ffi::OsString>,
    F: FnMut(ProgressEvent),
{
    merge_bundle_inner(
        bundle,
        Destination::Select { output, force },
        cancel_token,
        |manifest, dest| ensure_not_bundle_member_with_lookup(bundle, manifest, dest, &mut lookup),
        |p| std::fs::canonicalize(p),
        MergeSyncHooks::production(),
        rename_output,
        on_progress,
    )
}

#[cfg(test)]
fn merge_bundle_with_canonicalize_for_test<C, F>(
    bundle: &Path,
    output: Option<&Path>,
    force: bool,
    cancel_token: Option<&Arc<AtomicBool>>,
    canonicalize_bundle: C,
    on_progress: F,
) -> Result<PathBuf, ChunkerError>
where
    C: FnMut(&Path) -> std::io::Result<PathBuf>,
    F: FnMut(ProgressEvent),
{
    merge_bundle_inner(
        bundle,
        Destination::Select { output, force },
        cancel_token,
        |manifest, dest| ensure_not_bundle_member(bundle, manifest, dest),
        canonicalize_bundle,
        MergeSyncHooks::production(),
        rename_output,
        on_progress,
    )
}

fn rename_output(tmp: &Path, destination: &Path) -> io::Result<()> {
    std::fs::rename(tmp, destination)
}

#[allow(clippy::too_many_arguments)]
fn merge_bundle_inner<G, C, S, D, F>(
    bundle: &Path,
    request: Destination<'_>,
    cancel_token: Option<&Arc<AtomicBool>>,
    check_member: G,
    canonicalize_bundle: C,
    hooks: MergeSyncHooks<S, D>,
    rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
    on_progress: F,
) -> Result<PathBuf, ChunkerError>
where
    G: FnOnce(&Manifest, &Path) -> Result<(), ChunkerError>,
    C: FnMut(&Path) -> std::io::Result<PathBuf>,
    S: FnOnce(&File) -> std::io::Result<()>,
    D: FnOnce(&Path) -> std::io::Result<()>,
    F: FnMut(ProgressEvent),
{
    // 1. Cancellation check before filesystem I/O
    if is_cancelled(cancel_token) {
        return Err(ChunkerError::Cancelled);
    }

    // Inspect bundle path with metadata
    match std::fs::metadata(bundle) {
        Ok(meta) => {
            if !meta.is_dir() {
                return Err(ChunkerError::InvalidArgument(format!(
                    "Bundle path must be a directory: {}",
                    bundle.display()
                )));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Let NotFound fall through to load_manifest
        }
        Err(e) => return Err(ChunkerError::Io(e)),
    }

    // Load and validate manifest
    let manifest = load_manifest(bundle)?;

    // 2. Resolve destination path
    let filename = &manifest.original_file.name;
    let (destination, force) = match request {
        Destination::ConfirmedFile(path) => (confirmed_path(path)?.to_owned(), true),
        Destination::Select { output, force } => {
            let path = match output {
                None => {
                    resolve_default_output_parent_with(bundle, canonicalize_bundle)?.join(filename)
                }
                Some(out) => {
                    select_output(out, filename, |p| std::fs::metadata(p).map(|m| m.is_dir()))?
                }
            };
            (path, force)
        }
    };

    // 3. Check output parent directory before space check or opening temporary file
    let parent = safe_parent(&destination);
    match std::fs::metadata(parent) {
        Ok(meta) => {
            if !meta.is_dir() {
                return Err(ChunkerError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!(
                        "Output parent directory does not exist: {}",
                        parent.display()
                    ),
                )));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ChunkerError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "Output parent directory does not exist: {}",
                    parent.display()
                ),
            )));
        }
        Err(e) => return Err(ChunkerError::Io(e)),
    }

    // Refuse overwriting the current bundle's manifest or listed chunks under --force
    if force {
        check_member(&manifest, &destination)?;
    }

    inspect_destination(&destination, force)?;

    // 4. Free space check on parent directory
    check_free_space(parent, manifest.original_file.size_bytes, 0, 0)?;

    // Open temporary file guarded by TmpFileGuard
    let tmp_path = make_tmp_path(&destination);
    let mut guard = TmpFileGuard::empty();

    {
        let mut tmp_file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(file) => {
                guard.reset(tmp_path.clone());
                file
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(ChunkerError::Io(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!(
                        "Temporary file already exists: {}. If it is a leftover from an earlier run, remove it and retry.",
                        tmp_path.display()
                    ),
                )));
            }
            Err(e) => return Err(ChunkerError::Io(e)),
        };

        let mut open_chunk = |idx: usize| -> std::io::Result<(File, u64)> {
            let chunk_filename = format!("part-{:04}.chk", idx);
            let chunk_path = bundle.join(chunk_filename);
            let file = File::open(&chunk_path)?;
            let meta = file.metadata()?;
            Ok((file, meta.len()))
        };

        merge_with_opener_unstable(
            &manifest,
            &mut open_chunk,
            &mut tmp_file,
            cancel_token,
            on_progress,
        )?;

        (hooks.sync_tmp)(&tmp_file)?;
    }

    // A folder or redirect can appear while writing, even with overwrite consent.
    inspect_destination(&destination, force)?;

    // Cancellation check immediately before rename
    if is_cancelled(cancel_token) {
        return Err(ChunkerError::Cancelled);
    }

    // Atomically rename temporary file to destination
    rename(&tmp_path, &destination)?;

    // Disarm guard after successful rename
    guard.disarm();

    // Sync the destination parent directory after rename without post-rename cancellation or rollback.
    if let Err(source) = (hooks.sync_dir)(parent) {
        return Err(ChunkerError::MergeDurabilityUnconfirmed {
            destination,
            source,
        });
    }
    Ok(destination)
}

/// Non-stable integration-test seam for merge streaming and verification.
///
/// Streams chunks through an opener into the supplied writer, verifying chunk sizes,
/// surplus bytes, per-chunk BLAKE3 hashes, and the overall master BLAKE3 hash.
#[doc(hidden)]
pub fn merge_with_opener_unstable<R, O, W, F>(
    manifest: &Manifest,
    mut open_chunk: O,
    writer: &mut W,
    cancel_token: Option<&Arc<AtomicBool>>,
    mut on_progress: F,
) -> Result<(), ChunkerError>
where
    R: std::io::Read,
    O: FnMut(usize) -> std::io::Result<(R, u64)>,
    W: std::io::Write,
    F: FnMut(ProgressEvent),
{
    // Check cancellation at seam entry
    if is_cancelled(cancel_token) {
        return Err(ChunkerError::Cancelled);
    }

    let mut buffer = vec![0u8; BUFFER_SIZE];
    let mut master_hasher = blake3::Hasher::new();
    let mut total_bytes_processed = 0u64;

    for (chunk_idx, chunk) in manifest.chunks.iter().enumerate() {
        let chunk_filename = format!("part-{:04}.chk", chunk_idx);
        let (mut reader, meta_len) = open_chunk(chunk_idx)?;

        // Upfront metadata size comparison
        if meta_len != chunk.size_bytes {
            return Err(ChunkerError::SizeMismatch {
                file: chunk_filename,
                expected: chunk.size_bytes,
                actual: meta_len,
            });
        }

        let mut chunk_hasher = blake3::Hasher::new();
        let mut chunk_bytes_read = 0u64;

        while chunk_bytes_read < chunk.size_bytes {
            if is_cancelled(cancel_token) {
                return Err(ChunkerError::Cancelled);
            }

            let to_read = (chunk.size_bytes - chunk_bytes_read).min(buffer.len() as u64) as usize;
            let n = read_retrying_unstable(&mut reader, &mut buffer[..to_read])?;
            if n == 0 {
                break;
            }

            chunk_hasher.update(&buffer[..n]);
            master_hasher.update(&buffer[..n]);
            writer.write_all(&buffer[..n])?;

            chunk_bytes_read += n as u64;
            total_bytes_processed += n as u64;

            on_progress(ProgressEvent {
                operation: OperationKind::Merge,
                current_chunk: chunk_idx,
                total_chunks: manifest.total_chunks,
                bytes_processed: total_bytes_processed,
                total_bytes: manifest.original_file.size_bytes,
            });
        }

        // Early EOF check
        if chunk_bytes_read < chunk.size_bytes {
            return Err(ChunkerError::SizeMismatch {
                file: chunk_filename,
                expected: chunk.size_bytes,
                actual: chunk_bytes_read,
            });
        }

        // Surplus probe using the full buffer and retry helper
        let probe_n = read_retrying_unstable(&mut reader, &mut buffer)?;
        if probe_n > 0 {
            let actual = chunk
                .size_bytes
                .checked_add(probe_n as u64)
                .ok_or_else(|| ChunkerError::InvalidArgument("Chunk size overflow".into()))?;
            return Err(ChunkerError::SizeMismatch {
                file: chunk_filename,
                expected: chunk.size_bytes,
                actual,
            });
        }

        // Verify chunk BLAKE3 hash
        let actual_chunk_hash = chunk_hasher.finalize().to_hex().to_string();
        if actual_chunk_hash != chunk.blake3 {
            return Err(ChunkerError::HashMismatch {
                file: chunk_filename,
                expected: chunk.blake3.clone(),
                actual: actual_chunk_hash,
            });
        }
    }

    // Verify overall master BLAKE3 hash
    let actual_master_hash = master_hasher.finalize().to_hex().to_string();
    if actual_master_hash != manifest.original_file.blake3 {
        return Err(ChunkerError::HashMismatch {
            file: manifest.original_file.name.clone(),
            expected: manifest.original_file.blake3.clone(),
            actual: actual_master_hash,
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{OriginalFileInfo, validate_manifest};
    use crate::split::split_file;
    use std::io::ErrorKind;

    #[cfg(windows)]
    mod prefixes {
        use super::*;
        use Expected::*;

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Expected {
            Incomplete,
            Folder,
            Restricted,
            Eligible,
        }

        fn check_selection(raw: &str, expected: Expected) {
            let mut calls = 0;
            let result = select_output(Path::new(raw), "data.bin", |path| {
                calls += 1;
                assert_eq!(path.as_os_str(), raw);
                Ok(false)
            });
            assert_eq!(
                calls,
                usize::from(expected != Incomplete),
                "{raw}: {result:?}"
            );
            let (kind, message) = match expected {
                Incomplete => (
                    ErrorKind::InvalidInput,
                    format!(
                        "Incomplete Merge output path: {raw}. Specify a shared folder or an output file."
                    ),
                ),
                Folder => (
                    ErrorKind::NotADirectory,
                    format!("Output path is not a directory: {raw}"),
                ),
                Restricted | Eligible => {
                    assert_eq!(result.unwrap().as_os_str(), raw);
                    return;
                }
            };
            let error = result.unwrap_err();
            assert!(
                matches!(&error, ChunkerError::Io(e) if e.kind() == kind),
                "{raw}: {error:?}"
            );
            assert_eq!(error.to_string(), format!("I/O error: {message}"));
        }

        fn check_confirmation(raw: &str, expected: Expected) {
            let path = Path::new(raw);
            let prepared = merge_confirmation_path(path);
            let direct = confirmed_path(Some(path));
            let message = match expected {
                Eligible => {
                    assert_eq!(prepared.as_deref(), Some(raw));
                    assert_eq!(direct.unwrap().as_os_str(), raw);
                    return;
                }
                Incomplete | Folder => {
                    format!("Confirmed Merge requires an absolute file path with a filename: {raw}")
                }
                Restricted => format!(
                    "Cannot confirm overwrite for a Windows device, stream, or trailing dot/space path: {raw}"
                ),
            };
            assert_eq!(prepared, None, "{raw}: direct={direct:?}");
            let error = direct.unwrap_err();
            assert!(
                matches!(&error, ChunkerError::InvalidArgument(text) if text == &message),
                "{raw}: {error:?}"
            );
            assert_eq!(error.to_string(), format!("Invalid argument: {message}"));
        }

        #[test]
        fn mixed_namespace() {
            check_confirmation(r"\\?\GLOBALROOT\Device\file", Restricted);
            check_confirmation(r"//?/GLOBALROOT/Device/file", Incomplete);
        }

        #[test]
        fn mixed_incomplete_share() {
            check_selection(r"\\?\UNC\server", Incomplete);
            check_selection(r"//?/UNC/server", Incomplete);
        }

        #[test]
        fn malformed_unc_consent() {
            check_confirmation(r"\\?\UNC\\share\file", Incomplete);
            check_confirmation(r"\\?\UNC/\share\file", Incomplete);
        }

        #[test]
        fn malformed_unc_lookup() {
            check_selection(r"\\?\UNC\server\\file", Incomplete);
            check_selection(r"\\?\UNC/server\\file", Incomplete);
        }

        fn check(raw: &str, expected: Expected) {
            check_selection(raw, expected);
            check_confirmation(raw, expected);
        }

        // The table supplies separate answers for the canonical verbatim
        // prefix and all eight device spellings. No other '?' form is valid.
        fn check_prefixes(tail: &str, verbatim: Expected, device: Expected) {
            for start in [r"\\", r"\/", r"/\", "//"] {
                for end in [r"\", "/"] {
                    let question = format!("{start}?{end}");
                    let expected = if question == r"\\?\" {
                        verbatim
                    } else {
                        Incomplete
                    };
                    check(&format!("{question}{tail}"), expected);
                    check(&format!("{start}.{end}{tail}"), device);
                }
            }
        }

        #[test]
        fn special_prefixes() {
            for (tail, verbatim, device) in [
                ("", Incomplete, Incomplete),
                ("C:", Folder, Folder),
                (r"C:\", Folder, Folder),
                (r"C:\dir\file", Eligible, Restricted),
                (r"C:\name/", Eligible, Folder),
                (r"C:/dir\file", Incomplete, Restricted),
                (r"pipe\name", Restricted, Restricted),
                (r"GLOBALROOT\Device\file", Restricted, Restricted),
                ("GLOBALROOT/Device/file", Incomplete, Restricted),
                (r"Other\file", Restricted, Restricted),
                (r"UNCextra\file", Restricted, Restricted),
                (
                    r"Volume{01234567-89ab-cdef-0123-456789abcdef}",
                    Incomplete,
                    Incomplete,
                ),
                (
                    r"Volume{01234567-89ab-cdef-0123-456789abcdef}\",
                    Folder,
                    Folder,
                ),
                (
                    r"Volume{01234567-89ab-cdef-0123-456789abcdef}\file",
                    Eligible,
                    Restricted,
                ),
                (r"Volume{bad}\file", Restricted, Restricted),
            ] {
                check_prefixes(tail, verbatim, device);
            }
        }

        #[test]
        fn network_markers() {
            for marker in ["UNC", "UNc", "UnC", "Unc", "uNC", "uNc", "unC", "unc"] {
                check_prefixes(marker, Incomplete, Incomplete);
                for (tail, share, device) in [
                    ("", Incomplete, Folder),
                    ("server", Incomplete, Restricted),
                    (r"server\", Incomplete, Folder),
                    (r"\share\file", Incomplete, Restricted),
                    (r".\share\file", Incomplete, Restricted),
                    (r"..\share\file", Incomplete, Restricted),
                    (r"server\\file", Incomplete, Restricted),
                    (r"server\.\file", Incomplete, Restricted),
                    (r"server\..\file", Incomplete, Restricted),
                    (r"server\share", Folder, Restricted),
                    (r"server\share\", Folder, Folder),
                    (r"server\share\.", Folder, Folder),
                    (r"server\share\..", Folder, Folder),
                    (r"server\share\file", Eligible, Restricted),
                    (r"server\share\file\", Folder, Folder),
                    (r"server\share\file/", Eligible, Folder),
                    (r"server\share/file", Folder, Restricted),
                    ("server/share/file", Incomplete, Restricted),
                ] {
                    check_prefixes(&format!(r"{marker}\{tail}"), share, device);
                    check_prefixes(&format!("{marker}/{tail}"), Incomplete, device);
                }
            }
        }

        #[test]
        fn ordinary_paths_and_converted_retries() {
            for raw in [
                r"C:/dir/file",
                r"C:\dir\file",
                "//server/share/file",
                r"\\server\share\file",
            ] {
                check(raw, Eligible);
            }
            for raw in [r"\\server\share", "//server/share/"] {
                check(raw, Folder);
            }
            for raw in [r"\\server", "//server/./file", r"\\..\share\file"] {
                check(raw, Incomplete);
            }
            for raw in [r"C:\file:stream", r"C:\NUL.txt", r"C:\file.", r"C:\file "] {
                check(raw, Restricted);
            }
            let relative = Path::new("file");
            for (full, expected) in [
                ("//?/GLOBALROOT/Device/file", None),
                (r"\\?\uNc/server\share\file", None),
                (
                    r"\\?\uNc\server\share\file",
                    Some(r"\\?\uNc\server\share\file"),
                ),
            ] {
                let mut calls = 0;
                let prepared = consent_path_with(relative, |input| {
                    calls += 1;
                    assert_eq!(input.as_os_str(), "file");
                    Ok(PathBuf::from(full))
                });
                assert_eq!(calls, 1);
                assert_eq!(prepared.as_deref(), expected, "{full}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn windows_prefix_text_is_literal_on_unix() {
        for raw in [
            "//?/GLOBALROOT/Device/file",
            "//?/UNC/server",
            r"/out/\\?\UNC\server",
            r"/out/\\.\pipe",
        ] {
            let path = Path::new(raw);
            let mut calls = 0;
            let selected = select_output(path, "data.bin", |input| {
                calls += 1;
                assert_eq!(input.as_os_str(), raw);
                Ok(false)
            });
            assert_eq!(calls, 1);
            assert_eq!(selected.unwrap().as_os_str(), raw);
            assert_eq!(merge_confirmation_path(path).as_deref(), Some(raw));
            assert_eq!(confirmed_path(Some(path)).unwrap().as_os_str(), raw);
        }
    }

    mod selection {
        use super::*;

        fn io_error(err: ChunkerError, kind: ErrorKind, message: &str) {
            assert!(
                matches!(&err, ChunkerError::Io(e) if e.kind() == kind),
                "{err:?}"
            );
            assert_eq!(err.to_string(), format!("I/O error: {message}"));
        }

        fn probe(raw: &str, response: io::Result<bool>) -> Result<PathBuf, ChunkerError> {
            let mut calls = 0;
            let result = select_output(Path::new(raw), "data.bin", |path| {
                calls += 1;
                assert_eq!(path.as_os_str(), raw);
                response
            });
            assert_eq!(calls, 1, "{raw}: {result:?}");
            result
        }

        fn required(raw: &str) {
            io_error(
                probe(raw, Err(ErrorKind::NotFound.into())).unwrap_err(),
                ErrorKind::NotFound,
                &format!("Output directory does not exist: {raw}"),
            );
            for response in [Ok(false), Err(ErrorKind::NotADirectory.into())] {
                io_error(
                    probe(raw, response).unwrap_err(),
                    ErrorKind::NotADirectory,
                    &format!("Output path is not a directory: {raw}"),
                );
            }
            for kind in [ErrorKind::PermissionDenied, ErrorKind::Other] {
                let native = io::Error::new(kind, "selection failed");
                io_error(
                    probe(raw, Err(native)).unwrap_err(),
                    kind,
                    "selection failed",
                );
            }
            assert_eq!(
                probe(raw, Ok(true)).unwrap().as_os_str(),
                Path::new(raw).join("data.bin").as_os_str()
            );
        }

        fn possible(raw: &str) {
            for response in [
                Ok(false),
                Err(ErrorKind::NotFound.into()),
                Err(ErrorKind::PermissionDenied.into()),
            ] {
                assert_eq!(probe(raw, response).unwrap().as_os_str(), raw);
            }
            assert_eq!(
                probe(raw, Ok(true)).unwrap().as_os_str(),
                Path::new(raw).join("data.bin").as_os_str()
            );
        }

        #[test]
        fn empty_never_probed() {
            let err =
                select_output(Path::new(""), "data.bin", |_| panic!("empty lookup")).unwrap_err();
            assert!(matches!(err, ChunkerError::InvalidArgument(_)));
            assert_eq!(
                err.to_string(),
                "Invalid argument: Merge output path cannot be empty. Omit the output argument to use the default destination."
            );
        }

        #[test]
        fn joined_output_still_needs_a_filename() {
            // Exercise the last structural guard independently of manifest validation.
            let output = Path::new("out/");
            let err = select_output(output, ".", |_| Ok(true)).unwrap_err();
            io_error(
                err,
                ErrorKind::InvalidInput,
                "Incomplete Merge output path: out/.. Specify a shared folder or an output file.",
            );
        }

        #[test]
        fn native_spellings() {
            for raw in ["/", ".", "..", "out/.", "out/..", "out/", "link/../"] {
                required(raw);
            }
            for raw in [
                "file",
                "file..",
                "...",
                "file.",
                " ",
                "name ",
                "missing/new",
                "link/../file",
            ] {
                possible(raw);
            }
            #[cfg(unix)]
            for raw in ["file\\", "C:", "C:.", r"\\server", "//server", r"\\?\C:\"] {
                possible(raw);
            }
        }

        #[cfg(windows)]
        #[test]
        fn incomplete_never_probed() {
            for raw in [
                r"\\",
                r"//",
                r"\\.",
                r"\\.\",
                r"//./",
                r"\\?\",
                r"\\server",
                r"//server",
                r"\\server\",
                r"//server/",
                r"\\server\.",
                r"//server/..",
                r"\\..\share\file",
                r"\\\share",
                r"\\server\\file",
                r"\\?\UNC",
                r"\\?\unc\",
                r"\\?\UnC\server",
                r"\\?\UNC\server\",
                r"\\?\UNC\\share",
                r"\\?\UNC\.\share\file",
                r"\\?\unc\server\.",
                r"\\?\UnC\server\..\file",
                r"\\?\C:/",
                r"\\?\C:/foo",
                r"\\?\C:/foo\bar",
                r"\\?\C:foo\bar",
                r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}",
                r"\\.\NUL",
                r"\\.\pipe",
                r"\\.\C:.",
                r"\\?\GLOBALROOT",
            ] {
                let err = select_output(Path::new(raw), "data.bin", |_| {
                    panic!("unexpected lookup: {raw}")
                })
                .unwrap_err();
                io_error(
                    err,
                    ErrorKind::InvalidInput,
                    &format!(
                        "Incomplete Merge output path: {raw}. Specify a shared folder or an output file."
                    ),
                );
            }
        }

        #[cfg(windows)]
        #[test]
        fn windows_folder_roots() {
            for raw in [
                r"\",
                "Z:",
                "C:.",
                "C:..",
                r"C:\",
                "C:/",
                r"\\?\C:",
                r"\\?\C:\",
                r"\\.\C:",
                r"//./C:",
                r"\\server\share",
                r"//server/share/",
                r"\\?\UNC\server\share",
                r"\\?\unc\server\share",
                r"\\?\UnC\server\share\",
                r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\",
                r"\\?\C:\name\.",
                r"\\.\C:\out/",
                r"C:\file\..",
            ] {
                required(raw);
            }
        }

        #[cfg(windows)]
        #[test]
        fn windows_ordinary_files_keep_native_policy() {
            for raw in [
                r"\file",
                "/file",
                "C:file.",
                "C:/foo",
                r"\\?\C:\name/",
                r"\\server\share\file",
                r"\\?\UnC\server\share\file",
                r"\\?\GLOBALROOT\Device\file",
                r"\\?\Other\file",
                r"\\?\Volume{bad}\file",
                r"\\.\pipe\name",
                r"C:\file:ads",
                "NUL.txt",
            ] {
                possible(raw);
            }
        }
    }

    mod consent {
        use super::*;
        use std::io;

        #[test]
        fn inspection_errors_do_not_offer_overwrite() {
            let path = Path::new("out");
            for force in [false, true] {
                for kind in [
                    ErrorKind::PermissionDenied,
                    ErrorKind::NotADirectory,
                    ErrorKind::Other,
                ] {
                    let lookup =
                        inspect_entry(path, force, Err(io::Error::new(kind, "lookup")), || {
                            panic!("no entry")
                        });
                    let target = inspect_entry(path, force, Ok(Entry::Link), || {
                        Err(io::Error::new(kind, "target"))
                    });
                    for (res, source) in [(lookup, "lookup"), (target, "target")] {
                        let error = res.unwrap_err();
                        assert!(
                            matches!(&error,ChunkerError::Io(e) if e.kind()==kind),
                            "{error:?}"
                        );
                        assert_eq!(error.to_string(), format!("I/O error: {source}"));
                    }
                }
            }
        }

        #[cfg(windows)]
        #[test]
        fn reparse_is_not_a_broken_link() {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("cloud");
            std::fs::write(&path, b"KEEP").unwrap();
            let file = std::fs::metadata(&path).unwrap().file_type();
            let dir = std::fs::metadata(temp.path()).unwrap().file_type();
            let junction = temp.path().join("redirect");
            let folder = temp.path().join("folder");
            std::fs::create_dir(&folder).unwrap();
            let result = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&junction)
                .arg(folder)
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
            let other = std::fs::symlink_metadata(junction).unwrap().file_type();
            assert!(other.is_symlink());
            for force in [false, true] {
                let check = |target| inspect_entry(&path, force, Ok(Entry::Reparse), || target);
                for kind in [
                    ErrorKind::NotFound,
                    ErrorKind::PermissionDenied,
                    ErrorKind::NotADirectory,
                ] {
                    let error = check(Err(io::Error::new(kind, "cloud"))).unwrap_err();
                    assert!(
                        matches!(&error,ChunkerError::Io(e) if e.kind()==kind),
                        "{error:?}"
                    );
                    assert_eq!(error.to_string(), "I/O error: cloud");
                }
                let error = check(Ok(other)).unwrap_err();
                assert!(matches!(&error,ChunkerError::Io(e) if e.kind()==ErrorKind::InvalidInput));
                assert_eq!(
                    error.to_string(),
                    format!(
                        "I/O error: Cannot determine Merge destination type: {}",
                        path.display()
                    )
                );
                for res in [
                    check(Ok(dir)),
                    inspect_entry(&path, force, Ok(Entry::Directory), || panic!("directory")),
                ] {
                    let error = res.unwrap_err();
                    assert!(
                        matches!(&error,ChunkerError::Io(e) if e.kind()==ErrorKind::IsADirectory)
                    );
                    assert_eq!(
                        error.to_string(),
                        format!(
                            "I/O error: Merge destination is a directory: {}. Choose another output file or folder.",
                            path.display()
                        )
                    );
                }
                let result = check(Ok(file));
                if force {
                    result.unwrap();
                } else {
                    let error = result.unwrap_err();
                    assert!(
                        matches!(&error,ChunkerError::DestinationAlreadyExists(p) if p.as_os_str()==path.as_os_str())
                    );
                    assert_eq!(
                        error.to_string(),
                        format!(
                            "Destination already exists: {}. Use --force to overwrite.",
                            path.display()
                        )
                    );
                }
            }
        }

        #[test]
        fn late_inspection_between_sync_and_cancel() {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            let src = root.join("data.bin");
            std::fs::write(&src, b"NEW").unwrap();
            let bundle = split_file(&src, root, BUFFER_SIZE as u64, None, |_| {})
                .unwrap()
                .bundle_path;
            for (i, force) in [None, Some(false), Some(true)].into_iter().enumerate() {
                let dest = root.join(format!("out{i}"));
                let request = match force {
                    Some(force) => Destination::Select {
                        output: Some(&dest),
                        force,
                    },
                    None => Destination::ConfirmedFile(Some(&dest)),
                };
                let token = Arc::new(AtomicBool::new(false));
                let mut synced = 0;
                let mut events = 0;
                let result = merge_bundle_inner(
                    &bundle,
                    request,
                    Some(&token),
                    |m, d| ensure_not_bundle_member(&bundle, m, d),
                    |_| panic!("explicit path"),
                    MergeSyncHooks {
                        sync_tmp: |file: &File| {
                            file.sync_all()?;
                            synced += 1;
                            std::fs::create_dir(&dest)?;
                            std::fs::write(dest.join("child"), b"KEEP")?;
                            token.store(true, std::sync::atomic::Ordering::Release);
                            Ok(())
                        },
                        sync_dir: |_: &Path| panic!("unexpected parent sync"),
                    },
                    |_, _| panic!("unexpected rename"),
                    |_| events += 1,
                );
                assert_eq!((synced, events), (1, 1));
                let error = result.unwrap_err();
                assert!(
                    matches!(&error,ChunkerError::Io(e) if e.kind()==ErrorKind::IsADirectory),
                    "{error:?}"
                );
                assert_eq!(
                    error.to_string(),
                    format!(
                        "I/O error: Merge destination is a directory: {}. Choose another output file or folder.",
                        dest.display()
                    )
                );
                assert_eq!(read_bounded(&dest.join("child"), 8).unwrap(), b"KEEP");
                assert!(!make_tmp_path(&dest).exists());
            }
        }

        fn invalid(path: Option<&Path>, expected: &str) {
            let error = confirmed_path(path).unwrap_err();
            assert!(
                matches!(&error,ChunkerError::InvalidArgument(text) if text==expected),
                "{error:?}"
            );
            assert_eq!(error.to_string(), format!("Invalid argument: {expected}"));
        }

        fn structural(raw: &str) {
            invalid(
                Some(Path::new(raw)),
                &format!("Confirmed Merge requires an absolute file path with a filename: {raw}"),
            );
        }

        #[test]
        fn filename_required() {
            for input in [None, Some(Path::new(""))] {
                invalid(input, "Confirmed Merge requires a non-empty file path.");
            }
            structural("relative");
            for raw in [
                ".", "..", "/", "file/", "file/.", "file/..", "/file/", "/file/.", "/file/..",
            ] {
                structural(raw);
                assert_eq!(merge_confirmation_path(Path::new(raw)), None, "{raw}");
            }
        }

        #[test]
        fn conversion_is_lossless_and_checked_twice() {
            let root = std::env::current_dir().unwrap();
            let raw = root.join("dir").join("..").join("name");
            assert_eq!(
                consent_path_with(&raw, |_| panic!("already absolute")).as_deref(),
                raw.to_str()
            );
            let relative = Path::new("out.bin");
            assert_eq!(
                consent_path_with(relative, |p| {
                    assert_eq!(p.as_os_str(), relative.as_os_str());
                    Err(io::ErrorKind::PermissionDenied.into())
                }),
                None
            );
            for bad in [PathBuf::from("relative"), root.join("folder").join(".")] {
                assert_eq!(consent_path_with(relative, |_| Ok(bad)), None);
            }
            #[cfg(windows)]
            let nontext = {
                use std::os::windows::ffi::OsStringExt;
                std::ffi::OsString::from_wide(&[0xd800])
            };
            #[cfg(unix)]
            let nontext = {
                use std::os::unix::ffi::OsStringExt;
                std::ffi::OsString::from_vec(vec![0xff])
            };
            assert_eq!(
                consent_path_with(Path::new(&nontext), |_| panic!("lossy original")),
                None
            );
            assert_eq!(
                consent_path_with(relative, |_| Ok(root.join(nontext))),
                None
            );
        }

        #[cfg(windows)]
        #[test]
        fn network_and_folder_spellings() {
            for raw in [
                r"C:",
                r"C:.",
                r"C:..",
                r"\\?\C:",
                r"\\.\C:",
                r"C:\",
                r"C:\file\.",
                r"C:/file/..",
                r"C:/file/",
                r"C:\file\",
                r"\\?\C:\file\",
                r"\\?\C:\file\.",
                r"\\.",
                r"\\.\",
                r"\\?\",
                r"\\server",
                r"//server/",
                r"\\server\",
                r"\\server\share",
                r"//server/share/",
                r"\\server\.",
                r"//server/..",
                r"\\server\.\file",
                r"\\server\..\file",
                r"\\..\share\file",
                r"\\\share\file",
                r"\\server\\file",
                r"\\?\UNC\server",
                r"\\?\UNC\server\",
                r"\\?\UNC\server\share",
                r"\\?\unc\server\share",
                r"\\?\UnC\server\share\",
                r"\\?\unc\server\.",
                r"\\?\unc\server\..\file",
                r"\\?\UnC\server\\file",
                r"\\?\UNC\\share\file",
                r"\\?\UNC\.\share\file",
                r"\\?\UNC\server\share/file",
            ] {
                structural(raw);
                assert_eq!(
                    consent_path_with(Path::new(raw), |_| panic!("conversion of {raw}")),
                    None,
                    "{raw}"
                );
            }
            for raw in [r"\file", r"/file", r"C:file"] {
                structural(raw);
                let full = consent_path_with(Path::new(raw), |input| {
                    assert_eq!(input.as_os_str(), raw);
                    Ok(PathBuf::from(r"C:\file"))
                });
                assert_eq!(full.as_deref(), Some(r"C:\file"));
            }
            for raw in [
                r"C:\file",
                r"\\server\share\file",
                r"//server/share/file",
                r"\\?\UNC\server\share\file",
                r"\\?\unc\server\share\file",
                r"\\?\C:\name.",
                r"\\?\C:\name ",
                r"\\?\C:\NUL.txt",
                r"\\?\C:\name/",
                r"C:\dir\COM10.txt",
            ] {
                let path = Path::new(raw);
                assert_eq!(confirmed_path(Some(path)).unwrap().as_os_str(), raw);
                assert_eq!(merge_confirmation_path(path).as_deref(), Some(raw));
            }
        }

        #[cfg(windows)]
        #[test]
        fn confirmation_prefixes() {
            for raw in [
                r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\file",
                r"\\?\voLuME{ABCDEF01-2345-6789-aBcD-EF0123456789}\dir\file.",
                r"\\?\UnC\server\share\file",
                r"C:/dir/file",
                r"\\?\C:\dir\file",
            ] {
                let path = Path::new(raw);
                assert_eq!(confirmed_path(Some(path)).unwrap().as_os_str(), raw);
                assert_eq!(merge_confirmation_path(path).as_deref(), Some(raw));
            }
            for raw in [
                r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}",
                r"\\?\volume{01234567-89ab-cdef-0123-456789abcdef}\",
                r"\\?\GLOBALROOT",
                r"\\?\C:/",
                r"\\?\C:/foo",
                r"\\?\C:/foo\bar",
            ] {
                structural(raw);
                assert_eq!(merge_confirmation_path(Path::new(raw)), None);
            }
        }

        #[cfg(windows)]
        #[test]
        fn excluded_confirmation_prefixes() {
            for raw in [
                r"\\?\gLoBaLrOoT\Device\HarddiskVolume1\file",
                r"\\?\Other\file",
                r"\\?\Volume{}\file",
                r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}suffix\file",
                r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}/file\name",
                r"\\?\Volume[01234567-89ab-cdef-0123-456789abcdef]\file",
                r"\\?\Volume[01234567-89ab-cdef-0123-456789abcdef}\file",
                r"\\?\Device{01234567-89ab-cdef-0123-456789abcdef}\file",
                r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef]\file",
                r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdeg}\file",
                r"\\?\Volume{01234567_89ab-cdef-0123-456789abcdef}\file",
                r"\\?\Volume{0123456-789ab-cdef-0123-456789abcdef}\file",
                r"\\?\Volume{01234567-89ab-cdef-0123-456789abcde}\file",
                r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef0}\file",
                r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\file:stream",
            ] {
                let path = Path::new(raw);
                invalid(
                    Some(path),
                    &format!(
                        "Cannot confirm overwrite for a Windows device, stream, or trailing dot/space path: {raw}"
                    ),
                );
                assert_eq!(merge_confirmation_path(path), None, "{raw}");
                assert_eq!(
                    consent_path_with(Path::new("file"), |_| Ok(path.to_owned())),
                    None
                );
            }
        }

        #[cfg(windows)]
        #[test]
        fn exclusions_precede_conversion() {
            for raw in [
                r"\\.\C:\dir\file",
                r"//./C:/file",
                r"\/.\pipe\name",
                r"C:\out.bin:probe",
                r"\\?\C:\out:stream",
                r"\\server\share\file:ads",
                r"C:\dir:stream\file",
                r"C:\out.",
                r"C:\file..",
                r"C:\...",
                r"C:\out ",
                r"C:\NUL",
                r"C:\nul.txt",
                r"C:\com1.tar.gz",
                r"C:\lpt9.txt",
                r"C:\Con .txt",
                r"C:\prn",
                r"C:\Aux.dat",
            ] {
                let path = Path::new(raw);
                invalid(
                    Some(path),
                    &format!(
                        "Cannot confirm overwrite for a Windows device, stream, or trailing dot/space path: {raw}"
                    ),
                );
                assert_eq!(merge_confirmation_path(path), None);
            }
            for raw in [
                "out.bin.",
                "out.bin ",
                "NUL",
                "NUL.txt",
                "out:probe",
                "C:file.",
            ] {
                assert_eq!(
                    consent_path_with(Path::new(raw), |_| panic!("unsafe conversion of {raw}")),
                    None
                );
            }
            assert_eq!(
                consent_path_with(Path::new("file"), |_| Ok(PathBuf::from(r"C:\NUL"))),
                None
            );
        }

        #[cfg(unix)]
        #[test]
        fn native_unix_file_and_link_parent() {
            use std::os::unix::fs::symlink;
            let cwd = std::env::current_dir().unwrap();
            let root = tempfile::tempdir_in(&cwd).unwrap();
            let relative_root = root.path().strip_prefix(&cwd).unwrap();
            let dir = root.path().join("sub");
            let nested = dir.join("nested");
            let link = root.path().join("link");
            std::fs::create_dir_all(&nested).unwrap();
            symlink(&nested, &link).unwrap();
            let src = root.path().join("src");
            std::fs::write(&src, b"NEW").unwrap();
            let bundle = split_file(&src, root.path(), BUFFER_SIZE as u64, None, |_| {})
                .unwrap()
                .bundle_path;
            for name in ["file\\", "out.", "out ", "NUL.txt", "file:ads", "..."] {
                let relative = relative_root.join("link/..").join(name);
                assert!(relative.is_relative());
                let path = root.path().join("link/..").join(name);
                // Following the link before `..` selects sub, not the fixture root.
                let alternative = root.path().join(name);
                std::fs::write(&alternative, b"KEEP").unwrap();
                std::fs::write(dir.join(name), b"OLD").unwrap();
                assert_eq!(read_bounded(&relative, 8).unwrap(), b"OLD");
                let prepared = merge_confirmation_path(&relative).unwrap();
                assert_eq!(prepared, path.to_str().unwrap());
                let restored =
                    merge_confirmed_file(&bundle, Some(Path::new(&prepared)), None, |_| {})
                        .unwrap();
                assert_eq!(restored.as_os_str(), path.as_os_str());
                assert_eq!(read_bounded(&dir.join(name), 8).unwrap(), b"NEW");
                assert_eq!(read_bounded(&alternative, 8).unwrap(), b"KEEP");
                assert_eq!(std::fs::read_link(&link).unwrap(), nested);
            }
        }
    }

    #[test]
    fn test_wrapper_invalid_manifest_precedes_canonicalize_error() {
        let temp = tempfile::tempdir().unwrap();
        let bundle = temp.path().join("bad_manifest.chunks");
        let child = bundle.join("child");
        std::fs::create_dir_all(&child).unwrap();

        let bad_manifest = Manifest {
            version: 99,
            hash_algorithm: "blake3".to_string(),
            original_file: OriginalFileInfo {
                name: "orig.bin".to_string(),
                size_bytes: 0,
                blake3: blake3::hash(b"").to_hex().to_string(),
            },
            chunk_size_bytes: 1024 * 1024,
            total_chunks: 0,
            chunks: Vec::new(),
        };
        assert!(validate_manifest(&bad_manifest).is_err());
        let manifest_json = serde_json::to_string_pretty(&bad_manifest).unwrap();
        std::fs::write(bundle.join("manifest.json"), manifest_json).unwrap();

        let bundle_arg = bundle.join("child").join("..");
        let mut canonicalize_calls = 0usize;
        let err = merge_bundle_with_canonicalize_for_test(
            &bundle_arg,
            None,
            false,
            None,
            |_| {
                canonicalize_calls += 1;
                assert!(canonicalize_calls <= 1, "canonicalize call limit exceeded");
                Err(std::io::Error::new(
                    ErrorKind::PermissionDenied,
                    "distinctive injected canonicalize failure",
                ))
            },
            |_| {},
        )
        .expect_err("invalid manifest must fail before destination resolution");

        assert_eq!(canonicalize_calls, 0);
        match err {
            ChunkerError::InvalidManifest(ref msg) => {
                assert_eq!(msg, "Unsupported version or hash algorithm");
                assert_eq!(
                    err.to_string(),
                    "Invalid manifest: Unsupported version or hash algorithm"
                );
            }
            other => panic!("expected InvalidManifest, got {other:?}"),
        }
    }

    #[test]
    fn test_wrapper_valid_manifest_propagates_canonicalize_io_error() {
        let temp = tempfile::tempdir().unwrap();
        let staging = temp.path().join("staging");
        let bundle_parent = temp.path().join("bundle_parent");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&bundle_parent).unwrap();

        let src_path = staging.join("valid_orig.bin");
        std::fs::write(&src_path, b"valid payload bytes").unwrap();
        let summary = split_file(&src_path, &bundle_parent, 1024 * 1024, None, |_| {}).unwrap();
        let child = summary.bundle_path.join("child");
        std::fs::create_dir_all(&child).unwrap();

        let bundle_arg = summary.bundle_path.join("child").join("..");
        let mut canonicalize_calls = 0usize;
        let mut events = 0usize;
        let err = merge_bundle_with_canonicalize_for_test(
            &bundle_arg,
            None,
            false,
            None,
            |_| {
                canonicalize_calls += 1;
                assert!(canonicalize_calls <= 1, "canonicalize call limit exceeded");
                Err(std::io::Error::new(
                    ErrorKind::PermissionDenied,
                    "distinctive injected canonicalize failure",
                ))
            },
            |_| events += 1,
        )
        .expect_err("canonicalize I/O failure must propagate");

        assert_eq!(canonicalize_calls, 1);
        assert_eq!(events, 0);
        match err {
            ChunkerError::Io(ref io_err) => {
                assert_eq!(io_err.kind(), ErrorKind::PermissionDenied);
                assert_eq!(
                    io_err.to_string(),
                    "distinctive injected canonicalize failure"
                );
                assert_eq!(
                    err.to_string(),
                    "I/O error: distinctive injected canonicalize failure"
                );
            }
            other => panic!("expected ChunkerError::Io, got {other:?}"),
        }

        let expected_dest = bundle_parent.join("valid_orig.bin");
        assert_eq!(
            std::fs::symlink_metadata(&expected_dest)
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
        assert_eq!(
            std::fs::symlink_metadata(make_tmp_path(&expected_dest))
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
        assert_eq!(
            std::fs::symlink_metadata(summary.bundle_path.join("valid_orig.bin"))
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
        assert_eq!(
            std::fs::symlink_metadata(child.join("valid_orig.bin"))
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
    }

    #[cfg(unix)]
    #[test]
    fn windows_share_spelling_is_an_ordinary_unix_name() {
        let bundle = Path::new(r"sub/\\?\UNC\example\share");
        let parent = resolve_default_output_parent_with(bundle, |_| panic!("unexpected lookup"));
        assert_eq!(parent.unwrap().as_os_str(), "sub");
    }

    #[cfg(windows)]
    mod share_root {
        use super::*;

        const ROOT: &str = r"\\?\UNC\example\share";
        const MIXED: [&str; 7] = ["UnC", "UNc", "Unc", "uNC", "uNc", "unC", "unc"];

        fn assert_root_error(err: ChunkerError, input: &str) {
            let expected = format!(
                "Cannot determine default output directory beside root bundle path: {input}. Specify --output."
            );
            let ChunkerError::InvalidArgument(ref inner) = err else {
                panic!("expected root refusal for {input:?}, got {err:?}");
            };
            assert_eq!(inner, &expected);
            assert_eq!(err.to_string(), format!("Invalid argument: {expected}"));
        }

        // All share spellings here are path text only. None reach a filesystem API.
        fn resolve(input: &str, resolved: Option<&str>) -> Result<PathBuf, ChunkerError> {
            let mut calls = 0;
            let result = resolve_default_output_parent_with(Path::new(input), |arg| {
                calls += 1;
                assert_eq!(calls, 1, "repeated resolution of {input:?}");
                assert_eq!(arg.as_os_str(), if input.is_empty() { "." } else { input });
                Ok(PathBuf::from(resolved.expect("unexpected resolution")))
            });
            assert_eq!(calls, usize::from(resolved.is_some()), "{input:?}");
            result
        }

        fn check(input: &str, resolved: Option<&str>, parent: Option<&str>) {
            let result = resolve(input, resolved);
            match parent {
                Some(path) => {
                    assert_eq!(result.unwrap().as_os_str(), path, "{input:?} {resolved:?}")
                }
                None => assert_root_error(result.unwrap_err(), input),
            }
        }

        #[test]
        fn uppercase_literal_never_defaults_to_working_folder() {
            check(ROOT, None, None);
        }

        fn mixed_roots(trigger: Option<&str>) {
            let mut wrong = Vec::new();
            for marker in MIXED {
                for end in ["", r"\", r"\\"] {
                    let root = format!(r"\\?\{marker}\example\share{end}");
                    let input = trigger.unwrap_or(&root);
                    match resolve(input, trigger.map(|_| root.as_str())) {
                        Err(err) => assert_root_error(err, input),
                        Ok(parent) => wrong.push((root, parent)),
                    }
                }
            }
            assert!(wrong.is_empty(), "share roots given parents: {wrong:#?}");
        }

        #[test]
        fn mixed_literals_never_select_server() {
            mixed_roots(None);
        }

        #[test]
        fn mixed_resolved_roots_never_select_server() {
            mixed_roots(Some(r"child\.."));
        }

        #[test]
        fn ordinary_roots_and_uppercase_endings() {
            for root in [
                r"\\example\share",
                r"\\example\share\",
                r"\\example\share\\",
                "//example/share",
                "//example/share/",
                "//example/share///",
                r"\\example/share",
                r"\\?\UNC\example\share\",
                r"\\?\UNC\example\share\\",
                r"C:\",
                r"\\?\C:\",
            ] {
                check(root, None, None);
                check(".", Some(root), None);
            }
        }

        #[test]
        fn resolved_error_names_original_argument() {
            for input in [
                "",
                ".",
                "..",
                "C:",
                "d:.",
                r"\\?\unc\example\share\.",
                r"sub\..",
            ] {
                check(input, Some(ROOT), None);
            }
        }

        #[test]
        fn non_ascii_roots_and_drive_triggers() {
            let root = r"\\?\uNc\hôte\共享";
            check(root, None, None);
            for input in ["", ".", "..", "C:", "d:.", r"\\example\share\sub\.."] {
                check(input, Some(root), None);
            }
        }

        #[test]
        fn resolution_error_keeps_cause() {
            let mut calls = 0;
            let err = resolve_default_output_parent_with(Path::new(r"sub\.."), |arg| {
                calls += 1;
                assert_eq!(calls, 1);
                assert_eq!(arg.as_os_str(), r"sub\..");
                Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    "cannot resolve fixture",
                ))
            })
            .unwrap_err();
            assert_eq!(calls, 1);
            let ChunkerError::Io(ref cause) = err else {
                panic!("{err:?}")
            };
            assert_eq!(cause.kind(), ErrorKind::PermissionDenied);
            assert_eq!(cause.to_string(), "cannot resolve fixture");
            assert_eq!(err.to_string(), "I/O error: cannot resolve fixture");
        }

        #[test]
        fn named_children_keep_native_parent() {
            for (path, parent) in [
                (r"\\?\UnC\example\share\bundle\\", r"\\?\UnC\example\share"),
                (r"\\?\unc\example\share\bundle", r"\\?\unc\example\share"),
                (r"\\?\UNC\example\share\bundle", r"\\?\UNC\example\share\"),
                (r"\\example\share\bundle", r"\\example\share\"),
                ("//example/share/bundle/", "//example/share/"),
                (r"\\?\unc\hôte\共享\dossier\", r"\\?\unc\hôte\共享"),
            ] {
                check(path, None, Some(parent));
                check(".", Some(path), Some(parent));
            }
            check("bundle", None, Some("."));
            check("sub/bundle/.", None, Some("sub"));
            check(r"C:sub\bundle", None, Some("C:sub"));
        }

        #[test]
        fn excluded_spellings_keep_both_routes() {
            // Prefix-only: the literal fallback is ".", but a resolved path
            // with no parent already gives the old root error.
            for path in [
                r"\\?\UNC\ex/ample\share",
                r"\\?\UNC\example\share/",
                r"\\?\UNC/abc\share",
                r"\\?\UNC",
                r"\\?\UNC\",
                r"\\?\UNC\example",
                r"\\?\UNC\\share",
                r"\\?\UNC\.\share",
                r"\\?\UNC\..\share",
                r"\\?\UNC\example\.",
                r"\\?\UNC\example\..",
                r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}",
            ] {
                check(path, None, Some("."));
                check(".", Some(path), None);
            }
            for (path, parent) in [
                (r"\\?\unc\example\share/bundle", r"\\?\unc\example"),
                (r"\\?\UnC\ex/ample\share", r"\\?\UnC\ex/ample"),
                (r"\\?\unc\example", r"\\?\unc\"),
                (r"\\?\unc\\share", r"\\?\unc\"),
                (r"\\?\unc\example\\share", r"\\?\unc\example"),
                (r"\\?\UNC\example\\share", r"\\?\UNC\example\"),
                (r"\\?\unc\.\share", r"\\?\unc\."),
                (r"\\?\unc\..\share", r"\\?\unc\.."),
                (r"\\?\UNCextra\example\share", r"\\?\UNCextra\example"),
                ("//?/UNC/example/share", "//?/UNC/example"),
                (r"\\?/UNC/example/share", r"\\?/UNC/example"),
                (r"//?\UNC\example\share", r"//?\UNC\example"),
                (r"\\.\UNC\example\share", r"\\.\UNC\example"),
                (r"\\?\GLOBALROOT\example\share", r"\\?\GLOBALROOT\example"),
                (r"\\example", r"\"),
            ] {
                check(path, None, Some(parent));
                check(".", Some(path), Some(parent));
            }
            check(r"\\?\UNC\example\", None, None);
            check(".", Some(r"\\?\UNC\example\"), None);
            for path in [r"\\?\unc\example\.", r"\\?\unc\example\.."] {
                check(path, Some(r"C:\local\bundle"), Some(r"C:\local"));
                check(".", Some(path), Some(r"\\?\unc\example"));
            }
        }

        use std::collections::BTreeMap;
        use std::fs;

        #[derive(Clone, Copy, Debug)]
        enum Case {
            Root { force: bool, occupied: bool },
            MissingChunk,
            Cancelled,
            InvalidManifest,
            Explicit,
        }

        // Include empty directories and exact bytes of every small fixture file.
        fn snapshot() -> BTreeMap<PathBuf, Option<Vec<u8>>> {
            let mut entries = BTreeMap::new();
            let mut dirs = vec![PathBuf::from(".")];
            while let Some(dir) = dirs.pop() {
                for entry in fs::read_dir(dir).unwrap() {
                    let entry = entry.unwrap();
                    let kind = entry.file_type().unwrap();
                    let path = entry.path();
                    if kind.is_dir() {
                        dirs.push(path.clone());
                        entries.insert(path, None);
                    } else {
                        assert!(kind.is_file());
                        entries.insert(path.clone(), Some(read_bounded(&path, 4096).unwrap()));
                    }
                }
            }
            entries
        }

        fn run_case(case: Case) {
            const INPUT: &str = r"sub\data.bin.chunks\child\..";
            const PAYLOAD: &[u8] = b"original payload";
            let explicit = Path::new(r"input\restored.bin");
            fs::create_dir("input").unwrap();
            fs::create_dir("sub").unwrap();
            let source = Path::new(r"input\data.bin");
            fs::write(source, PAYLOAD).unwrap();
            let bundle = split_file(source, Path::new("sub"), BUFFER_SIZE as u64, None, |_| {})
                .unwrap()
                .bundle_path;
            fs::create_dir(bundle.join("child")).unwrap();
            let mut manifest = load_manifest(&bundle).unwrap();
            assert_eq!(manifest.total_chunks, 1);
            match case {
                Case::MissingChunk => fs::remove_file(bundle.join("part-0000.chk")).unwrap(),
                Case::InvalidManifest | Case::Cancelled => {
                    manifest.version = 99;
                    fs::write(
                        bundle.join("manifest.json"),
                        serde_json::to_vec(&manifest).unwrap(),
                    )
                    .unwrap();
                }
                _ => {}
            }
            if !matches!(
                case,
                Case::Root {
                    occupied: false,
                    ..
                }
            ) {
                fs::write("data.bin", b"KEEP").unwrap();
            }
            let mut expected = snapshot();
            let output = matches!(case, Case::Explicit).then_some(explicit);
            let force = matches!(case, Case::Root { force: true, .. });
            let token = Arc::new(AtomicBool::new(matches!(case, Case::Cancelled)));
            let mut calls = 0;
            let mut progress = Vec::new();
            let result = merge_bundle_with_canonicalize_for_test(
                Path::new(INPUT),
                output,
                force,
                Some(&token),
                |arg| {
                    calls += 1;
                    assert_eq!(calls, 1, "repeated resolution");
                    assert_eq!(arg.as_os_str(), INPUT);
                    Ok(PathBuf::from(ROOT))
                },
                |event| progress.push(event.bytes_processed),
            );
            let resolve = matches!(case, Case::Root { .. } | Case::MissingChunk);
            assert_eq!(calls, usize::from(resolve), "resolution count for {case:?}");
            if output.is_none() {
                assert!(
                    progress.is_empty(),
                    "unexpected progress for {case:?}: {progress:?}"
                );
            }
            match case {
                Case::Root { .. } | Case::MissingChunk => {
                    assert_root_error(result.unwrap_err(), INPUT)
                }
                Case::Cancelled => {
                    let err = result.unwrap_err();
                    assert!(matches!(err, ChunkerError::Cancelled), "{err:?}");
                    assert_eq!(err.to_string(), "Operation cancelled by user");
                }
                Case::InvalidManifest => {
                    let err = result.unwrap_err();
                    assert!(
                        matches!(&err, ChunkerError::InvalidManifest(s) if s == "Unsupported version or hash algorithm"),
                        "{err:?}"
                    );
                    assert_eq!(
                        err.to_string(),
                        "Invalid manifest: Unsupported version or hash algorithm"
                    );
                }
                Case::Explicit => {
                    assert_eq!(result.unwrap().as_os_str(), explicit.as_os_str());
                    assert_eq!(progress, [PAYLOAD.len() as u64]);
                    expected.insert(Path::new(".").join(explicit), Some(PAYLOAD.to_vec()));
                }
            }
            assert_eq!(snapshot(), expected, "files changed for {case:?}");
        }

        // A broken fallback can write to the cwd. Bind each child to the exact
        // test and its own empty local cwd; never write to an inherited path.
        fn isolated(test: &str, cases: &[Case]) {
            use std::process::Command;
            use std::time::{Duration, Instant};

            const KEY: &str = "CHUNKER_SHARE_ROOT_CASE";
            let name = format!("merge::tests::share_root::{test}");
            if let Some(value) = std::env::var_os(KEY) {
                let index: usize = value.to_str().unwrap().parse().unwrap();
                let cwd = std::env::current_dir().unwrap();
                let mut args = std::env::args_os().skip(1);
                assert_eq!(args.next().unwrap(), "--exact");
                assert_eq!(args.next().unwrap(), name.as_str());
                assert_eq!(args.next().unwrap(), "--skip");
                assert_eq!(
                    args.next().unwrap(),
                    cwd.join(index.to_string()).as_os_str()
                );
                assert!(args.next().is_none());
                assert!(
                    cwd.file_name()
                        .unwrap()
                        .as_encoded_bytes()
                        .starts_with(b"a3-01-")
                );
                windows_fixture_drive_letter(&cwd);
                assert!(snapshot_dir_names(&cwd).is_empty());
                run_case(cases[index]);
                fs::write("complete", name).unwrap();
                return;
            }

            for (index, case) in cases.iter().enumerate() {
                let temp = tempfile::Builder::new().prefix("a3-01-").tempdir().unwrap();
                let dir = temp.path();
                let log = tempfile::NamedTempFile::new().unwrap();
                let mut child = Command::new(std::env::current_exe().unwrap())
                    .current_dir(dir)
                    .env(KEY, index.to_string())
                    .args(["--exact", &name, "--skip"])
                    .arg(dir.join(index.to_string()))
                    .stdout(log.as_file().try_clone().unwrap())
                    .stderr(log.as_file().try_clone().unwrap())
                    .spawn()
                    .unwrap();
                let start = Instant::now();
                let status = loop {
                    if let Some(status) = child.try_wait().unwrap() {
                        break status;
                    }
                    if start.elapsed() >= Duration::from_secs(30) {
                        let _ = child.kill();
                        child.wait().unwrap();
                        panic!("share root child timed out: {case:?}");
                    }
                    std::thread::yield_now();
                };
                let output = read_bounded(log.path(), 65536).unwrap();
                let text = String::from_utf8_lossy(&output);
                assert!(status.success(), "{case:?}: {text}");
                let marker = read_bounded(&dir.join("complete"), 256);
                assert_eq!(
                    marker.as_deref().ok(),
                    Some(name.as_bytes()),
                    "missing completion for {case:?}: {text}"
                );
            }
        }

        #[test]
        fn root_precedes_output() {
            use Case::Root;
            isolated(
                "root_precedes_output",
                &[
                    Root {
                        force: true,
                        occupied: true,
                    },
                    Root {
                        force: true,
                        occupied: false,
                    },
                    Root {
                        force: false,
                        occupied: true,
                    },
                    Root {
                        force: false,
                        occupied: false,
                    },
                ],
            );
        }

        #[test]
        fn root_precedes_missing_chunk() {
            isolated("root_precedes_missing_chunk", &[Case::MissingChunk]);
        }

        #[test]
        fn cancel_precedes_bad_bundle() {
            isolated("cancel_precedes_bad_bundle", &[Case::Cancelled]);
        }

        #[test]
        fn invalid_manifest_precedes_resolution() {
            isolated(
                "invalid_manifest_precedes_resolution",
                &[Case::InvalidManifest],
            );
        }

        #[test]
        fn explicit_bypasses_resolution() {
            isolated("explicit_bypasses_resolution", &[Case::Explicit]);
        }
    }

    #[test]
    fn test_default_output_trigger_and_no_parent_root_decision() {
        // Trigger classification: affected relative forms, empty path, and literal roots
        assert!(matches!(
            classify_default_output_route(Path::new("")),
            DefaultOutputRoute::Canonicalize {
                use_cur_dir_fallback: true
            }
        ));
        for p in [
            ".",
            "./",
            "./.",
            "..",
            "../",
            "../.",
            "child/..",
            "child/../",
            "../..",
        ] {
            assert!(
                matches!(
                    classify_default_output_route(Path::new(p)),
                    DefaultOutputRoute::Canonicalize {
                        use_cur_dir_fallback: false
                    }
                ),
                "expected Canonicalize for `{p}`"
            );
        }

        // Ordinary named paths (including `bundle/.` and `bundle..`) keep safe_parent route
        for p in [
            "bundle.chunks",
            "bundle.chunks/",
            "sub/bundle.chunks",
            "bundle/.",
            "bundle/./",
            "sub/bundle/.",
            "bundle..",
            "/abs/bundle.chunks",
        ] {
            assert!(
                matches!(
                    classify_default_output_route(Path::new(p)),
                    DefaultOutputRoute::SafeParent
                ),
                "expected SafeParent for `{p}`"
            );
        }

        // Empty input resolves as `.` (never forwards `""` to canonicalize)
        let mut seen_targets = Vec::new();
        let resolved_parent = resolve_default_output_parent_with(Path::new(""), |p| {
            seen_targets.push(p.to_path_buf());
            Ok(PathBuf::from("/parent/my.chunks"))
        })
        .unwrap();
        assert_eq!(seen_targets, vec![PathBuf::from(".")]);
        assert_eq!(
            resolved_parent.as_os_str(),
            Path::new("/parent").as_os_str()
        );

        // Literal root `/` uses the no-parent route without canonicalizing
        assert!(matches!(
            classify_default_output_route(Path::new("/")),
            DefaultOutputRoute::LiteralRoot
        ));

        // Synthetic resolved no-parent root error decision for dot-component path (injection-only)
        let mut dot_root_calls = 0usize;
        let err = resolve_default_output_parent_with(Path::new("."), |_| {
            dot_root_calls += 1;
            Ok(PathBuf::from("/"))
        })
        .expect_err("resolved root with no parent must be rejected");
        assert_eq!(dot_root_calls, 1);
        match err {
            ChunkerError::InvalidArgument(ref msg) => {
                assert_eq!(
                    msg,
                    "Cannot determine default output directory beside root bundle path: .. Specify --output."
                );
                assert_eq!(
                    err.to_string(),
                    "Invalid argument: Cannot determine default output directory beside root bundle path: .. Specify --output."
                );
            }
            other => panic!("expected InvalidArgument, got {other:?}"),
        }

        let mut lit_root_calls = 0usize;
        let lit_root_err = resolve_default_output_parent_with(Path::new("/"), |_| {
            lit_root_calls += 1;
            Err(std::io::Error::new(
                ErrorKind::PermissionDenied,
                "canonicalizer must not run for literal root",
            ))
        })
        .expect_err("literal root must be rejected");
        assert_eq!(lit_root_calls, 0);
        assert!(matches!(lit_root_err, ChunkerError::InvalidArgument(_)));

        #[cfg(windows)]
        {
            // Literal Windows drive & UNC roots classify as LiteralRoot and call canonicalizer 0 times
            for root in [r"C:\", r"C:\.", r"\\?\C:\", r"\\server\share\"] {
                assert!(
                    matches!(
                        classify_default_output_route(Path::new(root)),
                        DefaultOutputRoute::LiteralRoot
                    ),
                    "expected LiteralRoot for Windows root `{root}`"
                );
                let mut calls = 0usize;
                let root_err = resolve_default_output_parent_with(Path::new(root), |_| {
                    calls += 1;
                    Err(std::io::Error::new(
                        ErrorKind::PermissionDenied,
                        "canonicalizer must not run for literal Windows root",
                    ))
                })
                .expect_err("literal Windows root must be rejected");
                assert_eq!(calls, 0);
                assert!(matches!(root_err, ChunkerError::InvalidArgument(_)));
            }
            // Drive-relative `C:` and `C:.` both parse as `[Component::Prefix(Disk('C'))]` on Windows
            // and now route through the canonicalizer without `.` fallback (`use_cur_dir_fallback: false`).
            for bare in ["C:", "C:.", "d:", "D:."] {
                assert_eq!(Path::new(bare).components().count(), 1);
                assert!(matches!(
                    Path::new(bare).components().next_back(),
                    Some(std::path::Component::Prefix(p))
                        if matches!(p.kind(), std::path::Prefix::Disk(_))
                ));
                assert!(
                    matches!(
                        classify_default_output_route(Path::new(bare)),
                        DefaultOutputRoute::Canonicalize {
                            use_cur_dir_fallback: false
                        }
                    ),
                    "expected Canonicalize {{ use_cur_dir_fallback: false }} for `{bare}`"
                );
            }

            // Named drive-relative paths and bare verbatim disk prefix stay on SafeParent.
            for safe in [
                "C:bundle.chunks",
                "C:bundle.chunks/",
                "C:sub/bundle.chunks",
                "C:bundle/.",
                "C:bundle..",
                r"\\?\C:",
            ] {
                assert!(
                    matches!(
                        classify_default_output_route(Path::new(safe)),
                        DefaultOutputRoute::SafeParent
                    ),
                    "expected SafeParent for `{safe}`"
                );
            }

            let mut win_dot_calls = 0usize;
            let win_root_err = resolve_default_output_parent_with(Path::new(".."), |_| {
                win_dot_calls += 1;
                Ok(PathBuf::from(r"\\?\C:\"))
            })
            .expect_err("resolved Windows root with no parent must be rejected");
            assert_eq!(win_dot_calls, 1);
            match win_root_err {
                ChunkerError::InvalidArgument(ref msg) => {
                    assert_eq!(
                        msg,
                        "Cannot determine default output directory beside root bundle path: ... Specify --output."
                    );
                }
                other => panic!("expected InvalidArgument, got {other:?}"),
            }
        }

        #[cfg(not(windows))]
        {
            for bare in ["C:", "C:."] {
                assert!(
                    matches!(
                        classify_default_output_route(Path::new(bare)),
                        DefaultOutputRoute::SafeParent
                    ),
                    "non-Windows `{bare}` must remain SafeParent"
                );
            }
        }
    }

    #[test]
    fn test_wrapper_forced_omitted_output_passes_resolved_dest_to_force_guard() {
        let temp = tempfile::tempdir().unwrap();
        let staging = temp.path().join("staging");
        let bundle_parent = temp.path().join("bundle_parent");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&bundle_parent).unwrap();

        let data = b"forced omitted output guard destination check";
        let src_path = staging.join("guarded.bin");
        std::fs::write(&src_path, data).unwrap();
        let summary = split_file(&src_path, &bundle_parent, 1024 * 1024, None, |_| {}).unwrap();
        let child = summary.bundle_path.join("child");
        std::fs::create_dir_all(&child).unwrap();

        let bundle_arg = summary.bundle_path.join("child").join("..");
        let mut guard_seen_dest: Option<PathBuf> = None;
        let returned = merge_bundle_inner(
            &bundle_arg,
            Destination::Select {
                output: None,
                force: true,
            },
            None,
            |manifest, dest| {
                guard_seen_dest = Some(dest.to_path_buf());
                ensure_not_bundle_member(&bundle_arg, manifest, dest)
            },
            |p| std::fs::canonicalize(p),
            MergeSyncHooks {
                sync_tmp: File::sync_all,
                sync_dir: |_: &Path| Ok(()),
            },
            rename_output,
            |_| {},
        )
        .expect("forced omitted-output merge must succeed");

        let expected_canon = std::fs::canonicalize(&bundle_parent)
            .unwrap()
            .join("guarded.bin");
        assert_eq!(
            guard_seen_dest.as_deref().map(Path::as_os_str),
            Some(expected_canon.as_os_str())
        );
        assert_eq!(returned.as_os_str(), expected_canon.as_os_str());
        assert_eq!(
            std::fs::canonicalize(&returned).unwrap(),
            std::fs::canonicalize(bundle_parent.join("guarded.bin")).unwrap()
        );
        assert!(bundle_parent.join("guarded.bin").is_file());
    }

    #[test]
    fn test_literal_roots_reject_without_canonicalizing() {
        #[cfg(windows)]
        let roots: &[&str] = &[r"/", r"C:\", r"C:\.", r"\\?\C:\", r"\\server\share\"];
        #[cfg(not(windows))]
        let roots: &[&str] = &["/"];

        for &raw in roots {
            let root = Path::new(raw);
            let mut calls = 0usize;
            let res = resolve_default_output_parent_with(root, |_| {
                calls += 1;
                assert!(calls <= 1, "canonicalize call limit exceeded for `{raw}`");
                Err(std::io::Error::new(
                    ErrorKind::PermissionDenied,
                    "distinctive root canonicalize injection",
                ))
            });

            assert_eq!(
                calls, 0,
                "literal root `{raw}` must reject without calling canonicalize"
            );
            let expected_inner = format!(
                "Cannot determine default output directory beside root bundle path: {}. Specify --output.",
                root.display()
            );
            let expected_display = format!("Invalid argument: {expected_inner}");
            match res {
                Err(ref err @ ChunkerError::InvalidArgument(ref msg)) => {
                    assert_eq!(msg, &expected_inner);
                    assert_eq!(err.to_string(), expected_display);
                }
                other => panic!("expected InvalidArgument for `{raw}`, got {other:?}"),
            }
        }
    }

    fn read_bounded(path: &Path, max_bytes: usize) -> std::io::Result<Vec<u8>> {
        use std::io::Read;
        let file = File::open(path)?;
        let mut reader = file.take((max_bytes as u64).saturating_add(1));
        let mut buf = Vec::new();
        loop {
            let mut chunk = [0u8; 4096];
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        assert!(
            buf.len() <= max_bytes,
            "read from {} exceeded bound of {max_bytes} bytes",
            path.display()
        );
        Ok(buf)
    }

    #[test]
    fn test_wrapper_sync_failure_preserves_destination_and_cleans_tmp() {
        let temp = tempfile::tempdir().unwrap();
        let staging = temp.path().join("staging");
        let bundle_parent = temp.path().join("bundle_parent");
        let dest_dir = temp.path().join("dest");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&bundle_parent).unwrap();
        std::fs::create_dir_all(&dest_dir).unwrap();

        let source_bytes = b"chunker sync failure recovery payload -- original bytes";
        let src_path = staging.join("sample.bin");
        std::fs::write(&src_path, source_bytes).unwrap();
        let summary = split_file(&src_path, &bundle_parent, 1024 * 1024, None, |_| {}).unwrap();

        let dest_path = dest_dir.join("restored.bin");
        let old_dest_bytes = b"preexisting-dest";
        assert_ne!(old_dest_bytes.len(), source_bytes.len());
        std::fs::write(&dest_path, old_dest_bytes).unwrap();

        let expected_tmp_path = make_tmp_path(&dest_path);
        assert!(
            !expected_tmp_path.exists(),
            "temporary output {} must not exist before merge",
            expected_tmp_path.display()
        );

        let mut sync_calls = 0usize;
        let mut dir_sync_calls = 0usize;
        let mut observed_tmp_len: Option<u64> = None;
        let mut observed_tmp_exists: Option<bool> = None;
        let mut observed_dest_during_sync: Option<Vec<u8>> = None;

        let res = merge_bundle_inner(
            &summary.bundle_path,
            Destination::Select {
                output: Some(&dest_path),
                force: true,
            },
            None,
            |manifest, dest| ensure_not_bundle_member(&summary.bundle_path, manifest, dest),
            |p| std::fs::canonicalize(p),
            MergeSyncHooks {
                sync_tmp: |tmp_file: &File| {
                    sync_calls += 1;
                    observed_tmp_len = Some(
                        tmp_file
                            .metadata()
                            .expect("open temporary file metadata during sync")
                            .len(),
                    );
                    observed_tmp_exists = Some(expected_tmp_path.exists());
                    observed_dest_during_sync = Some(
                        read_bounded(&dest_path, 4096)
                            .expect("read existing destination during sync"),
                    );
                    Err(std::io::Error::other(
                        "synthetic merge temporary output sync failure",
                    ))
                },
                sync_dir: |_: &Path| {
                    dir_sync_calls += 1;
                    Ok(())
                },
            },
            rename_output,
            |_| {},
        );

        assert_eq!(
            dir_sync_calls, 0,
            "dir sync must not run on temp sync failure"
        );

        // a. Sync closure ran, temporary file had full expected length, .tmp existed,
        //    and destination still held its old bytes at sync time.
        assert_eq!(sync_calls, 1, "sync closure must run once");
        assert_eq!(
            observed_tmp_len,
            Some(source_bytes.len() as u64),
            "temporary output must have full expected length before sync"
        );
        assert_eq!(
            observed_tmp_exists,
            Some(true),
            "expected temporary path {} must exist during sync",
            expected_tmp_path.display()
        );
        assert_eq!(
            observed_dest_during_sync.as_deref(),
            Some(old_dest_bytes.as_slice()),
            "destination must still hold its old bytes during sync"
        );

        // b. Destination still contains those exact old bytes after Merge returns.
        let dest_after_failure =
            read_bounded(&dest_path, 4096).expect("read destination after sync failure");
        assert_eq!(
            dest_after_failure, old_dest_bytes,
            "destination must remain unchanged after sync failure"
        );

        // c. Expected .tmp path is absent after Merge returns.
        assert!(
            !expected_tmp_path.exists()
                && matches!(
                    std::fs::symlink_metadata(&expected_tmp_path),
                    Err(ref e) if e.kind() == ErrorKind::NotFound
                ),
            "expected temporary path {} to be removed after sync failure",
            expected_tmp_path.display()
        );

        // d. Result is ChunkerError::Io with exact injected kind, inner message, and outer display text.
        match res {
            Err(ref err @ ChunkerError::Io(ref io_err)) => {
                assert_eq!(io_err.kind(), ErrorKind::Other);
                assert_eq!(
                    io_err.to_string(),
                    "synthetic merge temporary output sync failure"
                );
                assert_eq!(
                    err.to_string(),
                    "I/O error: synthetic merge temporary output sync failure"
                );
            }
            other => panic!("expected ChunkerError::Io from sync failure, got {other:?}"),
        }

        // Retry through public merge_bundle with force=true and verify restored bytes.
        let retried_path = merge_bundle(&summary.bundle_path, Some(&dest_path), true, None, |_| {})
            .expect("retry through public merge_bundle with force=true must succeed");
        assert_eq!(retried_path, dest_path);

        let restored_bytes =
            read_bounded(&dest_path, 4096).expect("read destination after successful retry");
        assert_eq!(restored_bytes, source_bytes);
        assert!(
            !expected_tmp_path.exists(),
            "temporary path {} must be absent after successful retry",
            expected_tmp_path.display()
        );
    }

    #[test]
    fn test_wrapper_dir_sync_receives_output_parent_different_from_bundle_and_observes_new_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let staging = temp.path().join("staging");
        let bundle_parent = temp.path().join("bundle_parent");
        let output_parent = temp.path().join("output_parent");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&bundle_parent).unwrap();
        std::fs::create_dir_all(&output_parent).unwrap();

        let source_bytes = b"dir sync output parent differs from bundle parent";
        let src_path = staging.join("sample.bin");
        std::fs::write(&src_path, source_bytes).unwrap();
        let summary = split_file(&src_path, &bundle_parent, 1024 * 1024, None, |_| {}).unwrap();

        let dest_path = output_parent.join("restored.bin");
        let expected_tmp = make_tmp_path(&dest_path);
        assert_ne!(bundle_parent, output_parent);

        let mut dir_sync_calls = 0usize;
        let mut observed_parent: Option<PathBuf> = None;
        let mut observed_bytes: Option<Vec<u8>> = None;
        let mut observed_tmp_absent: Option<bool> = None;

        let returned = merge_bundle_inner(
            &summary.bundle_path,
            Destination::Select {
                output: Some(&dest_path),
                force: false,
            },
            None,
            |manifest, dest| ensure_not_bundle_member(&summary.bundle_path, manifest, dest),
            |p| std::fs::canonicalize(p),
            MergeSyncHooks {
                sync_tmp: File::sync_all,
                sync_dir: |parent: &Path| {
                    dir_sync_calls += 1;
                    observed_parent = Some(parent.to_path_buf());
                    observed_bytes = dest_path.exists().then(|| {
                        read_bounded(&dest_path, 4096).expect("read destination at dir sync")
                    });
                    observed_tmp_absent = Some(!expected_tmp.exists());
                    Ok(())
                },
            },
            rename_output,
            |_| {},
        )
        .expect("merge with directory sync hook must succeed");

        assert_eq!(returned, dest_path);
        assert_eq!(dir_sync_calls, 1, "directory sync hook must run once");
        assert_eq!(observed_parent.as_deref(), Some(output_parent.as_path()));
        assert_eq!(observed_bytes.as_deref(), Some(source_bytes.as_slice()));
        assert_eq!(observed_tmp_absent, Some(true));
    }

    #[test]
    fn test_wrapper_bare_relative_output_syncs_dot_in_subprocess() {
        const ENV_KEY: &str = "CHUNKER_SUBPROCESS_REL_MERGE_BUNDLE";
        assert_eq!(safe_parent(Path::new("out.bin")), Path::new("."));

        if let Some(bundle_os) = std::env::var_os(ENV_KEY) {
            let bundle_path = PathBuf::from(bundle_os);
            let mut dir_sync_calls = 0usize;
            let mut observed_parent: Option<PathBuf> = None;
            let mut observed_dest_bytes: Option<Vec<u8>> = None;
            let mut observed_tmp_absent: Option<bool> = None;

            let returned = merge_bundle_inner(
                &bundle_path,
                Destination::Select {
                    output: Some(Path::new("out.bin")),
                    force: false,
                },
                None,
                |manifest, dest| ensure_not_bundle_member(&bundle_path, manifest, dest),
                |p| std::fs::canonicalize(p),
                MergeSyncHooks {
                    sync_tmp: File::sync_all,
                    sync_dir: |parent: &Path| {
                        dir_sync_calls += 1;
                        observed_parent = Some(parent.to_path_buf());
                        observed_dest_bytes = Some(read_bounded(Path::new("out.bin"), 4096)?);
                        observed_tmp_absent = Some(!make_tmp_path(Path::new("out.bin")).exists());
                        Ok(())
                    },
                },
                rename_output,
                |_| {},
            )
            .expect("bare relative output merge must succeed");

            assert_eq!(returned, Path::new("out.bin"));
            assert_eq!(dir_sync_calls, 1);
            assert_eq!(observed_parent.as_deref(), Some(Path::new(".")));
            assert_eq!(
                observed_dest_bytes.as_deref(),
                Some(b"bare relative out.bin sync parent dot check".as_slice())
            );
            assert_eq!(observed_tmp_absent, Some(true));
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let staging = temp.path().join("staging");
        let bundle_parent = temp.path().join("bundle_parent");
        let work_dir = temp.path().join("work_cwd");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&bundle_parent).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();

        let src_path = staging.join("sample.bin");
        std::fs::write(&src_path, b"bare relative out.bin sync parent dot check").unwrap();
        let summary = split_file(&src_path, &bundle_parent, 1024 * 1024, None, |_| {}).unwrap();

        let exe = std::env::current_exe().expect("locate current test executable");
        let output = std::process::Command::new(exe)
            .current_dir(&work_dir)
            .env(ENV_KEY, &summary.bundle_path)
            .args([
                "--exact",
                "merge::tests::test_wrapper_bare_relative_output_syncs_dot_in_subprocess",
                "--nocapture",
            ])
            .output()
            .expect("run subprocess relative merge check");

        assert!(
            output.status.success(),
            "subprocess relative merge check failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            read_bounded(&work_dir.join("out.bin"), 4096).unwrap(),
            b"bare relative out.bin sync parent dot check"
        );
    }

    #[test]
    fn test_wrapper_forced_replacement_sync_dir_observes_new_bytes_and_preserves_output_on_error() {
        let temp = tempfile::tempdir().unwrap();
        let staging = temp.path().join("staging");
        let bundle_parent = temp.path().join("bundle_parent");
        let dest_dir = temp.path().join("dest");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&bundle_parent).unwrap();
        std::fs::create_dir_all(&dest_dir).unwrap();

        let new_bytes = b"fresh replacement payload for forced merge directory sync";
        let src_path = staging.join("sample.bin");
        std::fs::write(&src_path, new_bytes).unwrap();
        let summary = split_file(&src_path, &bundle_parent, 1024 * 1024, None, |_| {}).unwrap();

        let dest_path = dest_dir.join("restored.bin");
        let old_bytes = b"old-destination-bytes";
        std::fs::write(&dest_path, old_bytes).unwrap();
        let expected_tmp = make_tmp_path(&dest_path);

        let mut dir_sync_calls = 0usize;
        let mut observed_bytes_during_sync: Option<Vec<u8>> = None;
        let mut observed_tmp_absent: Option<bool> = None;

        let res = merge_bundle_inner(
            &summary.bundle_path,
            Destination::Select {
                output: Some(&dest_path),
                force: true,
            },
            None,
            |manifest, dest| ensure_not_bundle_member(&summary.bundle_path, manifest, dest),
            |p| std::fs::canonicalize(p),
            MergeSyncHooks {
                sync_tmp: File::sync_all,
                sync_dir: |_: &Path| {
                    dir_sync_calls += 1;
                    observed_bytes_during_sync = Some(read_bounded(&dest_path, 4096)?);
                    observed_tmp_absent = Some(!expected_tmp.exists());
                    Err(std::io::Error::other("forced dir sync error"))
                },
            },
            rename_output,
            |_| {},
        );

        assert_eq!(dir_sync_calls, 1);
        assert_eq!(
            observed_bytes_during_sync.as_deref(),
            Some(new_bytes.as_slice())
        );
        assert_eq!(observed_tmp_absent, Some(true));

        let expected_display = format!(
            "Merged file is in place at {}, but crash durability could not be confirmed: forced dir sync error. A normal retry will find the destination already exists. Using --force repeats the merge.",
            dest_path.display()
        );
        match res {
            Err(
                ref err @ ChunkerError::MergeDurabilityUnconfirmed {
                    ref destination,
                    ref source,
                },
            ) => {
                assert_eq!(destination, &dest_path);
                assert_eq!(source.kind(), ErrorKind::Other);
                assert_eq!(source.to_string(), "forced dir sync error");
                assert_eq!(err.to_string(), expected_display);
            }
            other => panic!("expected MergeDurabilityUnconfirmed, got {other:?}"),
        }

        // New output remains in place (no rollback or deletion) and .tmp is gone.
        assert_eq!(read_bounded(&dest_path, 4096).unwrap(), new_bytes);
        assert!(!expected_tmp.exists());

        // Normal retry sees DestinationAlreadyExists; --force repeats successfully.
        assert!(matches!(
            merge_bundle(&summary.bundle_path, Some(&dest_path), false, None, |_| {}),
            Err(ChunkerError::DestinationAlreadyExists(ref p)) if p == &dest_path
        ));
        let forced = merge_bundle(&summary.bundle_path, Some(&dest_path), true, None, |_| {})
            .expect("forced retry after unconfirmed durability must succeed");
        assert_eq!(forced, dest_path);
        assert_eq!(read_bounded(&dest_path, 4096).unwrap(), new_bytes);
    }

    #[test]
    fn test_wrapper_dir_sync_eio_returns_merge_durability_unconfirmed() {
        let temp = tempfile::tempdir().unwrap();
        let staging = temp.path().join("staging");
        let bundle_parent = temp.path().join("bundle_parent");
        let dest_dir = temp.path().join("dest");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&bundle_parent).unwrap();
        std::fs::create_dir_all(&dest_dir).unwrap();

        let source_bytes = b"post-rename EIO durability unconfirmed payload";
        let src_path = staging.join("sample.bin");
        std::fs::write(&src_path, source_bytes).unwrap();
        let summary = split_file(&src_path, &bundle_parent, 1024 * 1024, None, |_| {}).unwrap();

        let dest_path = dest_dir.join("restored.bin");
        let mut dir_sync_calls = 0usize;
        let injected = std::io::Error::from_raw_os_error(5);
        let expected_source_text = injected.to_string();

        let res = merge_bundle_inner(
            &summary.bundle_path,
            Destination::Select {
                output: Some(&dest_path),
                force: false,
            },
            None,
            |manifest, dest| ensure_not_bundle_member(&summary.bundle_path, manifest, dest),
            |p| std::fs::canonicalize(p),
            MergeSyncHooks {
                sync_tmp: File::sync_all,
                sync_dir: |_: &Path| {
                    dir_sync_calls += 1;
                    Err(std::io::Error::from_raw_os_error(5))
                },
            },
            rename_output,
            |_| {},
        );

        assert_eq!(dir_sync_calls, 1);
        let expected_display = format!(
            "Merged file is in place at {}, but crash durability could not be confirmed: {}. A normal retry will find the destination already exists. Using --force repeats the merge.",
            dest_path.display(),
            expected_source_text
        );
        match res {
            Err(
                ref err @ ChunkerError::MergeDurabilityUnconfirmed {
                    ref destination,
                    ref source,
                },
            ) => {
                assert_eq!(destination, &dest_path);
                assert_eq!(source.raw_os_error(), Some(5));
                assert_eq!(err.to_string(), expected_display);
            }
            other => panic!("expected MergeDurabilityUnconfirmed, got {other:?}"),
        }

        assert_eq!(read_bounded(&dest_path, 4096).unwrap(), source_bytes);
        assert!(!make_tmp_path(&dest_path).exists());
    }

    #[test]
    fn test_wrapper_failed_rename_never_calls_dir_sync_and_cleans_tmp() {
        for force in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let staging = temp.path().join("staging");
            let bundle_parent = temp.path().join("bundle_parent");
            let dest_dir = temp.path().join("dest");
            std::fs::create_dir_all(&staging).unwrap();
            std::fs::create_dir_all(&bundle_parent).unwrap();
            std::fs::create_dir_all(&dest_dir).unwrap();

            let src_path = staging.join("sample.bin");
            std::fs::write(&src_path, b"rename failure skips dir sync").unwrap();
            let summary = split_file(&src_path, &bundle_parent, 1024 * 1024, None, |_| {}).unwrap();

            let dest_path = dest_dir.join("restored.bin");
            let expected_tmp = make_tmp_path(&dest_path);
            let mut tmp_sync_calls = 0usize;
            let mut dir_sync_calls = 0usize;
            let mut renames = 0;
            let control = dest_dir.join("control");
            let scratch = dest_dir.join("scratch");
            std::fs::create_dir(&control).unwrap();
            std::fs::write(control.join("child"), b"sentinel").unwrap();
            std::fs::write(&scratch, b"scratch").unwrap();
            let expected = std::fs::rename(scratch, control).unwrap_err();

            let res = merge_bundle_inner(
                &summary.bundle_path,
                Destination::Select {
                    output: Some(&dest_path),
                    force,
                },
                None,
                |manifest, dest| ensure_not_bundle_member(&summary.bundle_path, manifest, dest),
                |p| std::fs::canonicalize(p),
                MergeSyncHooks {
                    sync_tmp: |tmp_file: &File| {
                        tmp_sync_calls += 1;
                        tmp_file.sync_all()
                    },
                    sync_dir: |_: &Path| {
                        dir_sync_calls += 1;
                        Ok(())
                    },
                },
                |tmp, dest| {
                    assert_eq!(tmp.as_os_str(), expected_tmp.as_os_str());
                    assert_eq!(dest.as_os_str(), dest_path.as_os_str());
                    assert_eq!(
                        read_bounded(tmp, 64).unwrap(),
                        b"rename failure skips dir sync"
                    );
                    std::fs::create_dir(dest).unwrap();
                    std::fs::write(dest.join("child"), b"KEEP").unwrap();
                    renames += 1;
                    std::fs::rename(tmp, dest)
                },
                |_| {},
            );

            assert_eq!(renames, 1);
            assert_eq!(tmp_sync_calls, 1);
            assert_eq!(
                dir_sync_calls, 0,
                "dir sync must never run on failed rename"
            );
            let error = res.unwrap_err();
            let ChunkerError::Io(ref native) = error else {
                panic!("{error:?}")
            };
            assert_eq!(native.kind(), expected.kind());
            assert_eq!(native.raw_os_error(), expected.raw_os_error());
            assert_eq!(error.to_string(), format!("I/O error: {expected}"));
            assert!(!expected_tmp.exists());
            assert_eq!(read_bounded(&dest_path.join("child"), 8).unwrap(), b"KEEP");
        }
    }

    #[test]
    fn test_wrapper_cancellation_before_rename_wins_without_calling_dir_sync_and_cleans_tmp() {
        let temp = tempfile::tempdir().unwrap();
        let staging = temp.path().join("staging");
        let bundle_parent = temp.path().join("bundle_parent");
        let dest_dir = temp.path().join("dest");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&bundle_parent).unwrap();
        std::fs::create_dir_all(&dest_dir).unwrap();

        let src_path = staging.join("sample.bin");
        std::fs::write(&src_path, b"cancel before rename skips dir sync").unwrap();
        let summary = split_file(&src_path, &bundle_parent, 1024 * 1024, None, |_| {}).unwrap();

        let dest_path = dest_dir.join("restored.bin");
        let expected_tmp = make_tmp_path(&dest_path);
        let token = Arc::new(AtomicBool::new(false));
        let mut tmp_sync_calls = 0usize;
        let mut dir_sync_calls = 0usize;

        let res = merge_bundle_inner(
            &summary.bundle_path,
            Destination::Select {
                output: Some(&dest_path),
                force: false,
            },
            Some(&token),
            |manifest, dest| ensure_not_bundle_member(&summary.bundle_path, manifest, dest),
            |p| std::fs::canonicalize(p),
            MergeSyncHooks {
                sync_tmp: |tmp_file: &File| {
                    tmp_sync_calls += 1;
                    tmp_file.sync_all()?;
                    token.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                },
                sync_dir: |_: &Path| {
                    dir_sync_calls += 1;
                    Ok(())
                },
            },
            rename_output,
            |_| {},
        );

        assert_eq!(tmp_sync_calls, 1);
        assert_eq!(dir_sync_calls, 0);
        assert!(matches!(res, Err(ChunkerError::Cancelled)), "got {res:?}");
        assert!(!dest_path.exists());
        assert!(!expected_tmp.exists());
    }

    #[test]
    fn test_wrapper_cancellation_set_by_dir_sync_does_not_abort_or_override_error() {
        let temp = tempfile::tempdir().unwrap();
        let staging = temp.path().join("staging");
        let bundle_parent = temp.path().join("bundle_parent");
        let dest_dir = temp.path().join("dest");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&bundle_parent).unwrap();
        std::fs::create_dir_all(&dest_dir).unwrap();

        let payload = b"post-rename cancel token ignored";
        let src_path = staging.join("sample.bin");
        std::fs::write(&src_path, payload).unwrap();
        let summary = split_file(&src_path, &bundle_parent, 1024 * 1024, None, |_| {}).unwrap();

        // 1. Cancellation set inside a succeeding post-rename dir sync still succeeds.
        let dest_ok = dest_dir.join("ok.bin");
        let token_ok = Arc::new(AtomicBool::new(false));
        let mut ok_dir_calls = 0usize;
        let res_ok = merge_bundle_inner(
            &summary.bundle_path,
            Destination::Select {
                output: Some(&dest_ok),
                force: false,
            },
            Some(&token_ok),
            |manifest, dest| ensure_not_bundle_member(&summary.bundle_path, manifest, dest),
            |p| std::fs::canonicalize(p),
            MergeSyncHooks {
                sync_tmp: File::sync_all,
                sync_dir: |_: &Path| {
                    ok_dir_calls += 1;
                    token_ok.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                },
            },
            rename_output,
            |_| {},
        );
        assert_eq!(ok_dir_calls, 1);
        assert_eq!(res_ok.unwrap(), dest_ok);
        assert_eq!(read_bounded(&dest_ok, 4096).unwrap(), payload);

        // 2. Cancellation set inside a failing post-rename dir sync preserves MergeDurabilityUnconfirmed.
        let dest_err = dest_dir.join("err.bin");
        let token_err = Arc::new(AtomicBool::new(false));
        let mut err_dir_calls = 0usize;
        let res_err = merge_bundle_inner(
            &summary.bundle_path,
            Destination::Select {
                output: Some(&dest_err),
                force: false,
            },
            Some(&token_err),
            |manifest, dest| ensure_not_bundle_member(&summary.bundle_path, manifest, dest),
            |p| std::fs::canonicalize(p),
            MergeSyncHooks {
                sync_tmp: File::sync_all,
                sync_dir: |_: &Path| {
                    err_dir_calls += 1;
                    token_err.store(true, std::sync::atomic::Ordering::SeqCst);
                    Err(std::io::Error::other("post-rename failure beats cancel"))
                },
            },
            rename_output,
            |_| {},
        );
        assert_eq!(err_dir_calls, 1);
        assert!(
            matches!(
                res_err,
                Err(ChunkerError::MergeDurabilityUnconfirmed { ref destination, .. })
                if destination == &dest_err
            ),
            "expected MergeDurabilityUnconfirmed to win over post-rename cancel, got {res_err:?}"
        );
        assert_eq!(read_bounded(&dest_err, 4096).unwrap(), payload);
    }

    #[test]
    fn test_dir_sync_pipeline_stages_and_classifier() {
        // Pure classifier against verified kernel UAPI errno numbers:
        // EINVAL=22 (all); EOPNOTSUPP=95 (generic/x86_64/aarch64/powerpc/s390x/riscv64), 122 (mips), 45 (sparc);
        // ENOSYS=38 (generic), 89 (mips), 90 (sparc); EIO=5; ENOSPC=28; EDQUOT=122 (generic).
        assert!(classify_linux_dir_sync_errno(Some(22), 22, 95));
        assert!(classify_linux_dir_sync_errno(Some(95), 22, 95));
        assert!(classify_linux_dir_sync_errno(Some(122), 22, 122));
        assert!(classify_linux_dir_sync_errno(Some(45), 22, 45));
        assert!(!classify_linux_dir_sync_errno(Some(38), 22, 95));
        assert!(!classify_linux_dir_sync_errno(Some(89), 22, 122));
        assert!(!classify_linux_dir_sync_errno(Some(90), 22, 45));
        assert!(!classify_linux_dir_sync_errno(Some(5), 22, 95));
        assert!(!classify_linux_dir_sync_errno(Some(28), 22, 95));
        assert!(!classify_linux_dir_sync_errno(Some(122), 22, 95));
        assert!(!classify_linux_dir_sync_errno(Some(9999), 22, 95));
        assert!(!classify_linux_dir_sync_errno(None, 22, 95));

        let temp = tempfile::tempdir().unwrap();
        let dummy_file = temp.path().join("handle_standin.bin");
        std::fs::write(&dummy_file, b"file").unwrap();

        // Confirmed dir + unsupported sync errors -> Ok(())
        for unsupported_errno in [22, 95] {
            let mut sync_calls = 0usize;
            let res = sync_dir_pipeline(
                temp.path(),
                |_| File::open(&dummy_file),
                |_| Ok(true),
                |_| {
                    sync_calls += 1;
                    Err(std::io::Error::from_raw_os_error(unsupported_errno))
                },
                |err| classify_linux_dir_sync_errno(err.raw_os_error(), 22, 95),
            );
            assert_eq!(sync_calls, 1);
            assert!(res.is_ok(), "errno {unsupported_errno} must succeed");
        }

        // Confirmed dir + EIO (5), ENOSPC (28), EDQUOT (122), ENOSYS (38), unknown -> Err
        for failing_err in [
            std::io::Error::from_raw_os_error(5),
            std::io::Error::from_raw_os_error(28),
            std::io::Error::from_raw_os_error(122),
            std::io::Error::from_raw_os_error(38),
            std::io::Error::other("unknown dir sync failure"),
        ] {
            let expected_msg = failing_err.to_string();
            let mut sync_calls = 0usize;
            let err = sync_dir_pipeline(
                temp.path(),
                |_| File::open(&dummy_file),
                |_| Ok(true),
                |_| {
                    sync_calls += 1;
                    Err(failing_err)
                },
                |err| classify_linux_dir_sync_errno(err.raw_os_error(), 22, 95),
            )
            .expect_err("real or unknown sync failure must propagate");
            assert_eq!(sync_calls, 1);
            assert_eq!(err.to_string(), expected_msg);
        }

        // Open failure with PermissionDenied or fallback-eligible errno (22) must bypass fallback and never sync.
        for open_err in [
            std::io::Error::new(ErrorKind::PermissionDenied, "open denied"),
            std::io::Error::from_raw_os_error(22),
        ] {
            let expected_msg = open_err.to_string();
            let mut confirm_calls = 0usize;
            let mut sync_calls = 0usize;
            let mut classifier_calls = 0usize;
            let err = sync_dir_pipeline(
                temp.path(),
                |_| Err(open_err),
                |_| {
                    confirm_calls += 1;
                    Ok(true)
                },
                |_| {
                    sync_calls += 1;
                    Ok(())
                },
                |_| {
                    classifier_calls += 1;
                    true
                },
            )
            .expect_err("open error must never take unsupported fallback");
            assert_eq!(err.to_string(), expected_msg);
            assert_eq!(confirm_calls, 0);
            assert_eq!(sync_calls, 0);
            assert_eq!(classifier_calls, 0);
        }

        // Metadata failure must bypass fallback and never sync.
        let mut sync_calls = 0usize;
        let mut classifier_calls = 0usize;
        let meta_err = sync_dir_pipeline(
            temp.path(),
            |_| File::open(&dummy_file),
            |_| Err(std::io::Error::from_raw_os_error(22)),
            |_| {
                sync_calls += 1;
                Ok(())
            },
            |_| {
                classifier_calls += 1;
                true
            },
        )
        .expect_err("metadata error must propagate");
        assert_eq!(meta_err.raw_os_error(), Some(22));
        assert_eq!(sync_calls, 0);
        assert_eq!(classifier_calls, 0);

        // Real regular file rejected by directory confirmation with NotADirectory and never synced.
        let mut reg_sync_calls = 0usize;
        let mut reg_classifier_calls = 0usize;
        let not_dir_err = sync_dir_pipeline(
            &dummy_file,
            |p| File::open(p),
            |file| Ok(file.metadata()?.is_dir()),
            |_| {
                reg_sync_calls += 1;
                Ok(())
            },
            |_| {
                reg_classifier_calls += 1;
                true
            },
        )
        .expect_err("regular file must fail directory confirmation");
        assert_eq!(not_dir_err.kind(), ErrorKind::NotADirectory);
        assert_eq!(reg_sync_calls, 0);
        assert_eq!(reg_classifier_calls, 0);
    }

    #[test]
    fn test_wrapper_dir_sync_open_failure_with_einval_returns_merge_durability_unconfirmed() {
        let temp = tempfile::tempdir().unwrap();
        let staging = temp.path().join("staging");
        let bundle_parent = temp.path().join("bundle_parent");
        let dest_dir = temp.path().join("dest");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&bundle_parent).unwrap();
        std::fs::create_dir_all(&dest_dir).unwrap();

        let source_bytes = b"open parent einval bypasses fallback";
        let src_path = staging.join("sample.bin");
        std::fs::write(&src_path, source_bytes).unwrap();
        let summary = split_file(&src_path, &bundle_parent, 1024 * 1024, None, |_| {}).unwrap();

        let dest_path = dest_dir.join("restored.bin");
        let mut confirm_calls = 0usize;
        let mut sync_handle_calls = 0usize;

        let res = merge_bundle_inner(
            &summary.bundle_path,
            Destination::Select {
                output: Some(&dest_path),
                force: false,
            },
            None,
            |manifest, dest| ensure_not_bundle_member(&summary.bundle_path, manifest, dest),
            |p| std::fs::canonicalize(p),
            MergeSyncHooks {
                sync_tmp: File::sync_all,
                sync_dir: |parent: &Path| {
                    sync_dir_pipeline(
                        parent,
                        |_| Err(std::io::Error::from_raw_os_error(22)),
                        |_| {
                            confirm_calls += 1;
                            Ok(true)
                        },
                        |_| {
                            sync_handle_calls += 1;
                            Ok(())
                        },
                        |err| classify_linux_dir_sync_errno(err.raw_os_error(), 22, 95),
                    )
                },
            },
            rename_output,
            |_| {},
        );

        assert_eq!(confirm_calls, 0);
        assert_eq!(
            sync_handle_calls, 0,
            "sync_handle must never run when open_parent fails"
        );
        match res {
            Err(ChunkerError::MergeDurabilityUnconfirmed {
                ref destination,
                ref source,
            }) => {
                assert_eq!(destination, &dest_path);
                assert_eq!(source.raw_os_error(), Some(22));
            }
            other => panic!("expected MergeDurabilityUnconfirmed, got {other:?}"),
        }
        assert_eq!(read_bounded(&dest_path, 4096).unwrap(), source_bytes);
        assert!(!make_tmp_path(&dest_path).exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_linux_dir_sync_real_and_errno_mapping() {
        // Verified Linux kernel UAPI errno numbers:
        // EINVAL=22 (`asm-generic/errno-base.h`), EOPNOTSUPP (`95` on asm-generic targets,
        // `122` on mips, `45` on sparc), ENOSYS (`38` on asm-generic, `89` on mips, `90` on sparc),
        // EIO=5, ENOSPC=28, EDQUOT (`122` on asm-generic, `1133` on mips, `69` on sparc).
        assert!(is_linux_dir_sync_unsupported(
            &std::io::Error::from_raw_os_error(LINUX_EINVAL)
        ));
        assert!(is_linux_dir_sync_unsupported(
            &std::io::Error::from_raw_os_error(LINUX_EOPNOTSUPP)
        ));
        assert!(!is_linux_dir_sync_unsupported(
            &std::io::Error::from_raw_os_error(LINUX_ENOSYS)
        ));
        assert!(!is_linux_dir_sync_unsupported(
            &std::io::Error::from_raw_os_error(5)
        ));
        assert!(!is_linux_dir_sync_unsupported(
            &std::io::Error::from_raw_os_error(28)
        ));
        assert!(!is_linux_dir_sync_unsupported(&std::io::Error::other(
            "non-errno"
        )));

        let temp = tempfile::tempdir().unwrap();
        let regular_file = temp.path().join("regular.bin");
        std::fs::write(&regular_file, b"not a directory").unwrap();

        sync_output_parent_dir(temp.path())
            .expect("real Linux directory sync on tempdir must succeed");

        let file_err = sync_output_parent_dir(&regular_file)
            .expect_err("real Linux directory sync on regular file must fail");
        assert_eq!(file_err.kind(), ErrorKind::NotADirectory);

        // Substituted sync on real opened and confirmed Linux directory handle.
        for code in [LINUX_EINVAL, LINUX_EOPNOTSUPP] {
            sync_linux_parent_dir_with(temp.path(), |_| {
                Err(std::io::Error::from_raw_os_error(code))
            })
            .unwrap_or_else(|e| panic!("expected errno {code} fallback success, got {e}"));
        }
        for code in [LINUX_ENOSYS, 5, 28, LINUX_EDQUOT] {
            let err = sync_linux_parent_dir_with(temp.path(), |_| {
                Err(std::io::Error::from_raw_os_error(code))
            })
            .expect_err("ENOSYS/EIO/ENOSPC/EDQUOT must propagate");
            assert_eq!(err.raw_os_error(), Some(code));
        }
    }

    #[cfg(windows)]
    fn windows_fixture_drive_letter(path: &Path) -> char {
        let canon = std::fs::canonicalize(path).expect("canonicalize Windows fixture path");
        match canon.components().next() {
            Some(std::path::Component::Prefix(prefix)) => match prefix.kind() {
                std::path::Prefix::Disk(drive) | std::path::Prefix::VerbatimDisk(drive) => {
                    drive as char
                }
                other => panic!("fixture {} is not drive-backed: {other:?}", path.display()),
            },
            other => panic!(
                "unexpected canonical prefix for {}: {other:?}",
                path.display()
            ),
        }
    }

    #[cfg(windows)]
    fn snapshot_dir_names(dir: &Path) -> Vec<std::ffi::OsString> {
        let mut entries: Vec<std::ffi::OsString> = std::fs::read_dir(dir)
            .expect("read_dir for snapshot")
            .map(|e| e.expect("dir entry").file_name())
            .collect();
        entries.sort();
        entries
    }

    #[cfg(windows)]
    fn run_self_child_in_dir(
        cwd: &Path,
        exact_test: &str,
        envs: &[(&str, &std::ffi::OsStr)],
    ) -> std::process::Output {
        let exe = std::env::current_exe().expect("locate current test exe");
        let mut cmd = std::process::Command::new(exe);
        cmd.current_dir(cwd)
            .args(["--exact", exact_test, "--nocapture"]);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd.output().expect("spawn child unit test process")
    }

    #[cfg(windows)]
    #[test]
    fn test_windows_drive_relative_canonicalizer_resolves_sibling_and_passes_raw_arg() {
        const TEST_NAME: &str = "merge::tests::test_windows_drive_relative_canonicalizer_resolves_sibling_and_passes_raw_arg";
        const ENV_BUNDLE: &str = "CHUNKER_A101_SIBLING_BUNDLE";
        const ENV_SYNTH_PARENT: &str = "CHUNKER_A101_SIBLING_SYNTH_PARENT";
        const ENV_DRIVE: &str = "CHUNKER_A101_SIBLING_DRIVE";
        const ENV_SUFFIX: &str = "CHUNKER_A101_SIBLING_SUFFIX";

        let payload = b"windows drive-relative wrapper sibling payload";

        if let Some(bundle_os) = std::env::var_os(ENV_BUNDLE) {
            let bundle = PathBuf::from(bundle_os);
            let synth_parent = PathBuf::from(std::env::var_os(ENV_SYNTH_PARENT).unwrap());
            let drive = std::env::var(ENV_DRIVE).unwrap();
            let suffix = std::env::var(ENV_SUFFIX).unwrap();
            let raw_arg = format!("{drive}:{suffix}");
            let synth_canon_bundle = synth_parent.join("synthetic.chunks");
            let pre_bundle = snapshot_dir_names(&bundle);

            let mut calls = 0usize;
            let mut seen_args = Vec::new();
            let mut events = 0usize;
            let returned = merge_bundle_with_canonicalize_for_test(
                Path::new(&raw_arg),
                None,
                false,
                None,
                |p| {
                    calls += 1;
                    seen_args.push(p.as_os_str().to_os_string());
                    Ok(synth_canon_bundle.clone())
                },
                |_| events += 1,
            )
            .unwrap_or_else(|e| panic!("merge `{raw_arg}` failed: {e}"));

            let expected_dest = synth_parent.join("drive_rel_ok.bin");
            assert_eq!(
                calls, 1,
                "canonicalizer must be called once for `{raw_arg}`"
            );
            assert_eq!(seen_args, vec![std::ffi::OsString::from(&raw_arg)]);
            assert!(events > 0);
            assert_eq!(returned, expected_dest);
            assert_eq!(read_bounded(&expected_dest, 4096).unwrap(), payload);
            assert_eq!(snapshot_dir_names(&bundle), pre_bundle);
            return;
        }

        for suffix in ["", "."] {
            let temp = tempfile::tempdir().unwrap();
            let staging = temp.path().join("staging");
            let bundle_parent = temp.path().join("bundle_parent");
            let synth_parent = temp.path().join("synth_parent");
            std::fs::create_dir_all(&staging).unwrap();
            std::fs::create_dir_all(&bundle_parent).unwrap();
            std::fs::create_dir_all(&synth_parent).unwrap();

            let src_path = staging.join("drive_rel_ok.bin");
            std::fs::write(&src_path, payload).unwrap();
            let summary = split_file(&src_path, &bundle_parent, 1024 * 1024, None, |_| {}).unwrap();
            let drive = windows_fixture_drive_letter(&summary.bundle_path);
            let pre_bundle = snapshot_dir_names(&summary.bundle_path);

            let out = run_self_child_in_dir(
                &summary.bundle_path,
                TEST_NAME,
                &[
                    (ENV_BUNDLE, summary.bundle_path.as_os_str()),
                    (ENV_SYNTH_PARENT, synth_parent.as_os_str()),
                    (ENV_DRIVE, std::ffi::OsStr::new(&drive.to_string())),
                    (ENV_SUFFIX, std::ffi::OsStr::new(suffix)),
                ],
            );
            assert!(
                out.status.success(),
                "child failed for suffix `{suffix}`:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(snapshot_dir_names(&summary.bundle_path), pre_bundle);
            assert_eq!(
                read_bounded(&synth_parent.join("drive_rel_ok.bin"), 4096).unwrap(),
                payload
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn test_windows_drive_relative_canonicalize_io_error_propagates() {
        const TEST_NAME: &str =
            "merge::tests::test_windows_drive_relative_canonicalize_io_error_propagates";
        const ENV_BUNDLE: &str = "CHUNKER_A101_IOERR_BUNDLE";
        const ENV_DRIVE: &str = "CHUNKER_A101_IOERR_DRIVE";
        const ENV_SUFFIX: &str = "CHUNKER_A101_IOERR_SUFFIX";

        if let Some(bundle_os) = std::env::var_os(ENV_BUNDLE) {
            let bundle = PathBuf::from(bundle_os);
            let drive = std::env::var(ENV_DRIVE).unwrap();
            let suffix = std::env::var(ENV_SUFFIX).unwrap();
            let raw_arg = format!("{drive}:{suffix}");
            let pre_bundle = snapshot_dir_names(&bundle);

            let mut calls = 0usize;
            let mut seen_args = Vec::new();
            let mut events = 0usize;
            let err = merge_bundle_with_canonicalize_for_test(
                Path::new(&raw_arg),
                None,
                false,
                None,
                |p| {
                    calls += 1;
                    seen_args.push(p.as_os_str().to_os_string());
                    Err(std::io::Error::new(
                        ErrorKind::PermissionDenied,
                        "injected drive-relative canonicalize failure",
                    ))
                },
                |_| events += 1,
            )
            .expect_err("canonicalize I/O failure must propagate");

            assert_eq!(
                calls, 1,
                "canonicalizer must be called once for `{raw_arg}`"
            );
            assert_eq!(seen_args, vec![std::ffi::OsString::from(&raw_arg)]);
            assert_eq!(events, 0);
            match err {
                ChunkerError::Io(ref io_err) => {
                    assert_eq!(io_err.kind(), ErrorKind::PermissionDenied);
                    assert_eq!(
                        io_err.to_string(),
                        "injected drive-relative canonicalize failure"
                    );
                    assert_eq!(
                        err.to_string(),
                        "I/O error: injected drive-relative canonicalize failure"
                    );
                }
                other => panic!("expected ChunkerError::Io, got {other:?}"),
            }
            assert_eq!(snapshot_dir_names(&bundle), pre_bundle);
            return;
        }

        for suffix in ["", "."] {
            let temp = tempfile::tempdir().unwrap();
            let staging = temp.path().join("staging");
            let bundle_parent = temp.path().join("bundle_parent");
            std::fs::create_dir_all(&staging).unwrap();
            std::fs::create_dir_all(&bundle_parent).unwrap();

            let src_path = staging.join("drive_rel_err.bin");
            std::fs::write(&src_path, b"drive relative io error payload").unwrap();
            let summary = split_file(&src_path, &bundle_parent, 1024 * 1024, None, |_| {}).unwrap();
            let drive = windows_fixture_drive_letter(&summary.bundle_path);

            let out = run_self_child_in_dir(
                &summary.bundle_path,
                TEST_NAME,
                &[
                    (ENV_BUNDLE, summary.bundle_path.as_os_str()),
                    (ENV_DRIVE, std::ffi::OsStr::new(&drive.to_string())),
                    (ENV_SUFFIX, std::ffi::OsStr::new(suffix)),
                ],
            );
            assert!(
                out.status.success(),
                "child failed for suffix `{suffix}`:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn test_windows_drive_relative_invalid_manifest_precedes_canonicalize() {
        const TEST_NAME: &str =
            "merge::tests::test_windows_drive_relative_invalid_manifest_precedes_canonicalize";
        const ENV_BUNDLE: &str = "CHUNKER_A101_BADMANIFEST_BUNDLE";
        const ENV_DRIVE: &str = "CHUNKER_A101_BADMANIFEST_DRIVE";
        const ENV_SUFFIX: &str = "CHUNKER_A101_BADMANIFEST_SUFFIX";

        if let Some(bundle_os) = std::env::var_os(ENV_BUNDLE) {
            let bundle = PathBuf::from(bundle_os);
            let drive = std::env::var(ENV_DRIVE).unwrap();
            let suffix = std::env::var(ENV_SUFFIX).unwrap();
            let raw_arg = format!("{drive}:{suffix}");
            let pre_bundle = snapshot_dir_names(&bundle);

            let mut calls = 0usize;
            let mut events = 0usize;
            let err = merge_bundle_with_canonicalize_for_test(
                Path::new(&raw_arg),
                None,
                false,
                None,
                |_| {
                    calls += 1;
                    Err(std::io::Error::new(
                        ErrorKind::PermissionDenied,
                        "canonicalize must not run on invalid manifest",
                    ))
                },
                |_| events += 1,
            )
            .expect_err("invalid manifest must fail before canonicalize");

            assert_eq!(calls, 0);
            assert_eq!(events, 0);
            match err {
                ChunkerError::InvalidManifest(ref msg) => {
                    assert_eq!(msg, "Unsupported version or hash algorithm");
                }
                other => panic!("expected InvalidManifest, got {other:?}"),
            }
            assert_eq!(snapshot_dir_names(&bundle), pre_bundle);
            return;
        }

        for suffix in ["", "."] {
            let temp = tempfile::tempdir().unwrap();
            let bundle = temp.path().join("bad_manifest.chunks");
            std::fs::create_dir_all(&bundle).unwrap();
            let bad_manifest = Manifest {
                version: 99,
                hash_algorithm: "blake3".to_string(),
                original_file: OriginalFileInfo {
                    name: "orig.bin".to_string(),
                    size_bytes: 0,
                    blake3: blake3::hash(b"").to_hex().to_string(),
                },
                chunk_size_bytes: 1024 * 1024,
                total_chunks: 0,
                chunks: Vec::new(),
            };
            std::fs::write(
                bundle.join("manifest.json"),
                serde_json::to_string_pretty(&bad_manifest).unwrap(),
            )
            .unwrap();

            let drive = windows_fixture_drive_letter(&bundle);
            let out = run_self_child_in_dir(
                &bundle,
                TEST_NAME,
                &[
                    (ENV_BUNDLE, bundle.as_os_str()),
                    (ENV_DRIVE, std::ffi::OsStr::new(&drive.to_string())),
                    (ENV_SUFFIX, std::ffi::OsStr::new(suffix)),
                ],
            );
            assert!(
                out.status.success(),
                "child failed for suffix `{suffix}`:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn test_windows_drive_relative_resolved_root_refusal_and_explicit_output_bypass() {
        const TEST_NAME: &str = "merge::tests::test_windows_drive_relative_resolved_root_refusal_and_explicit_output_bypass";
        const ENV_BUNDLE: &str = "CHUNKER_A101_ROOT_BUNDLE";
        const ENV_OUT_DIR: &str = "CHUNKER_A101_ROOT_OUT_DIR";
        const ENV_DRIVE: &str = "CHUNKER_A101_ROOT_DRIVE";
        const ENV_SUFFIX: &str = "CHUNKER_A101_ROOT_SUFFIX";

        let payload = b"drive-relative root refusal and explicit output bypass payload";

        if let Some(bundle_os) = std::env::var_os(ENV_BUNDLE) {
            let bundle = PathBuf::from(bundle_os);
            let out_dir = PathBuf::from(std::env::var_os(ENV_OUT_DIR).unwrap());
            let drive = std::env::var(ENV_DRIVE).unwrap();
            let suffix = std::env::var(ENV_SUFFIX).unwrap();
            let raw_arg = format!("{drive}:{suffix}");
            let synthetic_root = PathBuf::from(format!(r"\\?\{drive}:\"));
            let pre_bundle = snapshot_dir_names(&bundle);
            let pre_out_dir = snapshot_dir_names(&out_dir);

            // 1. Omitted output with root-returning canonicalizer refuses with original spelling.
            let mut root_calls = 0usize;
            let mut seen_args = Vec::new();
            let mut root_events = 0usize;
            let root_err = merge_bundle_with_canonicalize_for_test(
                Path::new(&raw_arg),
                None,
                false,
                None,
                |p| {
                    root_calls += 1;
                    seen_args.push(p.as_os_str().to_os_string());
                    Ok(synthetic_root.clone())
                },
                |_| root_events += 1,
            )
            .expect_err("resolved root without parent must fail");

            assert_eq!(
                root_calls, 1,
                "canonicalizer must be called once for `{raw_arg}`"
            );
            assert_eq!(seen_args, vec![std::ffi::OsString::from(&raw_arg)]);
            assert_eq!(root_events, 0);
            let expected_inner = format!(
                "Cannot determine default output directory beside root bundle path: {raw_arg}. Specify --output."
            );
            let expected_outer = format!("Invalid argument: {expected_inner}");
            match root_err {
                ChunkerError::InvalidArgument(ref msg) => {
                    assert_eq!(msg, &expected_inner);
                    assert_eq!(root_err.to_string(), expected_outer);
                }
                other => panic!("expected InvalidArgument, got {other:?}"),
            }
            assert_eq!(snapshot_dir_names(&bundle), pre_bundle);
            assert_eq!(snapshot_dir_names(&out_dir), pre_out_dir);

            // 2. Explicit output bypasses the root-returning canonicalizer completely.
            let explicit_dest = out_dir.join("explicit_restored.bin");
            let mut bypass_calls = 0usize;
            let merged = merge_bundle_with_canonicalize_for_test(
                Path::new(&raw_arg),
                Some(&explicit_dest),
                false,
                None,
                |_| {
                    bypass_calls += 1;
                    Ok(synthetic_root.clone())
                },
                |_| {},
            )
            .expect("explicit output must bypass omitted-output canonicalizer");

            assert_eq!(bypass_calls, 0);
            assert_eq!(merged, explicit_dest);
            assert_eq!(read_bounded(&explicit_dest, 4096).unwrap(), payload);
            assert_eq!(snapshot_dir_names(&bundle), pre_bundle);
            return;
        }

        for suffix in ["", "."] {
            let temp = tempfile::tempdir().unwrap();
            let staging = temp.path().join("staging");
            let bundle_parent = temp.path().join("bundle_parent");
            let out_dir = temp.path().join("explicit_out");
            std::fs::create_dir_all(&staging).unwrap();
            std::fs::create_dir_all(&bundle_parent).unwrap();
            std::fs::create_dir_all(&out_dir).unwrap();

            let src_path = staging.join("root_bypass.bin");
            std::fs::write(&src_path, payload).unwrap();
            let summary = split_file(&src_path, &bundle_parent, 1024 * 1024, None, |_| {}).unwrap();
            let drive = windows_fixture_drive_letter(&summary.bundle_path);
            let pre_bundle = snapshot_dir_names(&summary.bundle_path);

            let out = run_self_child_in_dir(
                &summary.bundle_path,
                TEST_NAME,
                &[
                    (ENV_BUNDLE, summary.bundle_path.as_os_str()),
                    (ENV_OUT_DIR, out_dir.as_os_str()),
                    (ENV_DRIVE, std::ffi::OsStr::new(&drive.to_string())),
                    (ENV_SUFFIX, std::ffi::OsStr::new(suffix)),
                ],
            );
            assert!(
                out.status.success(),
                "child failed for suffix `{suffix}`:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(snapshot_dir_names(&summary.bundle_path), pre_bundle);
            assert_eq!(
                read_bounded(&out_dir.join("explicit_restored.bin"), 4096).unwrap(),
                payload
            );
        }
    }
}
