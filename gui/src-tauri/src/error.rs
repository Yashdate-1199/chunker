use chunker_core::ChunkerError;
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GuiError {
    pub code: String,
    pub message: String,
    pub path: Option<String>,
}

impl GuiError {
    pub fn job_in_progress() -> Self {
        Self {
            code: "JobInProgress".to_string(),
            message: "Another operation is already in progress.".to_string(),
            path: None,
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn worker_failed() -> Self {
        Self {
            code: "WorkerFailed".to_string(),
            message: "The operation could not finish because the background worker failed."
                .to_string(),
            path: None,
        }
    }

    pub fn cancelled() -> Self {
        Self {
            code: "Cancelled".to_string(),
            message: "Operation cancelled.".to_string(),
            path: None,
        }
    }

    pub(crate) fn from_merge_selection(err: ChunkerError) -> Self {
        let ChunkerError::DestinationAlreadyExists(destination) = err else {
            return Self::from_core(err);
        };
        let path = chunker_core::merge::merge_confirmation_path(&destination);
        let message = match &path {
            Some(name) => format!("File already exists: {name}"),
            None => format!("File already exists: {}", destination.display()),
        };
        Self {
            code: "DestinationAlreadyExists".into(),
            message,
            path,
        }
    }

    pub fn from_core(err: ChunkerError) -> Self {
        match err {
            ChunkerError::InvalidArgument(msg) => Self {
                code: "InvalidArgument".to_string(),
                message: format!("Invalid input: {msg}"),
                path: None,
            },
            ChunkerError::Io(io_err) => Self {
                code: "Io".to_string(),
                message: format!("File system error: {io_err}"),
                path: None,
            },
            ChunkerError::Manifest(json_err) => Self {
                code: "Manifest".to_string(),
                message: format!("Could not read manifest.json: {json_err}"),
                path: None,
            },
            ChunkerError::InvalidManifest(msg) => Self {
                code: "InvalidManifest".to_string(),
                message: format!("Bundle manifest is invalid: {msg}"),
                path: None,
            },
            ChunkerError::HashMismatch { file, .. } => Self {
                code: "HashMismatch".to_string(),
                message: format!(
                    "Integrity check failed for {file}: file data does not match expected BLAKE3 hash."
                ),
                path: None,
            },
            ChunkerError::SizeMismatch {
                file,
                expected,
                actual,
            } => Self {
                code: "SizeMismatch".to_string(),
                message: format!(
                    "Size mismatch for {file}: expected {expected} bytes, found {actual} bytes."
                ),
                path: None,
            },
            ChunkerError::DestinationAlreadyExists(dest_path) => Self {
                code: "DestinationAlreadyExists".to_string(),
                message: format!("File already exists: {}", dest_path.display()),
                path: dest_path.to_str().map(str::to_owned),
            },
            ChunkerError::MergeDurabilityUnconfirmed {
                destination,
                source,
            } => Self {
                code: "MergeDurabilityUnconfirmed".to_string(),
                message: format!(
                    "Merged, but couldn't confirm it's safely on disk. Output: {}. Directory sync error: {source}.",
                    destination.display()
                ),
                path: destination.to_str().map(str::to_owned),
            },
            ChunkerError::InsufficientSpace {
                required,
                available,
                target,
            } => Self {
                code: "InsufficientSpace".to_string(),
                message: format!(
                    "Not enough free disk space at {}: need {required} bytes, only {available} bytes available.",
                    target.display()
                ),
                path: None,
            },
            ChunkerError::InvalidFilename(name) => Self {
                code: "InvalidFilename".to_string(),
                message: format!(
                    "Unsafe or unsupported filename for cross-platform bundles: {name}"
                ),
                path: None,
            },
            ChunkerError::Cancelled => Self::cancelled(),
        }
    }
}

impl From<ChunkerError> for GuiError {
    fn from(err: ChunkerError) -> Self {
        Self::from_core(err)
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::PathBuf;

    use chunker_core::ChunkerError;

    use super::GuiError;

    #[test]
    fn share_root_selection_has_no_retry_path() {
        let error = GuiError::from_merge_selection(ChunkerError::InvalidArgument(
            r"Cannot determine default output directory beside root bundle path: \\?\UnC\example\share. Specify --output.".into(),
        ));
        assert_eq!(
            serde_json::to_value(error).unwrap(),
            serde_json::json!({
                "code": "InvalidArgument",
                "message": r"Invalid input: Cannot determine default output directory beside root bundle path: \\?\UnC\example\share. Specify --output.",
                "path": null
            })
        );
    }

    #[test]
    fn maps_all_eleven_core_variants_and_gui_lifecycle_errors() {
        let arg = GuiError::from(ChunkerError::InvalidArgument(
            "chunk size must be at least 1 MiB".to_string(),
        ));
        assert_eq!(arg.code, "InvalidArgument");
        assert_eq!(
            arg.message,
            "Invalid input: chunk size must be at least 1 MiB"
        );
        assert_eq!(arg.path, None);

        let io_err = GuiError::from(ChunkerError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            "missing input",
        )));
        assert_eq!(io_err.code, "Io");
        assert_eq!(
            io_err.message,
            format!(
                "File system error: {}",
                io::Error::new(io::ErrorKind::NotFound, "missing input")
            )
        );
        assert_eq!(io_err.path, None);

        let json_err = serde_json::from_str::<serde_json::Value>("{").unwrap_err();
        let expected_json_msg = format!("Could not read manifest.json: {json_err}");
        let manifest_err = GuiError::from(ChunkerError::Manifest(json_err));
        assert_eq!(manifest_err.code, "Manifest");
        assert_eq!(manifest_err.message, expected_json_msg);
        assert_eq!(manifest_err.path, None);

        let invalid_manifest =
            GuiError::from(ChunkerError::InvalidManifest("bad chunk count".to_string()));
        assert_eq!(invalid_manifest.code, "InvalidManifest");
        assert_eq!(
            invalid_manifest.message,
            "Bundle manifest is invalid: bad chunk count"
        );
        assert_eq!(invalid_manifest.path, None);

        let hash_err = GuiError::from(ChunkerError::HashMismatch {
            file: "part-0001.chk".to_string(),
            expected: "aa".repeat(32),
            actual: "bb".repeat(32),
        });
        assert_eq!(hash_err.code, "HashMismatch");
        assert_eq!(
            hash_err.message,
            "Integrity check failed for part-0001.chk: file data does not match expected BLAKE3 hash."
        );
        assert_eq!(hash_err.path, None);

        let size_err = GuiError::from(ChunkerError::SizeMismatch {
            file: "part-0002.chk".to_string(),
            expected: 2048,
            actual: 1024,
        });
        assert_eq!(size_err.code, "SizeMismatch");
        assert_eq!(
            size_err.message,
            "Size mismatch for part-0002.chk: expected 2048 bytes, found 1024 bytes."
        );
        assert_eq!(size_err.path, None);

        let existing_dest = PathBuf::from("resolved/output.bin");
        let exists_err = GuiError::from(ChunkerError::DestinationAlreadyExists(
            existing_dest.clone(),
        ));
        assert_eq!(exists_err.code, "DestinationAlreadyExists");
        assert_eq!(
            exists_err.message,
            format!("File already exists: {}", existing_dest.display())
        );
        assert_eq!(exists_err.path.as_deref(), Some("resolved/output.bin"));

        let durability_dest = PathBuf::from("resolved/durability.bin");
        let durability_err = GuiError::from(ChunkerError::MergeDurabilityUnconfirmed {
            destination: durability_dest.clone(),
            source: io::Error::other("simulated dir sync error"),
        });
        assert_eq!(durability_err.code, "MergeDurabilityUnconfirmed");
        assert_eq!(
            durability_err.message,
            format!(
                "Merged, but couldn't confirm it's safely on disk. Output: {}. Directory sync error: simulated dir sync error.",
                durability_dest.display()
            )
        );
        assert_eq!(
            durability_err.path.as_deref(),
            Some("resolved/durability.bin")
        );

        let space_target = PathBuf::from("bundle/out");
        let space_err = GuiError::from(ChunkerError::InsufficientSpace {
            required: 4096,
            available: 1024,
            target: space_target.clone(),
        });
        assert_eq!(space_err.code, "InsufficientSpace");
        assert_eq!(
            space_err.message,
            format!(
                "Not enough free disk space at {}: need 4096 bytes, only 1024 bytes available.",
                space_target.display()
            )
        );
        assert_eq!(space_err.path, None);

        let bad_name = GuiError::from(ChunkerError::InvalidFilename("CON".to_string()));
        assert_eq!(bad_name.code, "InvalidFilename");
        assert_eq!(
            bad_name.message,
            "Unsafe or unsupported filename for cross-platform bundles: CON"
        );
        assert_eq!(bad_name.path, None);

        let cancelled = GuiError::from(ChunkerError::Cancelled);
        assert_eq!(cancelled.code, "Cancelled");
        assert_eq!(cancelled.message, "Operation cancelled.");
        assert_eq!(cancelled.path, None);

        let in_progress = GuiError::job_in_progress();
        assert_eq!(in_progress.code, "JobInProgress");
        assert_eq!(
            in_progress.message,
            "Another operation is already in progress."
        );
        assert_eq!(in_progress.path, None);

        let worker_failed = GuiError::worker_failed();
        assert_eq!(worker_failed.code, "WorkerFailed");
        assert_eq!(
            worker_failed.message,
            "The operation could not finish because the background worker failed."
        );
        assert_eq!(worker_failed.path, None);

        let serialized = serde_json::to_value(&exists_err).expect("GuiError must serialize");
        assert_eq!(serialized["code"], "DestinationAlreadyExists");
        assert_eq!(serialized["path"], "resolved/output.bin");

        let serialized_durability =
            serde_json::to_value(&durability_err).expect("GuiError durability must serialize");
        assert_eq!(serialized_durability["code"], "MergeDurabilityUnconfirmed");
        assert_eq!(serialized_durability["path"], "resolved/durability.bin");
    }

    #[cfg(windows)]
    #[test]
    fn merge_selection_withholds_ineligible_windows_retry_paths() {
        // Simulate collisions: never probe a device, volume or network share.
        for original in [
            "//?/GLOBALROOT/Device/file",
            r"\\?\UNC/\share\file",
            r"\\?\GLOBALROOT\Device\file",
            r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdeG}\file",
            r"C:\out\file.",
        ] {
            let error = GuiError::from_merge_selection(ChunkerError::DestinationAlreadyExists(
                original.into(),
            ));
            assert_eq!(error.code, "DestinationAlreadyExists");
            assert_eq!(error.message, format!("File already exists: {original}"));
            assert_eq!(error.path, None, "{original}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn merge_selection_keeps_exact_windows_volume_and_share_filenames() {
        for original in [
            r"\\?\vOlUmE{01234567-89aB-cDeF-0123-456789abcdef}\my  report.bin",
            r"\\?\uNc\Server\Share\my  report.bin",
        ] {
            let error = GuiError::from_merge_selection(ChunkerError::DestinationAlreadyExists(
                original.into(),
            ));
            assert_eq!(error.code, "DestinationAlreadyExists");
            assert_eq!(error.message, format!("File already exists: {original}"));
            assert_eq!(error.path.as_deref(), Some(original));
        }
    }

    #[test]
    fn non_utf8_paths_omit_path_and_keep_display_message() {
        #[cfg(windows)]
        let non_utf8: PathBuf = {
            use std::ffi::OsString;
            use std::os::windows::ffi::OsStringExt;
            PathBuf::from(OsString::from_wide(&[b'b' as u16, b'a' as u16, 0xD800]))
        };
        #[cfg(unix)]
        let non_utf8: PathBuf = {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt;
            PathBuf::from(OsString::from_vec(vec![b'b', b'a', 0xff]))
        };

        let mapped = GuiError::from(ChunkerError::DestinationAlreadyExists(non_utf8.clone()));
        assert_eq!(
            GuiError::from_merge_selection(ChunkerError::DestinationAlreadyExists(
                non_utf8.clone()
            )),
            mapped
        );
        assert_eq!(mapped.code, "DestinationAlreadyExists");
        assert_eq!(
            mapped.message,
            format!("File already exists: {}", non_utf8.display())
        );
        assert_eq!(mapped.path, None);

        let mapped_durability = GuiError::from(ChunkerError::MergeDurabilityUnconfirmed {
            destination: non_utf8.clone(),
            source: io::Error::other("sync fail"),
        });
        assert_eq!(mapped_durability.code, "MergeDurabilityUnconfirmed");
        assert_eq!(
            mapped_durability.message,
            format!(
                "Merged, but couldn't confirm it's safely on disk. Output: {}. Directory sync error: sync fail.",
                non_utf8.display()
            )
        );
        assert_eq!(mapped_durability.path, None);
    }
}
