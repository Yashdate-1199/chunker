mod common;

use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, ErrorKind, Seek};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chunker_core::error::ChunkerError;
use chunker_core::manifest::{load_manifest, validate_manifest};
use chunker_core::progress::ProgressEvent;
use chunker_core::split::split_with_reader_unstable;
use chunker_core::{merge_bundle, verify_bundle};
use common::{BoundedReader, CancellingOnNthReadReader, FailingReader};

/// Helper: performs an initial split of `data` with `chunk_size` into `temp_dir/filename.chunks/`.
fn initial_split(
    filename: &str,
    data: &[u8],
    chunk_size: u64,
    buffer_size: usize,
    output_dir: &std::path::Path,
) -> std::path::PathBuf {
    let mut reader = Cursor::new(data.to_vec());
    let summary = split_with_reader_unstable(
        &mut reader,
        filename,
        data.len() as u64,
        chunk_size,
        buffer_size,
        output_dir,
        None,
        |_| {},
    )
    .expect("initial split must succeed");
    summary.bundle_path
}

#[derive(Debug, PartialEq, Eq)]
enum Entry {
    File(Vec<u8>),
    Directory(BTreeMap<PathBuf, Entry>),
    Link(PathBuf),
}

fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Entry> {
    fs::read_dir(dir)
        .unwrap()
        .map(|item| {
            let item = item.unwrap();
            let path = item.path();
            let kind = item.file_type().unwrap();
            let entry = if kind.is_file() {
                Entry::File(read_file_content(&path))
            } else if kind.is_dir() {
                Entry::Directory(snapshot(&path))
            } else {
                assert!(kind.is_symlink());
                Entry::Link(fs::read_link(path).unwrap())
            };
            (item.file_name().into(), entry)
        })
        .collect()
}

fn assert_io(err: ChunkerError, kind: ErrorKind, text: &str) {
    assert!(
        matches!(&err, ChunkerError::Io(e) if e.kind() == kind),
        "{err:?}"
    );
    assert_eq!(err.to_string(), format!("I/O error: {text}"));
}

fn cancelled(err: ChunkerError) {
    assert!(matches!(err, ChunkerError::Cancelled), "{err:?}");
    assert_eq!(err.to_string(), "Operation cancelled by user");
}

fn failed_read(data: &[u8], fail: usize, expected: &[u64]) {
    let temp = common::make_temp_dir();
    let bundle = initial_split("replace.bin", b"abcdefgh", 4, 4, temp.path());
    verify_bundle(&bundle, None, |_| {}).unwrap();
    let before = snapshot(&bundle);
    let mut reader = BoundedReader::new(
        FailingReader::new(data.to_vec(), fail, std::io::Error::other("read failure")),
        fail,
    );
    let mut progress = Vec::new();
    let err = split_with_reader_unstable(
        &mut reader,
        "replace.bin",
        data.len() as u64,
        4,
        4,
        temp.path(),
        None,
        |e| progress.push(e.bytes_processed),
    )
    .unwrap_err();
    assert_io(err, ErrorKind::Other, "read failure");
    assert_eq!(reader.calls(), fail);
    assert_eq!(progress, expected);
    let verified = verify_bundle(&bundle, None, |_| {});
    assert_eq!(
        snapshot(&bundle),
        before,
        "verification after failure: {verified:?}"
    );
    verified.unwrap();
}

#[test]
fn replacement_first_read_failure() {
    failed_read(b"xy", 1, &[]);
}

#[test]
fn replacement_failure_after_one_completed_chunk() {
    // Mismatch, rewind, complete one replacement, fail on the next read.
    failed_read(b"12345678", 3, &[4]);
}

// ── 1. Same-size corrupted middle chunk (also mutation matrix a) ─────────────

#[test]
fn test_resume_same_size_corrupted_middle_chunk() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 25usize;
    let total_bytes = 150u64; // 3 chunks: 0, 1, 2
    let data = common::seeded_bytes(101, total_bytes as usize);

    let bundle_dir = initial_split(
        "corrupt_mid.bin",
        &data,
        chunk_size,
        buffer_size,
        temp.path(),
    );

    // Corrupt chunk 1 with same-size different bytes
    let chunk1_path = bundle_dir.join("part-0001.chk");
    let corrupt_data = common::seeded_bytes(999, chunk_size as usize);
    std::fs::write(&chunk1_path, &corrupt_data).unwrap();

    // Re-split using the same source
    let mut reader = Cursor::new(data.clone());
    let summary = split_with_reader_unstable(
        &mut reader,
        "corrupt_mid.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        None,
        |_| {},
    )
    .expect("resume should succeed");

    assert_eq!(summary.reused_chunks, 1);

    // Verify all 3 chunks on disk match source
    let mut reconstructed = Vec::new();
    for i in 0..3 {
        let p = bundle_dir.join(format!("part-{:04}.chk", i));
        let chunk_bytes = std::fs::read(&p).unwrap();
        assert_eq!(chunk_bytes.len() as u64, chunk_size);
        reconstructed.extend_from_slice(&chunk_bytes);
    }
    assert_eq!(reconstructed, data);

    let manifest = load_manifest(&bundle_dir).unwrap();
    assert_eq!(manifest.total_chunks, 3);
    assert_eq!(
        manifest.original_file.blake3,
        blake3::hash(&data).to_hex().as_str()
    );
    validate_manifest(&manifest).unwrap();
}

