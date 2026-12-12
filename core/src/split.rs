use std::fs::{File, Metadata};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::error::ChunkerError;
use crate::fs_utils::{check_free_space, clean_orphan_chunks, clean_stale_tmp_files};
use crate::guard::TmpFileGuard;
use crate::manifest::{
    ChunkInfo, MAX_MANIFEST_BYTES, Manifest, OriginalFileInfo, canonical_chunk_filename,
    predict_manifest_json_size_with_limit, save_manifest_atomic_with_limit,
};
use crate::progress::{OperationKind, ProgressEvent};
use crate::security::{extract_filename, make_tmp_path, validate_plain_filename};
use crate::stream::{is_cancelled, read_retrying_unstable};
use crate::{BUFFER_SIZE, MIN_CHUNK_SIZE};

/// Reads until `buf` is completely filled or EOF is reached, retrying on `ErrorKind::Interrupted`.
/// Returns the total number of bytes read.
fn read_full<R: Read + ?Sized>(reader: &mut R, mut buf: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0;
    while !buf.is_empty() {
        match read_retrying_unstable(reader, buf) {
            Ok(0) => break,
            Ok(n) => {
                total += n;
                buf = &mut buf[n..];
            }
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

/// Summary of a file split operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitSummary {
    pub bundle_path: PathBuf,
    pub reused_chunks: usize,
}

/// Splits an input file into fixed-size chunks and creates a verified manifest in `<output_dir>/<filename>.chunks/`.
pub fn split_file<F>(
    input_path: &Path,
    output_dir: &Path,
    chunk_size: u64,
    cancel_token: Option<&Arc<AtomicBool>>,
    on_progress: F,
) -> Result<SplitSummary, ChunkerError>
where
    F: FnMut(ProgressEvent),
{
    split_file_with_io(
        input_path,
        output_dir,
        chunk_size,
        cancel_token,
        on_progress,
        |path| File::open(path),
        File::metadata,
    )
}

fn split_file_with_io(
    input_path: &Path,
    output_dir: &Path,
    chunk_size: u64,
    cancel_token: Option<&Arc<AtomicBool>>,
    on_progress: impl FnMut(ProgressEvent),
    open: impl FnOnce(&Path) -> std::io::Result<File>,
    inspect: impl FnOnce(&File) -> std::io::Result<Metadata>,
) -> Result<SplitSummary, ChunkerError> {
    if chunk_size < MIN_CHUNK_SIZE {
        return Err(ChunkerError::InvalidArgument(format!(
            "chunk size {chunk_size} is below MIN_CHUNK_SIZE ({MIN_CHUNK_SIZE})"
        )));
    }

    let original_filename = extract_filename(input_path)?;
    if is_cancelled(cancel_token) {
        return Err(ChunkerError::Cancelled);
    }

    let not_regular = || {
        ChunkerError::InvalidArgument(format!(
            "Split input must be a regular file: {}",
            input_path.display()
        ))
    };
    if !std::fs::metadata(input_path)?.is_file() {
        return Err(not_regular());
    }

    // The opened file can differ from the path target we just checked.
    let mut file = open(input_path)?;
    let metadata = inspect(&file)?;
    if !metadata.is_file() {
        return Err(not_regular());
    }

    split_with_reader_unstable(
        &mut file,
        &original_filename,
        metadata.len(),
        chunk_size,
        BUFFER_SIZE,
        output_dir,
        cancel_token,
        on_progress,
    )
}

/// Non-stable integration-test seam for file splitting.
///
/// Accepts a generic `Read + Seek` reader, original filename, expected size, chunk and buffer sizes,
/// output directory, cancellation token, and progress callback.
#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub fn split_with_reader_unstable<R: Read + Seek, F>(
    reader: &mut R,
    original_filename: &str,
    expected_size: u64,
    chunk_size: u64,
    buffer_size: usize,
    output_dir: &Path,
    cancel_token: Option<&Arc<AtomicBool>>,
    on_progress: F,
) -> Result<SplitSummary, ChunkerError>
where
    F: FnMut(ProgressEvent),
{
    split_with_reader_and_limit(
        reader,
        original_filename,
        expected_size,
        chunk_size,
        buffer_size,
        output_dir,
        cancel_token,
        on_progress,
        MAX_MANIFEST_BYTES,
        clean_orphan_chunks,
    )
}

#[allow(clippy::too_many_arguments)]
fn split_with_reader_and_limit<R: Read + Seek, F>(
    reader: &mut R,
    original_filename: &str,
    expected_size: u64,
    chunk_size: u64,
    buffer_size: usize,
    output_dir: &Path,
    cancel_token: Option<&Arc<AtomicBool>>,
    mut on_progress: F,
    manifest_limit: u64,
    clean_empty_orphans: impl FnOnce(&Path, usize) -> Result<(), ChunkerError>,
) -> Result<SplitSummary, ChunkerError>
where
    F: FnMut(ProgressEvent),
{
    validate_plain_filename(original_filename)?;

    if chunk_size == 0 {
        return Err(ChunkerError::InvalidArgument(
            "chunk_size must be positive".into(),
        ));
    }
    if buffer_size == 0 {
        return Err(ChunkerError::InvalidArgument(
            "buffer_size must be positive".into(),
        ));
    }

    if is_cancelled(cancel_token) {
        return Err(ChunkerError::Cancelled);
    }

    predict_manifest_json_size_with_limit(
        original_filename,
        expected_size,
        chunk_size,
        manifest_limit,
    )?;

    let bundle_dir = output_dir.join(format!("{}.chunks", original_filename));
    std::fs::create_dir_all(&bundle_dir)?;

    let old_manifest = bundle_dir.join("manifest.json");
    match std::fs::remove_file(&old_manifest) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(ChunkerError::Io(e)),
    }
    clean_stale_tmp_files(&bundle_dir)?;

    if expected_size == 0 {
        check_free_space(&bundle_dir, 0, 0, 1024 * 1024)?;

        // Probe for growth: a zero-expected source must have no bytes.
        let mut probe = [0u8; 1];
        match read_retrying_unstable(reader, &mut probe) {
            Ok(0) => {}
            Ok(_) => {
                return Err(ChunkerError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "Input file grew during split: expected {expected_size} bytes, but read more"
                    ),
                )));
            }
            Err(e) => return Err(ChunkerError::Io(e)),
        }

        if is_cancelled(cancel_token) {
            return Err(ChunkerError::Cancelled);
        }

        clean_empty_orphans(&bundle_dir, 0)?;

        let manifest = Manifest {
            version: 1,
            hash_algorithm: "blake3".into(),
            original_file: OriginalFileInfo {
                name: original_filename.to_string(),
                size_bytes: 0,
                blake3: blake3::hash(b"").to_hex().to_string(),
            },
            chunk_size_bytes: chunk_size,
            total_chunks: 0,
            chunks: Vec::new(),
        };

        if is_cancelled(cancel_token) {
            return Err(ChunkerError::Cancelled);
        }

        save_manifest_atomic_with_limit(&bundle_dir, &manifest, manifest_limit)?;

        return Ok(SplitSummary {
            bundle_path: bundle_dir,
            reused_chunks: 0,
        });
    }

    let total_chunks_u64 = expected_size.div_ceil(chunk_size);
    let total_chunks = usize::try_from(total_chunks_u64)
        .map_err(|_| ChunkerError::InvalidArgument("Total chunks exceeds usize capacity".into()))?;

    // ── Resume phase: verify candidate chunks against source bytes ───────────
    let mut resume_chunk_index = 0usize;
    let mut recorded_chunks: Vec<ChunkInfo> = Vec::with_capacity(total_chunks);
    let mut master_hasher = blake3::Hasher::new();
    let mut total_bytes_read = 0u64;

    let mut candidate_buffer_source = vec![0u8; buffer_size];
    let mut candidate_buffer_chunk = vec![0u8; buffer_size];

    while resume_chunk_index < total_chunks {
        if is_cancelled(cancel_token) {
            return Err(ChunkerError::Cancelled);
        }

        let chunk_filename = canonical_chunk_filename(resume_chunk_index);
        let chunk_path = bundle_dir.join(&chunk_filename);

        if !chunk_path.is_file() {
            break;
        }

        let expected_this_chunk = if resume_chunk_index == total_chunks - 1 {
            let rem = expected_size % chunk_size;
            if rem == 0 { chunk_size } else { rem }
        } else {
            chunk_size
        };

        let meta = chunk_path.metadata()?;
        if meta.len() != expected_this_chunk {
            break;
        }

        // Checkpoint master hasher and reader position only after size check passes
        let checkpoint_hasher = master_hasher.clone();
        let checkpoint_pos = reader.stream_position()?;

        let mut chunk_file = File::open(&chunk_path)?;
        let mut chunk_hasher = blake3::Hasher::new();
        let mut chunk_bytes_verified = 0u64;
        let mut mismatch = false;

        while chunk_bytes_verified < expected_this_chunk {
            let to_read =
                (expected_this_chunk - chunk_bytes_verified).min(buffer_size as u64) as usize;

            let source_n = match read_full(reader, &mut candidate_buffer_source[..to_read]) {
                Ok(n) => n,
                Err(e) => {
                    drop(chunk_file);
                    return Err(ChunkerError::Io(e));
                }
            };

            let chunk_n = match read_full(&mut chunk_file, &mut candidate_buffer_chunk[..to_read]) {
                Ok(n) => n,
                Err(e) => {
                    drop(chunk_file);
                    return Err(ChunkerError::Io(e));
                }
            };

            if is_cancelled(cancel_token) {
                drop(chunk_file);
                return Err(ChunkerError::Cancelled);
            }

            if source_n == 0
                || source_n != chunk_n
                || candidate_buffer_source[..source_n] != candidate_buffer_chunk[..chunk_n]
            {
                mismatch = true;
                break;
            }

            master_hasher.update(&candidate_buffer_source[..source_n]);
            chunk_hasher.update(&candidate_buffer_chunk[..chunk_n]);
            chunk_bytes_verified += source_n as u64;
        }

        // Drop chunk_file handle before early cleanup or writing (Windows file locking)
        drop(chunk_file);

        if mismatch || chunk_bytes_verified != expected_this_chunk {
            // Rollback master hasher and reader position
            master_hasher = checkpoint_hasher;
            reader.seek(std::io::SeekFrom::Start(checkpoint_pos))?;
            break;
        }

        let chunk_hash = chunk_hasher.finalize().to_hex().to_string();
        recorded_chunks.push(ChunkInfo {
            index: resume_chunk_index,
            file_name: chunk_filename,
            size_bytes: expected_this_chunk,
            blake3: chunk_hash,
        });

        total_bytes_read += expected_this_chunk;

        on_progress(ProgressEvent {
            operation: OperationKind::Split,
            current_chunk: resume_chunk_index,
            total_chunks,
            bytes_processed: total_bytes_read,
            total_bytes: expected_size,
        });

        resume_chunk_index += 1;
    }

    // Check cancellation immediately before early cleanup
    if is_cancelled(cancel_token) {
        return Err(ChunkerError::Cancelled);
    }

    // Clean from first invalid index onward before writing
    clean_orphan_chunks(&bundle_dir, resume_chunk_index)?;

    // Single post-resume space check with verified bytes subtracted and 1 MiB overhead
    check_free_space(&bundle_dir, expected_size, total_bytes_read, 1024 * 1024)?;

    // ── Write phase: write remaining chunks ──────────────────────────────────
    let mut buffer = vec![0u8; buffer_size];
    let mut current_chunk_index = resume_chunk_index;
    let mut current_chunk_written = 0u64;
    let mut chunk_hasher = blake3::Hasher::new();

    // Guard declared FIRST, writer declared SECOND for correct LIFO drop order on Windows.
    let mut chunk_guard = TmpFileGuard::empty();
    let mut chunk_writer: Option<File> = None;

    while total_bytes_read < expected_size {
        if is_cancelled(cancel_token) {
            return Err(ChunkerError::Cancelled);
        }

        let bytes_read = match read_retrying_unstable(reader, &mut buffer[..]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => return Err(ChunkerError::Io(e)),
        };

        let new_total = total_bytes_read
            .checked_add(bytes_read as u64)
            .ok_or_else(|| {
                ChunkerError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Byte counter overflow during split",
                ))
            })?;

        if new_total > expected_size {
            return Err(ChunkerError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "Input file grew during split: expected {expected_size} bytes, but read more"
                ),
            )));
        }

        let mut buffer_offset = 0;
        let mut last_chunk_index = current_chunk_index;

        while buffer_offset < bytes_read {
            if chunk_writer.is_none() {
                let chunk_filename = canonical_chunk_filename(current_chunk_index);
                let final_chunk_path = bundle_dir.join(&chunk_filename);
                let tmp_chunk_path = make_tmp_path(&final_chunk_path);

                let file = match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&tmp_chunk_path)
                {
                    Ok(file) => {
                        chunk_guard.reset(tmp_chunk_path.clone());
                        file
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        return Err(ChunkerError::Io(std::io::Error::new(
                            std::io::ErrorKind::AlreadyExists,
                            format!(
                                "Temporary file already exists: {}. If it is a leftover from an earlier run, remove it and retry.",
                                tmp_chunk_path.display()
                            ),
                        )));
                    }
                    Err(e) => return Err(ChunkerError::Io(e)),
                };

                chunk_writer = Some(file);
                chunk_hasher.reset();
                current_chunk_written = 0;
            }

            let expected_this_chunk = if current_chunk_index == total_chunks - 1 {
                let rem = expected_size % chunk_size;
                if rem == 0 { chunk_size } else { rem }
            } else {
                chunk_size
            };

            let bytes_left = expected_this_chunk - current_chunk_written;
            let slice_len = ((bytes_read - buffer_offset) as u64).min(bytes_left) as usize;
            let slice = &buffer[buffer_offset..buffer_offset + slice_len];

            last_chunk_index = current_chunk_index;
            master_hasher.update(slice);
            chunk_writer.as_mut().unwrap().write_all(slice)?;
            chunk_hasher.update(slice);

            current_chunk_written += slice_len as u64;
            buffer_offset += slice_len;

            if current_chunk_written == expected_this_chunk {
                let file = chunk_writer.take().unwrap();
                file.sync_all()?;
                drop(file);

                let chunk_hash = chunk_hasher.finalize().to_hex().to_string();
                let chunk_filename = canonical_chunk_filename(current_chunk_index);
                let final_chunk_path = bundle_dir.join(&chunk_filename);
                let tmp_chunk_path = make_tmp_path(&final_chunk_path);

                std::fs::rename(&tmp_chunk_path, &final_chunk_path)?;
                chunk_guard.disarm();

                recorded_chunks.push(ChunkInfo {
                    index: current_chunk_index,
                    file_name: chunk_filename,
                    size_bytes: current_chunk_written,
                    blake3: chunk_hash,
                });

                current_chunk_index += 1;
            }
        }

        total_bytes_read = new_total;
        on_progress(ProgressEvent {
            operation: OperationKind::Split,
            current_chunk: last_chunk_index,
            total_chunks,
            bytes_processed: total_bytes_read,
            total_bytes: expected_size,
        });
    }

    if total_bytes_read < expected_size {
        return Err(ChunkerError::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!(
                "File ended prematurely: read {total_bytes_read} bytes, expected {expected_size}"
            ),
        )));
    }

    // Probe for buffer-aligned growth: when the read loop exits because
    // total_bytes_read == expected_size, there may be unread bytes that the
    // `> expected_size` check inside the loop never saw.
    {
        let mut probe = [0u8; 1];
        match read_retrying_unstable(reader, &mut probe) {
            Ok(0) => {}
            Ok(_) => {
                return Err(ChunkerError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "Input file grew during split: expected {expected_size} bytes, but read more"
                    ),
                )));
            }
            Err(e) => return Err(ChunkerError::Io(e)),
        }
    }

    if recorded_chunks.len() != total_chunks {
        return Err(ChunkerError::InvalidManifest(format!(
            "Recorded chunk count ({}) does not match expected total ({})",
            recorded_chunks.len(),
            total_chunks
        )));
    }

    if is_cancelled(cancel_token) {
        return Err(ChunkerError::Cancelled);
    }

    clean_orphan_chunks(&bundle_dir, total_chunks)?;

    let master_hash = master_hasher.finalize().to_hex().to_string();
    let manifest = Manifest {
        version: 1,
        hash_algorithm: "blake3".into(),
        original_file: OriginalFileInfo {
            name: original_filename.to_string(),
            size_bytes: expected_size,
            blake3: master_hash,
        },
        chunk_size_bytes: chunk_size,
        total_chunks,
        chunks: recorded_chunks,
    };

    if is_cancelled(cancel_token) {
        return Err(ChunkerError::Cancelled);
    }

    save_manifest_atomic_with_limit(&bundle_dir, &manifest, manifest_limit)?;

    Ok(SplitSummary {
        bundle_path: bundle_dir,
        reused_chunks: resume_chunk_index,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::parse_manifest_with_limit;
    use crate::merge::merge_bundle;
    use crate::verify::verify_bundle;
    use std::io::Cursor;

    fn assert_non_file_refused(input: &Path, output: &Path, expected_calls: usize) {
        let mut opens = 0;
        let mut inspections = 0;
        let mut progress = 0;
        let result = split_file_with_io(
            input,
            output,
            MIN_CHUNK_SIZE,
            None,
            |_| progress += 1,
            |path| {
                opens += 1;
                assert!(opens <= expected_calls, "unexpected input open");
                assert_eq!(path.as_os_str(), input.as_os_str());
                File::open(path)
            },
            |file| {
                inspections += 1;
                assert!(inspections <= expected_calls, "unexpected file inspection");
                assert!(file.metadata()?.is_file());
                // Simulate a different object at open without a live path swap.
                std::fs::metadata(input.parent().unwrap())
            },
        );
        assert_eq!(opens, expected_calls);
        assert_eq!(inspections, expected_calls);
        let err = result.unwrap_err();
        let expected = format!("Split input must be a regular file: {}", input.display());
        assert!(
            matches!(&err, ChunkerError::InvalidArgument(s) if s == &expected),
            "got {err:?}"
        );
        assert_eq!(err.to_string(), format!("Invalid argument: {expected}"));
        assert_eq!(progress, 0);
        assert!(!output.try_exists().unwrap());
    }

    #[test]
    fn test_split_rejects_directory_before_open() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("folder.bin");
        std::fs::create_dir(&input).unwrap();
        assert_non_file_refused(&input, &temp.path().join("out"), 0);
    }

    #[test]
    fn test_split_rejects_directory_metadata_after_open() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("file.bin");
        std::fs::write(&input, b"data").unwrap();
        assert_non_file_refused(&input, &temp.path().join("out"), 1);
    }

    #[test]
    fn test_split_uses_opened_file_size() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("source.bin");
        let opened = temp.path().join("opened.bin");
        std::fs::write(&input, b"x").unwrap();
        std::fs::write(&opened, b"longer").unwrap();
        let summary = split_file_with_io(
            &input,
            temp.path(),
            MIN_CHUNK_SIZE,
            None,
            |event| assert_eq!(event.total_bytes, 6),
            |_| File::open(&opened),
            File::metadata,
        )
        .unwrap();
        let manifest = crate::load_manifest(&summary.bundle_path).unwrap();
        assert_eq!(manifest.original_file.size_bytes, 6);
        assert_eq!(
            manifest.original_file.blake3,
            blake3::hash(b"longer").to_hex().as_str()
        );
    }

    #[test]
    fn test_split_propagates_open_and_inspection_errors() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("file.bin");
        let missing = temp.path().join("missing.bin");
        let output = temp.path().join("out");
        std::fs::write(&input, b"data").unwrap();
        for fail_open in [true, false] {
            let expected = if fail_open {
                File::open(&missing).unwrap_err()
            } else {
                std::fs::metadata(&missing).unwrap_err()
            };
            let mut opens = 0;
            let mut inspections = 0;
            let mut progress = 0;
            let err = split_file_with_io(
                &input,
                &output,
                MIN_CHUNK_SIZE,
                None,
                |_| progress += 1,
                |path| {
                    opens += 1;
                    File::open(if fail_open { &missing } else { path })
                },
                |_| {
                    inspections += 1;
                    std::fs::metadata(&missing)
                },
            )
            .unwrap_err();
            assert_eq!(opens, 1);
            assert_eq!(inspections, usize::from(!fail_open));
            let ChunkerError::Io(actual) = &err else {
                panic!("expected I/O error, got {err:?}");
            };
            assert_eq!(actual.kind(), expected.kind());
            assert_eq!(actual.raw_os_error(), expected.raw_os_error());
            assert_eq!(err.to_string(), format!("I/O error: {expected}"));
            assert_eq!(progress, 0);
            assert!(!output.try_exists().unwrap());
        }
    }

    struct ZeroIoPanicReader;

    impl Read for ZeroIoPanicReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            panic!("reader must not be read when preflight refuses split");
        }
    }

    impl Seek for ZeroIoPanicReader {
        fn seek(&mut self, _pos: std::io::SeekFrom) -> std::io::Result<u64> {
            panic!("reader must not be seeked when preflight refuses split");
        }
    }

    #[test]
    fn test_zero_byte_cancellation_pre_save_check_after_orphan_cleanup() {
        use std::sync::atomic::Ordering;

        #[derive(Default)]
        struct EmptyProbeReader {
            read_calls: usize,
        }

        impl Read for EmptyProbeReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                assert_eq!(self.read_calls, 0, "expected only one empty-file probe");
                assert_eq!(buf.len(), 1);
                self.read_calls += 1;
                Ok(0)
            }
        }

        impl Seek for EmptyProbeReader {
            fn seek(&mut self, _pos: std::io::SeekFrom) -> std::io::Result<u64> {
                panic!("empty-file split must not seek");
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let bundle_dir = dir.path().join("zero_pre_save.bin.chunks");
        std::fs::create_dir(&bundle_dir).unwrap();
        let orphan = bundle_dir.join("part-0099.chk");
        std::fs::write(&orphan, b"orphan").unwrap();
        let token = Arc::new(AtomicBool::new(false));
        let mut reader = EmptyProbeReader::default();

        let result = split_with_reader_and_limit(
            &mut reader,
            "zero_pre_save.bin",
            0,
            1024,
            1024,
            dir.path(),
            Some(&token),
            |_| panic!("empty-file split must not report progress"),
            MAX_MANIFEST_BYTES,
            |path, start_index| {
                assert_eq!(path, bundle_dir);
                assert_eq!(start_index, 0);
                assert!(!token.load(Ordering::Relaxed));
                assert!(orphan.is_file(), "cleanup must receive the orphan");
                clean_orphan_chunks(path, start_index)?;
                assert!(!orphan.exists(), "cleanup must remove the orphan");
                token.store(true, Ordering::Relaxed);
                Ok(())
            },
        );

        let error =
            result.expect_err("cancellation after orphan cleanup must prevent manifest save");
        assert!(matches!(error, ChunkerError::Cancelled), "{error:?}");
        assert_eq!(error.to_string(), "Operation cancelled by user");
        assert_eq!(reader.read_calls, 1);
        assert!(!orphan.exists());
        assert!(!bundle_dir.join("manifest.json").exists());
        assert!(!bundle_dir.join("manifest.json.tmp").exists());
    }

    #[test]
    fn test_split_injected_limit_exact_round_trip_and_one_byte_over_refusal() {
        let payload: Vec<u8> = (0u8..=250).cycle().take(1250).collect();

        // Independently construct the expected Manifest without calling split or its size predictor.
        let ranges: &[(usize, usize, usize, &str)] = &[
            (0, 0, 400, "part-0000.chk"),
            (1, 400, 800, "part-0001.chk"),
            (2, 800, 1200, "part-0002.chk"),
            (3, 1200, 1250, "part-0003.chk"),
        ];
        let expected_chunks: Vec<ChunkInfo> = ranges
            .iter()
            .map(|&(index, start, end, file_name)| ChunkInfo {
                index,
                file_name: file_name.into(),
                size_bytes: (end - start) as u64,
                blake3: blake3::hash(&payload[start..end]).to_hex().to_string(),
            })
            .collect();
        let expected_manifest = Manifest {
            version: 1,
            hash_algorithm: "blake3".into(),
            original_file: OriginalFileInfo {
                name: "injected.bin".into(),
                size_bytes: payload.len() as u64,
                blake3: blake3::hash(&payload).to_hex().to_string(),
            },
            chunk_size_bytes: 400,
            total_chunks: 4,
            chunks: expected_chunks,
        };
        let expected_json = serde_json::to_vec_pretty(&expected_manifest).unwrap();
        let exact_len = expected_json.len() as u64;

        let dir = tempfile::tempdir().unwrap();

        // 1 byte over injected limit must fail before bundle creation or source read.
        let mut panic_reader = ZeroIoPanicReader;
        let mut progress_over = 0usize;
        let err_res = split_with_reader_and_limit(
            &mut panic_reader,
            "injected.bin",
            payload.len() as u64,
            400,
            512,
            dir.path(),
            None,
            |_| progress_over += 1,
            exact_len - 1,
            clean_orphan_chunks,
        );
        match err_res {
            Err(ref err @ ChunkerError::InvalidManifest(_)) => {
                assert_eq!(
                    err.to_string(),
                    format!(
                        "Invalid manifest: Manifest exceeds the {MAX_MANIFEST_BYTES}-byte size limit"
                    )
                );
            }
            other => panic!("expected InvalidManifest, got {other:?}"),
        }
        assert!(!dir.path().join("injected.bin.chunks").exists());
        assert_eq!(progress_over, 0);

        // Exact injected limit must succeed end-to-end: split -> bounded parse at exact_len -> verify -> merge.
        let mut reader = Cursor::new(payload.clone());
        let summary = split_with_reader_and_limit(
            &mut reader,
            "injected.bin",
            payload.len() as u64,
            400,
            512,
            dir.path(),
            None,
            |_| {},
            exact_len,
            clean_orphan_chunks,
        )
        .expect("exact injected limit split must succeed");

        let manifest_path = summary.bundle_path.join("manifest.json");
        let manifest_file = File::open(&manifest_path).unwrap();
        let manifest_len = manifest_file.metadata().unwrap().len();
        assert_eq!(manifest_len, exact_len);

        let loaded = parse_manifest_with_limit(manifest_file, Some(manifest_len), exact_len)
            .expect("parse_manifest_with_limit at exact_len should succeed");
        assert_eq!(loaded, expected_manifest);

        verify_bundle(&summary.bundle_path, None, |_| {}).expect("verify_bundle should succeed");

        let merged_path = dir.path().join("merged.bin");
        merge_bundle(
            &summary.bundle_path,
            Some(&merged_path),
            false,
            None,
            |_| {},
        )
        .expect("merge_bundle should succeed");
        let mut merged_file = File::open(&merged_path).unwrap();
        let mut merged_bytes = Vec::new();
        merged_file.read_to_end(&mut merged_bytes).unwrap();
        assert_eq!(merged_bytes, payload);
    }
}
