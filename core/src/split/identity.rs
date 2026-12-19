#[cfg(any(unix, windows))]
use super::linked;
use std::fs::File;
use std::io;
use std::path::Path;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct FileId {
    volume: u64,
    number: u128,
}

const UNKNOWN: &str = "Cannot establish Split file identity";

#[cfg(any(unix, windows, test))]
fn checked(volume: u64, number: u128) -> io::Result<FileId> {
    if number == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, UNKNOWN));
    }
    Ok(FileId { volume, number })
}

#[cfg(any(unix, windows))]
fn require_ordinary(is_file: bool, linked: bool) -> io::Result<()> {
    if !is_file || linked {
        return Err(io::Error::new(io::ErrorKind::InvalidData, UNKNOWN));
    }
    Ok(())
}

#[cfg(unix)]
fn unix_id(meta: &std::fs::Metadata) -> io::Result<FileId> {
    use std::os::unix::fs::MetadataExt;
    checked(meta.dev(), u128::from(meta.ino()))
}

#[cfg(unix)]
pub(super) fn source(file: &File) -> io::Result<FileId> {
    unix_id(&file.metadata()?)
}

#[cfg(unix)]
pub(super) fn member(path: &Path) -> io::Result<FileId> {
    let meta = std::fs::symlink_metadata(path)?;
    require_ordinary(meta.is_file(), linked(&meta))?;
    unix_id(&meta)
}

#[cfg(windows)]
pub(super) use windows::{member, source};

#[cfg(windows)]
mod windows {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::{AsRawHandle, RawHandle};

    #[repr(C)]
    #[derive(Default)]
    struct FileIdInfo {
        volume: u64,
        identifier: [u8; 16],
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandleEx(
            handle: RawHandle,
            class: i32,
            buffer: *mut FileIdInfo,
            size: u32,
        ) -> i32;
    }

    fn query(file: &File, output: &mut [FileIdInfo]) -> io::Result<()> {
        const FILE_ID_INFO: i32 = 18;
        // SAFETY: the borrowed File keeps its handle live. The writable slice
        // supplies the stated byte count and C layout for FILE_ID_INFO. The
        // synchronous call retains no pointer. Only consume output on success.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FILE_ID_INFO,
                output.as_mut_ptr(),
                std::mem::size_of_val(output) as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(in crate::split) fn source(file: &File) -> io::Result<FileId> {
        let mut info = FileIdInfo::default();
        query(file, std::slice::from_mut(&mut info))?;
        decode(info)
    }

    fn decode(info: FileIdInfo) -> io::Result<FileId> {
        checked(info.volume, u128::from_le_bytes(info.identifier))
    }

    pub(in crate::split) fn member(path: &Path) -> io::Result<FileId> {
        const FILE_READ_ATTRIBUTES: u32 = 0x80;
        const SHARE_READ_WRITE_DELETE: u32 = 1 | 2 | 4;
        const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        let file = File::options()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(SHARE_READ_WRITE_DELETE)
            .custom_flags(OPEN_REPARSE_POINT)
            .open(path)?;
        let meta = file.metadata()?;
        require_ordinary(meta.is_file(), linked(&meta))?;
        source(&file)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn native_error(actual: io::Error, expected: io::Error) {
            use std::io::Write;
            writeln!(io::stderr(), "Native identity error: {actual:?}").unwrap();
            assert!(expected.raw_os_error().is_some());
            assert_eq!(actual.kind(), expected.kind());
            assert_eq!(actual.raw_os_error(), expected.raw_os_error());
            assert_eq!(actual.to_string(), expected.to_string());
            let error = crate::ChunkerError::from(actual);
            assert_eq!(error.to_string(), format!("I/O error: {expected}"));
            assert!(matches!(error, crate::ChunkerError::Io(_)));
        }

        #[test]
        fn metadata_open_preserves_native_failure() {
            let tmp = tempfile::tempdir().unwrap();
            let absent = tmp.path().join("absent");
            for path in [absent.as_path(), tmp.path()] {
                let control = File::options()
                    .access_mode(0x80)
                    .share_mode(7)
                    .custom_flags(0x0020_0000)
                    .open(path);
                let actual = member(path).unwrap_err();
                match control {
                    Err(expected) => native_error(actual, expected),
                    Ok(handle) => {
                        assert!(handle.metadata().unwrap().is_dir());
                        assert_eq!(actual.kind(), io::ErrorKind::InvalidData);
                        assert_eq!(actual.to_string(), "Cannot establish Split file identity");
                    }
                }
            }
        }

        #[test]
        fn query_preserves_native_failure() {
            let file = tempfile::tempfile().unwrap();
            let mut storage = [FileIdInfo::default()];
            // SAFETY: independent native control with a live handle and real
            // storage but a deliberately insufficient advertised byte count.
            let ok = unsafe {
                GetFileInformationByHandleEx(file.as_raw_handle(), 18, storage.as_mut_ptr(), 0)
            };
            let expected = io::Error::last_os_error();
            assert_eq!(ok, 0);
            native_error(query(&file, &mut storage[..0]).unwrap_err(), expected);
        }

        #[test]
        fn file_like_reparse_point_is_invalid() {
            let attributes = 0x420;
            let err =
                require_ordinary(true, crate::fs_utils::is_reparse_point(attributes)).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(err.raw_os_error(), None);
            assert_eq!(err.to_string(), "Cannot establish Split file identity");
            assert_eq!(
                crate::ChunkerError::from(err).to_string(),
                "I/O error: Cannot establish Split file identity"
            );
        }

        #[test]
        fn full_windows_identifier() {
            let id = |high| {
                let mut identifier = [0; 16];
                identifier[0] = 9;
                identifier[15] = high;
                decode(FileIdInfo {
                    volume: 1,
                    identifier,
                })
                .unwrap()
            };
            assert_eq!(std::mem::size_of::<FileIdInfo>(), 24);
            assert_eq!(id(1), id(1));
            assert_ne!(id(1), id(2));
            let err = decode(FileIdInfo::default()).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(err.to_string(), "Cannot establish Split file identity");
        }
    }
}

#[cfg(not(any(unix, windows)))]
pub(super) fn source(_: &File) -> io::Result<FileId> {
    Err(io::Error::new(io::ErrorKind::Unsupported, UNKNOWN))
}

#[cfg(not(any(unix, windows)))]
pub(super) fn member(_: &Path) -> io::Result<FileId> {
    Err(io::Error::new(io::ErrorKind::Unsupported, UNKNOWN))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_and_file_numbers_both_matter() {
        assert_eq!(checked(1, 42).unwrap(), checked(1, 42).unwrap());
        assert_ne!(checked(1, 42).unwrap(), checked(2, 42).unwrap());
        assert_ne!(checked(1, 42).unwrap(), checked(1, 43).unwrap());
        let err = checked(7, 0).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), "Cannot establish Split file identity");
        assert_eq!(
            crate::ChunkerError::from(err).to_string(),
            "I/O error: Cannot establish Split file identity"
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn successful_metadata_rejects_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let meta = tmp.path().symlink_metadata().unwrap();
        let err = require_ordinary(meta.is_file(), meta.is_symlink()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.raw_os_error(), None);
        assert_eq!(err.to_string(), "Cannot establish Split file identity");
        assert_eq!(
            crate::ChunkerError::from(err).to_string(),
            "I/O error: Cannot establish Split file identity"
        );
    }
}