// ── 2. Missing chunk ────────────────────────────────────────────────────────

#[test]
fn test_resume_missing_chunk() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 50usize;
    let total_bytes = 150u64; // 3 chunks
    let data = common::seeded_bytes(102, total_bytes as usize);

    let bundle_dir = initial_split("missing.bin", &data, chunk_size, buffer_size, temp.path());

    // Delete chunk 1
    std::fs::remove_file(bundle_dir.join("part-0001.chk")).unwrap();

    // Re-split
    let mut reader = Cursor::new(data.clone());
    let summary = split_with_reader_unstable(
        &mut reader,
        "missing.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        None,
        |_| {},
    )
    .expect("resume should succeed");

    assert_eq!(summary.reused_chunks, 1);
    assert!(bundle_dir.join("part-0000.chk").is_file());
    assert!(bundle_dir.join("part-0001.chk").is_file());
    assert!(bundle_dir.join("part-0002.chk").is_file());

    let manifest = load_manifest(&bundle_dir).unwrap();
    assert_eq!(manifest.total_chunks, 3);
    validate_manifest(&manifest).unwrap();
}

// ── 3. Truncated chunk ──────────────────────────────────────────────────────

#[test]
fn test_resume_truncated_chunk() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 50usize;
    let total_bytes = 150u64;
    let data = common::seeded_bytes(103, total_bytes as usize);

    let bundle_dir = initial_split("truncated.bin", &data, chunk_size, buffer_size, temp.path());

    // Truncate chunk 1 to 20 bytes
    std::fs::write(bundle_dir.join("part-0001.chk"), &data[50..70]).unwrap();

    let mut reader = Cursor::new(data.clone());
    let summary = split_with_reader_unstable(
        &mut reader,
        "truncated.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        None,
        |_| {},
    )
    .expect("resume should succeed");

    assert_eq!(summary.reused_chunks, 1);
    assert_eq!(
        std::fs::metadata(bundle_dir.join("part-0001.chk"))
            .unwrap()
            .len(),
        chunk_size
    );
}

// ── 4. All chunks valid without manifest ────────────────────────────────────

#[test]
fn test_resume_all_chunks_valid_without_manifest() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 50usize;
    let total_bytes = 150u64;
    let data = common::seeded_bytes(104, total_bytes as usize);

    let bundle_dir = initial_split("all_valid.bin", &data, chunk_size, buffer_size, temp.path());

    // Remove manifest
    std::fs::remove_file(bundle_dir.join("manifest.json")).unwrap();

    let mut reader = Cursor::new(data.clone());
    let summary = split_with_reader_unstable(
        &mut reader,
        "all_valid.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        None,
        |_| {},
    )
    .expect("resume should succeed");

    assert_eq!(summary.reused_chunks, 3);

    let manifest = load_manifest(&bundle_dir).unwrap();
    assert_eq!(manifest.total_chunks, 3);
    assert_eq!(
        manifest.original_file.blake3,
        blake3::hash(&data).to_hex().as_str()
    );
    validate_manifest(&manifest).unwrap();
}

// ── 5. Changed source content with same length ──────────────────────────────

#[test]
fn test_resume_changed_source_content_same_length() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 50usize;
    let total_bytes = 100u64;
    let data_a = common::seeded_bytes(201, total_bytes as usize);
    let data_b = common::seeded_bytes(202, total_bytes as usize);

    let bundle_dir = initial_split(
        "changed_source.bin",
        &data_a,
        chunk_size,
        buffer_size,
        temp.path(),
    );

    // Re-split with data_b of same length
    let mut reader = Cursor::new(data_b.clone());
    let summary = split_with_reader_unstable(
        &mut reader,
        "changed_source.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        None,
        |_| {},
    )
    .expect("split with new content should succeed");

    assert_eq!(summary.reused_chunks, 0);

    let chunk0 = std::fs::read(bundle_dir.join("part-0000.chk")).unwrap();
    assert_eq!(chunk0, &data_b[..50]);

    let manifest = load_manifest(&bundle_dir).unwrap();
    assert_eq!(
        manifest.original_file.blake3,
        blake3::hash(&data_b).to_hex().as_str()
    );
}

// ── 6. Changed chunk size ───────────────────────────────────────────────────

#[test]
fn test_resume_changed_chunk_size() {
    let temp = common::make_temp_dir();
    let total_bytes = 150u64;
    let data = common::seeded_bytes(301, total_bytes as usize);

    // Initial split with chunk_size 50 -> 3 chunks
    let bundle_dir = initial_split("changed_chunk_size.bin", &data, 50, 50, temp.path());
    assert!(bundle_dir.join("part-0002.chk").is_file());

    // Re-split with chunk_size 75 -> 2 chunks
    let mut reader = Cursor::new(data.clone());
    let summary = split_with_reader_unstable(
        &mut reader,
        "changed_chunk_size.bin",
        total_bytes,
        75,
        50,
        temp.path(),
        None,
        |_| {},
    )
    .expect("re-split with new chunk size should succeed");

    assert_eq!(summary.reused_chunks, 0);
    assert_eq!(
        std::fs::metadata(bundle_dir.join("part-0000.chk"))
            .unwrap()
            .len(),
        75
    );
    assert_eq!(
        std::fs::metadata(bundle_dir.join("part-0001.chk"))
            .unwrap()
            .len(),
        75
    );
    // Surplus chunk 2 must be deleted
    assert!(!bundle_dir.join("part-0002.chk").exists());

    let manifest = load_manifest(&bundle_dir).unwrap();
    assert_eq!(manifest.total_chunks, 2);
    validate_manifest(&manifest).unwrap();
}

// ── 7. Cancellation at top of resume loop (mutation matrix f) ────────────────

#[test]
fn test_resume_cancellation_at_top_of_resume_loop() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 50usize;
    let total_bytes = 100u64; // 2 chunks
    let data = common::seeded_bytes(401, total_bytes as usize);

    let bundle_dir = initial_split(
        "cancel_resume_top.bin",
        &data,
        chunk_size,
        buffer_size,
        temp.path(),
    );
    std::fs::remove_file(bundle_dir.join("manifest.json")).unwrap();

    let token = Arc::new(AtomicBool::new(false));
    let token_clone = token.clone();

    let mut reader = Cursor::new(data.clone());
    let res = split_with_reader_unstable(
        &mut reader,
        "cancel_resume_top.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        Some(&token),
        move |ev| {
            if ev.current_chunk == 0 {
                token_clone.store(true, Ordering::Relaxed);
            }
        },
    );

    assert!(matches!(res, Err(ChunkerError::Cancelled)));
    // Reader must not have read into chunk 1
    assert_eq!(
        reader.stream_position().unwrap(),
        50,
        "reader must not read chunk 1 source bytes when cancelled at top of resume loop"
    );
    // All existing chunks are preserved
    assert!(bundle_dir.join("part-0000.chk").is_file());
    assert!(bundle_dir.join("part-0001.chk").is_file());
    assert!(!bundle_dir.join("manifest.json").exists());
}

// ── 8. Cancellation inside per-chunk verification loop (mutation matrix g) ───

#[test]
fn test_resume_cancellation_inside_verification_read_loop() {
    let temp = common::make_temp_dir();
    let chunk_size = 100u64;
    let buffer_size = 25usize; // smaller than chunk so verification does multiple reads
    let total_bytes = 100u64;
    let data = common::seeded_bytes(402, total_bytes as usize);

    let bundle_dir = initial_split(
        "cancel_mid_verify.bin",
        &data,
        chunk_size,
        buffer_size,
        temp.path(),
    );
    std::fs::remove_file(bundle_dir.join("manifest.json")).unwrap();

    let token = Arc::new(AtomicBool::new(false));
    // Set token on the 2nd read() call (at byte 25/100 of chunk 0 verification)
    let mut reader = CancellingOnNthReadReader::new(data, 2, token.clone());

    let mut events = Vec::new();
    let res = split_with_reader_unstable(
        &mut reader,
        "cancel_mid_verify.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        Some(&token),
        |ev| events.push(ev),
    );

    assert!(matches!(res, Err(ChunkerError::Cancelled)));
    // Mid-chunk cancellation must abort before candidate 0 is verified, so no progress event is emitted
    assert!(
        events.is_empty(),
        "no progress events must be emitted when cancelled mid-verification of chunk 0"
    );
    assert!(bundle_dir.join("part-0000.chk").is_file());
    assert!(!bundle_dir.join("manifest.json").exists());
}

// A damaged manifest is still protected until installation.

#[test]
fn test_resume_stale_manifest_preserved_on_cancelled_resplit() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 50usize;
    let total_bytes = 100u64;
    let data = common::seeded_bytes(403, total_bytes as usize);

    let bundle_dir = initial_split(
        "stale_manifest.bin",
        &data,
        chunk_size,
        buffer_size,
        temp.path(),
    );

    // Overwrite manifest with stale data
    let manifest_path = bundle_dir.join("manifest.json");
    std::fs::write(&manifest_path, b"stale data").unwrap();
    let before = snapshot(&bundle_dir);
    let mut progress = Vec::new();

    let token = Arc::new(AtomicBool::new(false));
    let token_clone = token.clone();

    let mut reader = BoundedReader::new(Cursor::new(data), 1);
    let res = split_with_reader_unstable(
        &mut reader,
        "stale_manifest.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        Some(&token),
        |ev| {
            progress.push(ev.bytes_processed);
            if ev.current_chunk == 0 {
                token_clone.store(true, Ordering::Relaxed);
            }
        },
    );

    cancelled(res.unwrap_err());
    assert_eq!(reader.calls(), 1);
    assert_eq!(progress, [50]);
    assert_eq!(snapshot(&bundle_dir), before);
}

// ── 10. Source shrank after first split (Addition B) ─────────────────────────

#[test]
fn test_resume_source_shrank_after_first_split() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 25usize;
    let original_total_bytes = 100u64; // 2 chunks: chunk 0 (50), chunk 1 (50)
    let full_data = common::seeded_bytes(501, original_total_bytes as usize);

    let bundle_dir = initial_split(
        "shrunk.bin",
        &full_data,
        chunk_size,
        buffer_size,
        temp.path(),
    );
    std::fs::remove_file(bundle_dir.join("manifest.json")).unwrap();

    // Source shrank: reader only provides 75 bytes (chunk 0 is 50 bytes, chunk 1 is truncated to 25)
    // but expected_size is kept at 100.
    let truncated_data = full_data[..75].to_vec();
    let mut reader = Cursor::new(truncated_data);

    let res = split_with_reader_unstable(
        &mut reader,
        "shrunk.bin",
        original_total_bytes, // keep expected_size at original value
        chunk_size,
        buffer_size,
        temp.path(),
        None,
        |_| {},
    );

    match res {
        Err(ChunkerError::Io(err)) => {
            assert_eq!(err.kind(), ErrorKind::UnexpectedEof);
        }
        other => panic!("expected UnexpectedEof, got {other:?}"),
    }

    // Chunk 0 was verified and kept
    assert!(bundle_dir.join("part-0000.chk").is_file());
    assert!(!bundle_dir.join("manifest.json").exists());

    // No .tmp left behind
    for entry in std::fs::read_dir(&bundle_dir).unwrap().flatten() {
        assert!(!entry.file_name().to_string_lossy().ends_with(".tmp"));
    }
}

// ── 11. Master hasher restore after failed candidate (mutation matrix b) ─────

#[test]
fn test_resume_master_hasher_restored_after_failed_candidate() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 25usize;
    let total_bytes = 150u64; // 3 chunks
    let data = common::seeded_bytes(601, total_bytes as usize);

    let bundle_dir = initial_split(
        "hasher_restore.bin",
        &data,
        chunk_size,
        buffer_size,
        temp.path(),
    );

    // Corrupt chunk 1 in the SECOND buffer (buffer_size is 25) so the first buffer
    // is fed into master_hasher before the mismatch is detected.
    let mut corrupt_chunk1 = data[50..100].to_vec();
    corrupt_chunk1[30] ^= 0xFF;
    std::fs::write(bundle_dir.join("part-0001.chk"), &corrupt_chunk1).unwrap();

    let mut reader = Cursor::new(data.clone());
    let summary = split_with_reader_unstable(
        &mut reader,
        "hasher_restore.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        None,
        |_| {},
    )
    .expect("resume must succeed");

    assert_eq!(summary.reused_chunks, 1);

    // The master hash in manifest MUST match blake3 of the whole source.
    // If the master hasher was NOT restored after candidate 1 failed, it would contain
    // duplicate bytes from the failed candidate 1 pass.
    let manifest = load_manifest(&bundle_dir).unwrap();
    let expected_master = blake3::hash(&data).to_hex().to_string();
    assert_eq!(
        manifest.original_file.blake3, expected_master,
        "master hash mismatch indicates master hasher was not rolled back"
    );
}

// ── 12. Reader position restore after failed candidate (mutation matrix c) ───

#[test]
fn test_resume_reader_position_restored_after_failed_candidate() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 25usize;
    let total_bytes = 150u64; // 3 chunks
    let data = common::seeded_bytes(701, total_bytes as usize);

    let bundle_dir = initial_split(
        "pos_restore.bin",
        &data,
        chunk_size,
        buffer_size,
        temp.path(),
    );

    // Corrupt chunk 1 in the SECOND buffer (buffer_size is 25) so the first buffer
    // is fed into master_hasher before the mismatch is detected.
    let mut corrupt_chunk1 = data[50..100].to_vec();
    corrupt_chunk1[30] ^= 0xFF;
    std::fs::write(bundle_dir.join("part-0001.chk"), &corrupt_chunk1).unwrap();

    let mut reader = Cursor::new(data.clone());
    let summary = split_with_reader_unstable(
        &mut reader,
        "pos_restore.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        None,
        |_| {},
    )
    .expect("resume must succeed");

    assert_eq!(summary.reused_chunks, 1);

    // If reader position was not restored, chunk 1 written to disk would contain
    // bytes from position 100 instead of position 50!
    let chunk1_bytes = std::fs::read(bundle_dir.join("part-0001.chk")).unwrap();
    assert_eq!(
        chunk1_bytes,
        &data[50..100],
        "chunk 1 bytes mismatch indicates reader position was not restored"
    );
}

// No corrupt or surplus chunks may be removed during preparation.

#[test]
fn test_resume_preserves_corrupt_and_surplus_on_cancel() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 50usize;
    let total_bytes = 150u64; // 3 chunks
    let data = common::seeded_bytes(801, total_bytes as usize);

    let bundle_dir = initial_split(
        "early_clean.bin",
        &data,
        chunk_size,
        buffer_size,
        temp.path(),
    );

    // Corrupt chunk 1. Chunk 2 remains on disk (an old valid-looking chunk).
    std::fs::write(
        bundle_dir.join("part-0001.chk"),
        common::seeded_bytes(999, 50),
    )
    .unwrap();

    let token = Arc::new(AtomicBool::new(false));
    let token_clone = token.clone();

    fs::write(bundle_dir.join("part-10000.chk"), b"extra").unwrap();
    let before = snapshot(&bundle_dir);
    let mut progress = Vec::new();
    let mut reader = BoundedReader::new(Cursor::new(data), 3);
    let res = split_with_reader_unstable(
        &mut reader,
        "early_clean.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        Some(&token),
        |ev| {
            progress.push(ev.bytes_processed);
            // Chunk 0 was reused. Chunk 1 is written at bytes_processed = 100.
            if ev.bytes_processed == 100 {
                token_clone.store(true, Ordering::Relaxed);
            }
        },
    );

    cancelled(res.unwrap_err());
    assert_eq!(reader.calls(), 3);
    assert_eq!(progress, [50, 100]);
    assert_eq!(snapshot(&bundle_dir), before);
}

// Cancellation from the last reuse callback precedes even the final probe.

#[test]
fn test_resume_cancellation_after_last_reuse() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 50usize;
    let total_bytes = 100u64; // 2 chunks
    let data = common::seeded_bytes(901, total_bytes as usize);

    let bundle_dir = initial_split(
        "cancel_pre_early_clean.bin",
        &data,
        chunk_size,
        buffer_size,
        temp.path(),
    );

    // Pre-create surplus chunk 2
    let surplus = bundle_dir.join("part-0002.chk");
    std::fs::write(&surplus, b"surplus").unwrap();
    std::fs::remove_file(bundle_dir.join("manifest.json")).unwrap();

    let token = Arc::new(AtomicBool::new(false));
    let token_clone = token.clone();

    let before = snapshot(&bundle_dir);
    let mut progress = Vec::new();
    let mut reader = BoundedReader::new(Cursor::new(data), 2);
    // All chunks valid; token set from the LAST verified chunk's callback (chunk 1)
    let res = split_with_reader_unstable(
        &mut reader,
        "cancel_pre_early_clean.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        Some(&token),
        |ev| {
            progress.push(ev.bytes_processed);
            if ev.current_chunk == 1 {
                token_clone.store(true, Ordering::Relaxed);
            }
        },
    );

    cancelled(res.unwrap_err());
    assert_eq!(reader.calls(), 2);
    assert_eq!(progress, [50, 100]);
    assert_eq!(snapshot(&bundle_dir), before);
}

// ── 15. Progress semantics and rollback ─────────────────────────────────────

#[test]
fn test_resume_progress_semantics_and_rollback() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 25usize;
    let total_bytes = 150u64; // 3 chunks
    let data = common::seeded_bytes(1001, total_bytes as usize);

    let bundle_dir = initial_split(
        "progress_rollback.bin",
        &data,
        chunk_size,
        buffer_size,
        temp.path(),
    );

    // Corrupt chunk 1 in the SECOND buffer (buffer_size is 25) so the first buffer
    // is fed into master_hasher before the mismatch is detected.
    let mut corrupt_chunk1 = data[50..100].to_vec();
    corrupt_chunk1[30] ^= 0xFF;
    std::fs::write(bundle_dir.join("part-0001.chk"), &corrupt_chunk1).unwrap();

    let mut events = Vec::new();
    let mut reader = Cursor::new(data);
    let summary = split_with_reader_unstable(
        &mut reader,
        "progress_rollback.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        None,
        |ev| events.push(ev),
    )
    .expect("resume should succeed");

    assert_eq!(summary.reused_chunks, 1);

    // Progress events:
    // 1. One event emitted for verified candidate 0 (bytes_processed = 50, current_chunk = 0)
    // 2. Candidate 1 failed verification -> NO event emitted during verification!
    // 3. Write phase for chunk 1 and chunk 2 emits events advancing monotonically
    assert!(!events.is_empty());
    for w in events.windows(2) {
        assert!(
            w[1].bytes_processed >= w[0].bytes_processed,
            "bytes_processed must never decrease: {} -> {}",
            w[0].bytes_processed,
            w[1].bytes_processed
        );
    }

    let first_ev = &events[0];
    assert_eq!(first_ev.current_chunk, 0);
    assert_eq!(first_ev.bytes_processed, 50);

    let final_ev = events.last().unwrap();
    assert_eq!(final_ev.bytes_processed, 150);
    assert_eq!(final_ev.current_chunk, 2);
    assert_eq!(final_ev.total_chunks, 3);
}

// ── 16. Short reads from source during resume verification ───────────────────

#[test]
fn test_resume_with_short_reads_from_source() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 25usize;
    let total_bytes = 100u64; // 2 chunks
    let data = common::seeded_bytes(1101, total_bytes as usize);

    // Initial split to create a fully valid bundle
    let bundle_dir = initial_split(
        "short_read.bin",
        &data,
        chunk_size,
        buffer_size,
        temp.path(),
    );
    std::fs::remove_file(bundle_dir.join("manifest.json")).unwrap();

    // Source reader returns at most 3 bytes per read() call
    let mut reader = common::ShortReadReader::new(data, 3);

    let summary = split_with_reader_unstable(
        &mut reader,
        "short_read.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        None,
        |_| {},
    )
    .expect("resume with short reads should succeed");

    assert_eq!(
        summary.reused_chunks, 2,
        "expected all 2 chunks to be reused despite short reads from source"
    );
}

#[test]
fn test_resume_source_ends_early_inside_chunk() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 50usize;
    let original_total_bytes = 100u64;
    let full_data = common::seeded_bytes(888, original_total_bytes as usize);

    let bundle_dir = initial_split(
        "early_eof.bin",
        &full_data,
        chunk_size,
        buffer_size,
        temp.path(),
    );
    std::fs::remove_file(bundle_dir.join("manifest.json")).unwrap();

    // Source only provides 25 bytes (ends early inside chunk 0, which is 50 bytes)
    // while expected_size is 100.
    let truncated_data = full_data[..25].to_vec();
    let mut reader = Cursor::new(truncated_data);

    let res = split_with_reader_unstable(
        &mut reader,
        "early_eof.bin",
        original_total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        None,
        |_| {},
    );

    match res {
        Err(ChunkerError::Io(err)) => {
            assert_eq!(err.kind(), ErrorKind::UnexpectedEof);
        }
        other => panic!("expected UnexpectedEof, got {other:?}"),
    }
}

fn read_file_content(path: &std::path::Path) -> Vec<u8> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).unwrap();
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).unwrap();
    buf
}

#[test]
fn test_resume_chunk_temp_occupied_after_cleanup() {
    let temp = common::make_temp_dir();
    let chunk_size = 50u64;
    let buffer_size = 50usize;
    let total_bytes = 100u64; // 2 chunks
    let data = common::seeded_bytes(201, total_bytes as usize);

    let bundle_dir = initial_split("occupied.bin", &data, chunk_size, buffer_size, temp.path());

    // Delete chunk 1 so chunk 0 is reusable, and chunk 1 is missing
    std::fs::remove_file(bundle_dir.join("part-0001.chk")).unwrap();

    let tmp_chunk_path = bundle_dir.join("part-0001.chk.tmp");
    let occupied_bytes = b"pre-existing occupied chunk tmp content that must survive".to_vec();
    let mut expected = snapshot(&bundle_dir);
    expected.insert(
        "part-0001.chk.tmp".into(),
        Entry::File(occupied_bytes.clone()),
    );

    let mut progress_events = Vec::new();
    let tmp_path_for_cb = tmp_chunk_path.clone();
    let occupied_bytes_for_cb = occupied_bytes.clone();

    let mut reader = BoundedReader::new(Cursor::new(data), 2);
    let res = split_with_reader_unstable(
        &mut reader,
        "occupied.bin",
        total_bytes,
        chunk_size,
        buffer_size,
        temp.path(),
        None,
        |event: ProgressEvent| {
            if event.current_chunk == 0 {
                // Reusable chunk 0 progress event in resume pass.
                // Startup cleanup has already completed.
                // Create the occupied tmp file at part-0001.chk.tmp now.
                std::fs::write(&tmp_path_for_cb, &occupied_bytes_for_cb).unwrap();
            }
            progress_events.push(event);
        },
    );

    match res {
        Err(ref err @ ChunkerError::Io(ref io_err)) => {
            assert_eq!(io_err.kind(), std::io::ErrorKind::AlreadyExists);
            let expected_msg = format!(
                "I/O error: Temporary file already exists: {}. If it is a leftover from an earlier run, remove it and retry.",
                tmp_chunk_path.display()
            );
            assert_eq!(err.to_string(), expected_msg);
        }
        other => panic!("expected Io(AlreadyExists), got {other:?}"),
    }

    assert!(tmp_chunk_path.is_file());
    assert_eq!(read_file_content(&tmp_chunk_path), occupied_bytes);
    assert!(!bundle_dir.join("part-0001.chk").exists());

    // Exactly 1 progress event from the resume pass (chunk 0), zero write-phase progress events
    assert_eq!(progress_events.len(), 1);
    assert_eq!(progress_events[0].current_chunk, 0);
    assert_eq!(progress_events[0].bytes_processed, chunk_size);
    assert_eq!(reader.calls(), 2);
    assert_eq!(snapshot(&bundle_dir), expected);
}

#[test]
fn replacement_probe_failures() {
    failed_read(b"", 1, &[]);
    failed_read(b"abcdefgh", 3, &[4, 8]);
    failed_read(b"12345678", 4, &[4, 8]);
    failed_read(b"abcdefgh", 2, &[4]);
}

#[test]
fn replacement_growth_and_early_end() {
    for (data, size, reads, progress, kind, message) in [
        (
            &b"12345678!"[..],
            8,
            4,
            vec![4, 8],
            ErrorKind::InvalidData,
            "Input file grew during split: expected 8 bytes, but read more",
        ),
        (
            b"12345678",
            6,
            3,
            vec![4],
            ErrorKind::InvalidData,
            "Input file grew during split: expected 6 bytes, but read more",
        ),
        (
            b"12345",
            8,
            4,
            vec![4, 5],
            ErrorKind::UnexpectedEof,
            "File ended prematurely: read 5 bytes, expected 8",
        ),
    ] {
        let temp = common::make_temp_dir();
        let bundle = initial_split("grow", b"abcdefgh", 4, 4, temp.path());
        verify_bundle(&bundle, None, |_| {}).unwrap();
        let before = snapshot(&bundle);
        let token = Arc::new(AtomicBool::new(false));
        let mut reader = BoundedReader::new(Cursor::new(data), reads);
        let mut events = Vec::new();
        let err = split_with_reader_unstable(
            &mut reader,
            "grow",
            size,
            4,
            4,
            temp.path(),
            Some(&token),
            |e| {
                events.push(e.bytes_processed);
                if e.bytes_processed == size {
                    token.store(true, Ordering::Relaxed);
                }
            },
        )
        .unwrap_err();
        assert_io(err, kind, message);
        assert_eq!(reader.calls(), reads);
        assert_eq!(events, progress);
        assert_eq!(snapshot(&bundle), before);
        verify_bundle(&bundle, None, |_| {}).unwrap();
    }
}

#[test]
fn cancelled_retry_keeps_only_the_original_partial_set() {
    let temp = common::make_temp_dir();
    let bundle = temp.path().join("retry.chunks");
    for (stop, reads, expected) in [(4, 1, vec![4]), (8, 2, vec![4, 8]), (12, 4, vec![4, 8, 12])] {
        let mut reader = BoundedReader::new(Cursor::new(b"abcdefghijkl"), reads);
        let token = Arc::new(AtomicBool::new(false));
        let mut events = Vec::new();
        let err = split_with_reader_unstable(
            &mut reader,
            "retry",
            12,
            4,
            4,
            temp.path(),
            Some(&token),
            |e| {
                events.push(e.bytes_processed);
                if e.bytes_processed == stop {
                    token.store(true, Ordering::Relaxed);
                }
            },
        )
        .unwrap_err();
        cancelled(err);
        assert_eq!(reader.calls(), reads);
        assert_eq!(events, expected);
        assert_eq!(
            snapshot(&bundle),
            BTreeMap::from([("part-0000.chk".into(), Entry::File(b"abcd".to_vec()))])
        );
    }
}

#[test]
fn damaged_and_manifestless_sets_survive_failed_preparation() {
    for member in ["manifest.json", "part-10000.chk", "part-0002.chk"] {
        let temp = common::make_temp_dir();
        let bundle = temp.path().join("old.chunks");
        let prior = bundle.join(".chunker-stage-999-2");
        fs::create_dir_all(&prior).unwrap();
        fs::write(prior.join("previous"), b"old").unwrap();
        fs::write(bundle.join(member), b"damaged").unwrap();
        fs::write(bundle.join("part-9.chk"), b"other").unwrap();
        let before = snapshot(&bundle);
        fs::write(bundle.join("manifest.json.tmp"), b"stale").unwrap();
        let mut reader = BoundedReader::new(
            FailingReader::new(b"new data".to_vec(), 2, std::io::Error::other("stop")),
            2,
        );
        let mut events = Vec::new();
        let err = split_with_reader_unstable(&mut reader, "old", 8, 4, 4, temp.path(), None, |e| {
            events.push(e.bytes_processed)
        })
        .unwrap_err();
        assert_io(err, ErrorKind::Other, "stop");
        assert_eq!(reader.calls(), 2);
        assert_eq!(events, [4]);
        assert_eq!(snapshot(&bundle), before);
    }
}

#[test]
fn replacement_round_trips() {
    for (data, size, damage, reused, progress) in [
        (&b"abcd----ijkl"[..], 4, "", 1, vec![4, 7, 10, 12]),
        (b"abcdefghijkl", 6, "", 0, vec![3, 6, 9, 12]),
        (b"abcdef", 4, "", 1, vec![4, 6]),
        (b"", 4, "", 0, vec![]),
        (b"abcdefghijkl", 4, "", 3, vec![4, 8, 12]),
        (b"abcdefghijkl", 4, "gap", 1, vec![4, 7, 10, 12]),
        (b"abcdefghijkl", 4, "corrupt", 1, vec![4, 7, 10, 12]),
        (b"abcdefghijkl", 4, "no manifest", 3, vec![4, 8, 12]),
    ] {
        let temp = common::make_temp_dir();
        let bundle = initial_split("round", b"abcdefghijkl", 4, 3, temp.path());
        verify_bundle(&bundle, None, |_| {}).unwrap();
        match damage {
            "gap" => fs::remove_file(bundle.join("part-0001.chk")).unwrap(),
            "corrupt" => fs::write(bundle.join("part-0001.chk"), b"efg!").unwrap(),
            "no manifest" => fs::remove_file(bundle.join("manifest.json")).unwrap(),
            _ => {}
        }
        fs::write(bundle.join("part-10000.chk"), b"obsolete").unwrap();
        let mut reader = BoundedReader::new(Cursor::new(data), 16);
        let mut events = Vec::new();
        let summary = split_with_reader_unstable(
            &mut reader,
            "round",
            data.len() as u64,
            size,
            3,
            temp.path(),
            None,
            |e| {
                assert_eq!(e.operation, chunker_core::OperationKind::Split);
                assert_eq!(e.total_bytes, data.len() as u64);
                assert_eq!(e.total_chunks, data.len().div_ceil(size as usize));
                assert_eq!(e.current_chunk as u64, (e.bytes_processed - 1) / size);
                events.push(e.bytes_processed);
            },
        )
        .unwrap();
        assert_eq!(events, progress);
        assert_eq!(summary.reused_chunks, reused);
        let m = load_manifest(&bundle).unwrap();
        assert_eq!(m.chunk_size_bytes, size);
        assert_eq!(m.original_file.blake3, blake3::hash(data).to_hex().as_str());
        assert_eq!(snapshot(&bundle).len(), m.total_chunks + 1);
        for (chunk, bytes) in m.chunks.iter().zip(data.chunks(size as usize)) {
            assert_eq!(chunk.blake3, blake3::hash(bytes).to_hex().as_str());
        }
        verify_bundle(&bundle, None, |_| {}).unwrap();
        let dest = temp.path().join("merged");
        merge_bundle(&bundle, Some(&dest), false, None, |_| {}).unwrap();
        assert_eq!(read_file_content(&dest), data);
    }
}
